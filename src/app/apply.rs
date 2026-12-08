//! rizome plan, apply and force.

use super::*;
use crate::config;
use crate::graph;
use crate::model::nil_vec;
use crate::postgres::{Catalog, Plan, Record, Target};
use crate::state::{DriftItem, NodeState, TargetState};
use crate::tree::Change;
use std::collections::BTreeMap;

pub const CODE_DRIFT: &str = "DRIFT";
pub const CODE_BASE_MISMATCH: &str = "BASE_MISMATCH";
pub const CODE_REQUIREMENT: &str = "REQUIREMENT_FAILED";
pub const CODE_HAZARD: &str = "HAZARD_NOT_APPROVED";
pub const CODE_LOCKED: &str = "APPLY_LOCKED";
pub const CODE_TARGET_DOWN: &str = "TARGET_UNAVAILABLE";
pub const CODE_VERSION_PINS: &str = "VERSION_MISMATCH";
pub const CODE_CLONE_FAILED: &str = "CLONE_FAILED";
pub const CODE_APPLY_FAILED: &str = "APPLY_FAILED";
pub const CODE_PLAN_CHANGED: &str = "PLAN_CHANGED";
pub const CODE_APPROVAL: &str = "APPROVAL_REQUIRED";

/// The schema a target should reach.
#[derive(Clone, Serialize)]
pub struct Desired {
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub profile: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub version: String,
    pub snapshot: String,
    #[serde(skip)]
    pub hashes: BTreeMap<String, String>, // selected node -> migration hash
    #[serde(skip)]
    pub loaded: Loaded,
    #[serde(skip)]
    pub keep: Option<BTreeSet<String>>, // None: everything
}

impl Desired {
    pub(super) fn new(name: String, profile: String, version: String, loaded: Loaded, keep: Option<BTreeSet<String>>) -> Desired {
        let hashes: BTreeMap<String, String> = loaded.tree.nodes.iter()
            .filter(|(id, _)| keep.as_ref().is_none_or(|k| k.contains(*id)))
            .map(|(id, n)| (id.clone(), n.hash.clone())).collect();
        let snapshot = graph::snapshot(&hashes);
        Desired { name, profile, version, snapshot, hashes, loaded, keep }
    }

    pub fn keeps(&self, id: &str) -> bool {
        self.keep.as_ref().is_none_or(|k| k.contains(id))
    }

    fn keep_fn(&self) -> Option<impl Fn(&str) -> bool + '_> {
        self.keep.as_ref().map(|k| move |id: &str| k.contains(id))
    }
}

/// What to plan to.
#[derive(Clone, Debug, Default)]
pub struct DesiredOptions {
    pub to: String,      // version (profile/x.y.z), Git ref, or "" for the working tree
    pub profile: String, // selection; default: the target's profile, else everything
    pub bundle: String,  // bundle directory (offline)
    pub pub_key: String, // bundle signature key
}

pub(super) fn or_dash(s: &str) -> &str {
    if s.is_empty() { "-" } else { s }
}

pub(super) fn pin_errors(v: &Version, got: &BTreeMap<String, String>) -> Errors {
    let mut errs = Errors::new();
    for (id, want) in &v.nodes {
        let have = got.get(id).map(String::as_str).unwrap_or("");
        if have != want {
            errs.push(model::Error::new(CODE_VERSION_PINS, id, Pos { file: v.file.clone(), line: 0 },
                format!("version pins {want} but its commit builds {}", or_dash(have)),
                "the version's commit is missing or was rewritten; restore it (git fetch) or create a new version"));
        }
    }
    errs
}

impl Project {
    /// Loads the desired schema and its selection.
    pub async fn resolve_desired(&self, o: &DesiredOptions) -> Result<Desired, Errors> {
        if !o.bundle.is_empty() {
            return self.bundle_desired(o).await;
        }
        let wt = self.load(self.working_tree()).await?;
        if let Some(v) = version::find(&wt.versions, &o.to) {
            let v = v.clone();
            return self.version_desired(&v).await;
        }
        let (l, name) = if o.to.is_empty() {
            (wt, "working tree".to_string())
        } else {
            let src = self.at(&o.to)?;
            let name = src.name.clone();
            (self.load(src).await?, name)
        };
        let keep = if o.profile.is_empty() {
            None
        } else {
            let (res, errs) = profile::resolve(&o.profile, &l.profiles, &l.tree)?;
            if !errs.is_empty() {
                return Err(errs);
            }
            Some(res.shipped.into_iter().collect())
        };
        Ok(Desired::new(name, o.profile.clone(), String::new(), l, keep))
    }

    /// Rebuilds a version from its commit and checks the pins.
    pub(super) async fn version_desired(&self, v: &Version) -> Result<Desired, Errors> {
        // Rebuild from the version's commit; if this clone does not have it
        // (a copied project, a shallow clone), the working tree is used and
        // the pins prove it still builds exactly that version.
        let mut src = self.working_tree();
        if !v.commit.is_empty() && self.repo.is_some() {
            if let Ok(s) = self.at(&v.commit) {
                src = s;
            }
        }
        let l = self.load(src).await?;
        let d = Desired::new(v.name.clone(), v.profile.clone(), v.name.clone(), l, Some(v.nodes.keys().cloned().collect()));
        let errs = pin_errors(v, &d.hashes);
        if !errs.is_empty() {
            return Err(errs);
        }
        Ok(d)
    }

    /// Resolves --db: a target name from rizome.hcl, or a URL.
    pub fn target_url(&self, db: &str) -> Result<(String, Option<config::Target>), Errors> {
        if let Some(t) = self.cfg.target(db) {
            if t.url.is_empty() {
                return Err(fail(CODE_NO_TARGET, format!("target {db} has no URL (is its environment variable set?)"), "export the variable named in rizome.hcl"));
            }
            return Ok((t.url.clone(), Some(t.clone())));
        }
        if db.contains("://") {
            return Ok((db.to_string(), None));
        }
        Err(fail(CODE_NO_TARGET, format!("no target {db} in rizome.hcl"), "use a target name from rizome.hcl or a postgres:// URL"))
    }
}

/// Configures plan and apply.
#[derive(Clone, Debug, Default)]
pub struct PlanOptions {
    pub desired: DesiredOptions,
    pub db: String,
    pub allow_hazards: Vec<String>, // hazard types approved, or "all"
    pub reviewed: String,           // a plan JSON written by rizome plan --out
    pub force: bool,                // rizome force: ignore drift and bases, allow every hazard
    pub approve: bool,              // targets with require_approval
}

/// rizome plan (and the first half of apply).
#[derive(Clone, Serialize)]
pub struct PlanResult {
    pub target: String,
    #[serde(rename = "server_major")]
    pub major: i32,
    pub current: TargetState,
    pub desired: Desired,
    #[serde(serialize_with = "nil_vec")]
    pub drift: Vec<DriftItem>,
    pub bases: BTreeMap<String, String>, // node -> hash recorded on the target before the change
    #[serde(serialize_with = "nil_vec")]
    pub changes: Vec<Change>,
    #[serde(serialize_with = "nil_vec")]
    pub requirements: Vec<RequirementResult>,
    pub plan: Option<Plan>,
    pub sql: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub differs_from_reviewed: Option<bool>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Errors,
}

/// One @rizome:requires check (BD-3).
#[derive(Clone, Debug, Serialize)]
pub struct RequirementResult {
    pub node: String,
    pub sql: String,
    pub message: String,
    pub ok: bool,
}

fn target_down(msg: impl Into<String>, fix: &str) -> Errors {
    fail(CODE_TARGET_DOWN, msg, fix)
}

const TARGET_FIX: &str = "check the target URL and that the database is up";

impl Project {
    /// Computes the plan against the live target (AP-1). The target is only
    /// read; the plan is built and validated on scratch copies.
    pub async fn plan(&self, mut o: PlanOptions) -> Result<PlanResult, Errors> {
        let (url, tcfg) = self.target_url(&o.db)?;
        if o.desired.profile.is_empty() {
            if let Some(t) = &tcfg {
                o.desired.profile = t.profile.clone();
            }
        }
        let d = self.resolve_desired(&o.desired).await?;
        let t = postgres::open_target(&url).await.map_err(|e| target_down(e.to_string(), TARGET_FIX))?;
        let r = self.plan_on(&t, &o, d).await;
        t.close().await;
        r
    }

    async fn plan_on(&self, t: &Target, o: &PlanOptions, d: Desired) -> Result<PlanResult, Errors> {
        let major = {
            let mut c = t.db.acquire().await.map_err(|e| target_down(e.to_string(), ""))?;
            postgres::server_major(&mut c).await.map_err(|e| target_down(e.to_string(), ""))?
        };
        let (stored, ts) = t.read().await.map_err(|e| target_down(format!("read {}: {e}", postgres::STATE_SCHEMA), ""))?;
        let declared = |id: &str| stored.contains_key(id) || d.loaded.schema.nodes.contains_key(id);
        let live = postgres::read_catalog(&t.db, Some(&declared)).await.map_err(|e| target_down(e.to_string(), ""))?;
        let drift = state::drift(&stored, &postgres::live_hashes(&live), &postgres::parents(&live), &self.cfg.drift_ignore());
        let mut errors = Errors::new();
        if !o.force {
            for dr in &drift {
                let msg = if dr.stored == "-" {
                    "added by hand to a table rizome manages".to_string()
                } else {
                    format!("live definition {} differs from what rizome applied ({})", dr.live, dr.stored)
                };
                errors.push(model::Error::new(CODE_DRIFT, &dr.node, Pos::default(), msg,
                    format!("rizome pull --db {} to turn the drift into a change, or rizome force on dev", o.db)));
            }
        }

        // Changes and bases: what the target recorded vs what is desired.
        let mut bases = BTreeMap::new();
        let mut changes = Vec::new();
        for id in &d.loaded.tree.order {
            let Some(h) = d.hashes.get(id) else { continue };
            let base = stored.get(id).map(|s| s.hash.clone()).unwrap_or_else(|| "-".into());
            if &base == h {
                continue;
            }
            let mut ch = Change { id: id.clone(), base: base.clone(), new: h.clone(), op: "changed".into(), change: format!("hash {base} → {h}") };
            if base == "-" {
                (ch.op, ch.change) = ("created".into(), "created".into());
                if live.graph.nodes.contains_key(id) {
                    (ch.op, ch.change) = ("adopted".into(), "exists, recorded from now on".into());
                }
            }
            changes.push(ch);
            bases.insert(id.clone(), base);
        }
        for (id, s) in &stored {
            if !d.hashes.contains_key(id) {
                changes.push(Change { id: id.clone(), base: s.hash.clone(), new: "-".into(), op: "removed".into(), change: "removed".into() });
                bases.insert(id.clone(), s.hash.clone());
            }
        }
        errors.extend(base_errors(&d, &stored, &ts, o));

        // Requirements are checked before any step runs (BD-3).
        let mut requirements = Vec::new();
        for id in d.hashes.keys() {
            let n = &d.loaded.tree.nodes[id];
            for req in &n.requires {
                let res = t.requirement(&req.sql).await;
                let ok = matches!(res, Ok(true));
                requirements.push(RequirementResult { node: id.clone(), sql: req.sql.clone(), message: req.message.clone(), ok });
                if !ok {
                    let mut msg = req.message.clone();
                    if let Err(e) = &res {
                        msg += &format!(" ({e})");
                    }
                    errors.push(model::Error::new(CODE_REQUIREMENT, id, n.pos.clone(), msg, "ask the server's administrator; nothing was changed"));
                }
            }
        }

        // Roles are cluster-level and never created by rizome (FN-6 grants).
        // Only GRANTs on functions this target ships need their grantees there.
        let mut roles: BTreeMap<String, Pos> = BTreeMap::new();
        for g in &d.loaded.schema.grants {
            let Some(gr) = &g.grant else { continue };
            let shipped = gr.targets.iter().any(|id| d.hashes.get(id).is_some_and(|h| !h.is_empty()));
            if gr.revoke || !shipped {
                continue;
            }
            for role in &gr.roles {
                roles.entry(role.clone()).or_insert_with(|| g.pos.clone());
            }
        }
        for (role, pos) in &roles {
            let q = format!("SELECT 1 FROM pg_roles WHERE rolname = '{}'", role.replace('\'', "''"));
            if !matches!(t.requirement(&q).await, Ok(true)) {
                errors.push(model::Error::new(CODE_REQUIREMENT, "", pos.clone(),
                    format!("role {role} does not exist on the target (it is granted privileges)"),
                    format!("create the role on the server (CREATE ROLE {role}); rizome does not manage roles")));
            }
        }

        // Plan on scratch: a copy of the target's managed objects -> desired.
        // A kept object keeps the schema it lives in. Objects added by hand
        // to managed tables are cloned too, so the plan (and force) removes
        // them like any other drift.
        let added: BTreeMap<&str, bool> = drift.iter().map(|dr| (dr.node.as_str(), dr.stored == "-")).collect();
        let keep_id = |id: &str| stored.contains_key(id) || d.hashes.get(id).is_some_and(|h| !h.is_empty()) || added.get(id) == Some(&true);
        let keep_live = |id: &str| {
            keep_id(id) || (id.starts_with("schema:") && live.graph.used_by(id).iter().any(|u| keep_id(u)))
        };
        let clone = self.clone_target(major, &live, &keep_live).await?;
        let keep = d.keep_fn();
        let want = match self.build(major, &d.loaded.schema, keep.as_ref().map(|k| k as &dyn Fn(&str) -> bool)).await {
            Ok(db) => db,
            Err(e) => {
                clone.drop_db().await;
                return Err(e);
            }
        };
        drop(keep);
        let plan = postgres::make_plan(&clone, &want, Some(&declared), &online(&d.loaded.schema)).await;
        clone.drop_db().await;
        want.drop_db().await;
        let plan = plan?;
        let sql = plan.sql();
        if !o.force {
            errors.extend(hazard_errors(&plan, &o.allow_hazards));
        }
        let mut differs_from_reviewed = None;
        if !o.reviewed.is_empty() {
            let b = std::fs::read(&o.reviewed).map_err(|e| fail(CODE_BAD_INPUT, go_io_err(&o.reviewed, &e), ""))?;
            let rev: serde_json::Value = serde_json::from_slice(&b)
                .map_err(|e| fail(CODE_BAD_INPUT, format!("reviewed plan: {e}"), "pass a file written by rizome plan --out"))?;
            let differs = rev.get("sql").and_then(|v| v.as_str()).unwrap_or("") != sql;
            differs_from_reviewed = Some(differs);
            if differs {
                errors.push(model::Error::new(CODE_PLAN_CHANGED, "", Pos::default(),
                    "the live database changed since the plan was reviewed; the plan differs", format!("review the new plan: rizome plan --db {}", o.db)));
            }
            if let Some(serde_json::Value::Object(rb)) = rev.get("bases") {
                for (id, b) in rb {
                    let b = b.as_str().unwrap_or("");
                    let s = stored.get(id);
                    if s.is_some_and(|s| s.hash != b) || (s.is_none() && b != "-") {
                        errors.push(model::Error::new(CODE_BASE_MISMATCH, id, Pos::default(),
                            format!("reviewed against base {b}, target is at {}", or_dash(s.map(|s| s.hash.as_str()).unwrap_or(""))), "plan again"));
                    }
                }
            }
        }
        Ok(PlanResult { target: o.db.clone(), major, current: ts, desired: d, drift, bases, changes, requirements,
            plan: Some(plan), sql, differs_from_reviewed, errors })
    }

    /// Copies the target's managed objects onto a scratch database.
    async fn clone_target(&self, major: i32, live: &Catalog, keep: &dyn Fn(&str) -> bool) -> Result<TempDB, Errors> {
        let order = live.graph.order().map_err(|e| fail(CODE_CLONE_FAILED, e.to_string(), ""))?;
        let mut sch = Schema::default();
        for st in live.render(&order, Some(keep), None) {
            let (stmts, errs) = postgres::parse_file(&format!("target/{}", st.file), &st.sql);
            if !errs.is_empty() {
                return Err(fail(CODE_CLONE_FAILED, format!("cannot copy {}: {}", st.main, model::errors_string(&errs)),
                    "report this: rizome could not render a live object"));
            }
            for s in stmts {
                sch.add(s).map_err(|e| fail(CODE_CLONE_FAILED, e.to_string(), ""))?;
            }
        }
        self.build(major, &sch, None).await.map_err(|errs| prefix(errs, "copying the target onto scratch: "))
    }
}

/// Go's os.ReadFile error text.
pub(super) fn go_io_err(path: &str, e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::NotFound => format!("open {path}: no such file or directory"),
        _ => format!("open {path}: {e}"),
    }
}

/// CF-5: when the target records a version, every node must still be at
/// that version's hash before it moves.
fn base_errors(d: &Desired, stored: &BTreeMap<String, NodeState>, ts: &TargetState, o: &PlanOptions) -> Errors {
    if o.force || ts.version.is_empty() {
        return vec![];
    }
    let Some(v) = version::find(&d.loaded.versions, &ts.version) else { return vec![] };
    let mut errs = Errors::new();
    for (id, h) in &v.nodes {
        if let Some(s) = stored.get(id).filter(|s| &s.hash != h) {
            errs.push(model::Error::new(CODE_BASE_MISMATCH, id, Pos::default(),
                format!("target records version {}, which pins {h}, but the node is at {}", ts.version, s.hash),
                "find who changed the target (rizome status --db), then plan again"));
        }
    }
    errs
}

fn hazard_errors(plan: &Plan, allowed: &[String]) -> Errors {
    let mut errs = Errors::new();
    for h in &plan.hazards {
        if allowed.iter().any(|a| a == "all" || *a == h.typ) {
            continue;
        }
        let mut msg = format!("{}: {}", h.typ, h.message);
        if h.typ == "DELETES_DATA" {
            msg = format!("DATA LOSS: {msg}");
        }
        errs.push(model::Error::new(CODE_HAZARD, "", Pos::default(), msg, format!("approve it: --allow-hazards {}", h.typ)));
    }
    errs
}

/// rizome apply.
#[derive(Clone, Serialize)]
pub struct ApplyResult {
    #[serde(flatten)]
    pub plan: PlanResult,
    pub applied: bool,
}

impl Project {
    /// The guarded sequence: lock, drift, base, requirements, gates,
    /// execute, record (PRD 9.1). Nothing runs until every check passes.
    pub async fn apply(&self, mut o: PlanOptions, command: &str) -> Result<ApplyResult, Errors> {
        let (url, tcfg) = self.target_url(&o.db)?;
        if o.force && !tcfg.as_ref().is_some_and(|t| t.allow_force) {
            return Err(fail(CODE_NOT_ALLOWED, "force is allowed only on targets with allow_force = true in rizome.hcl", "use rizome apply, or a dev target"));
        }
        if tcfg.as_ref().is_some_and(|t| t.require_approval) && !o.approve {
            return Err(fail(CODE_APPROVAL, format!("target {} requires approval", o.db), format!("review rizome plan --db {}, then rerun with --approve", o.db)));
        }
        if o.desired.profile.is_empty() {
            if let Some(t) = &tcfg {
                o.desired.profile = t.profile.clone();
            }
        }
        let d = self.resolve_desired(&o.desired).await?;
        let t = postgres::open_target(&url).await.map_err(|e| target_down(e.to_string(), TARGET_FIX))?;
        let r = self.apply_on(&t, &o, d, command).await;
        t.close().await;
        r
    }

    async fn apply_on(&self, t: &Target, o: &PlanOptions, d: Desired, command: &str) -> Result<ApplyResult, Errors> {
        let mut sess = t.lock().await.map_err(|e| {
            if postgres::is_locked(&*e) { fail(CODE_LOCKED, e.to_string(), "wait for the other apply to finish") } else { target_down(e.to_string(), "") }
        })?;
        let r = self.apply_locked(t, &mut sess, o, d, command).await;
        sess.unlock().await;
        r
    }

    async fn apply_locked(&self, t: &Target, sess: &mut postgres::Session, o: &PlanOptions, d: Desired, command: &str) -> Result<ApplyResult, Errors> {
        let pr = self.plan_on(t, o, d).await?;
        let mut res = ApplyResult { plan: pr, applied: false };
        if !res.plan.errors.is_empty() {
            return Ok(res);
        }
        let d = &res.plan.desired;
        let stored = t.read().await.map(|(s, _)| s).unwrap_or_default();
        let mut rec = Record {
            hashes: d.hashes.clone(), version: d.version.clone(), snapshot: d.snapshot.clone(), actor: self.author(),
            command: command.into(), from: res.plan.current.snapshot.clone(), plan_sql: res.plan.sql.clone(), ..Default::default()
        };
        rec.removed = stored.keys().filter(|id| d.hashes.get(*id).is_none_or(|h| h.is_empty())).cloned().collect();
        for (id, h) in &d.hashes {
            if let Some(c) = changeset::producer(&d.loaded.changesets, id, h) {
                rec.changeset.insert(id.clone(), c.slug.clone());
            }
        }
        let declared = |id: &str| stored.contains_key(id) || d.loaded.schema.nodes.contains_key(id);
        let plan = res.plan.plan.clone().unwrap_or_default();
        if let Err(e) = sess.execute(&plan, &rec, Some(&declared)).await {
            res.plan.errors.push(model::Error::new(CODE_APPLY_FAILED, "", Pos::default(), e.to_string(), "fix the cause, then rizome apply again"));
            return Ok(res);
        }
        res.applied = true;
        Ok(res)
    }
}

use crate::model::Pos;
