//! rizome check and rizome change: the working tree compared with its merge
//! base and the tip of the target ref.

use super::*;
use crate::changeset::NodeChange;
use crate::model::{nil_vec, Pos};
use crate::postgres::Plan;
use crate::tree::{self, Change};

/// The working tree, its merge base with ref and ref's tip.
pub struct Branch {
    pub reference: String,
    pub cur: Loaded,
    pub base: Loaded,
    theirs: Option<Loaded>, // None: the tip is the merge base
    pub changes: Vec<Change>,
    pub own: Vec<Changeset>, // changesets added on this branch
}

pub(super) fn prefix(mut errs: Errors, s: &str) -> Errors {
    for e in &mut errs {
        e.msg = format!("{s}{}", e.msg);
    }
    errs
}

impl Project {
    /// Loads the working tree, the merge base with ref and ref's tip. Without
    /// Git history the base is empty.
    pub async fn load_branch(&self, reference: &str) -> Result<Branch, Errors> {
        let reference = if reference.is_empty() { self.cfg.project.base.clone() } else { reference.to_string() };
        let cur = self.load(self.working_tree()).await?;
        let (base, theirs) = if self.repo.as_ref().is_none_or(|r| !r.has_head()) {
            (Loaded::empty("empty (no Git history)"), Some(Loaded::empty("empty (no Git history)")))
        } else {
            let mb = self.merge_base(&reference)?;
            let mb_commit = mb.commit.clone();
            let base = self.load(mb).await.map_err(|e| prefix(e, "at the merge base: "))?;
            let tip = self.at(&reference)?;
            let theirs = if tip.commit == mb_commit {
                None
            } else {
                Some(self.load(tip).await.map_err(|e| prefix(e, &format!("at {reference}: ")))?)
            };
            (base, theirs)
        };
        let changes = tree::diff(Some(&base.tree), &cur.tree);
        let known: BTreeSet<&String> = base.changesets.iter().map(|c| &c.slug).collect();
        let own = cur.changesets.iter().filter(|c| !known.contains(&c.slug)).cloned().collect();
        Ok(Branch { reference, cur, base, theirs, changes, own })
    }
}

/// A node whose base moved on the target ref (CF-3).
#[derive(Clone, Debug, Serialize)]
pub struct Conflict {
    pub node: String,
    pub base: String,
    pub theirs: String,
    pub yours: String,
    pub changeset: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub moved_by: String,
}

/// How a change affects one profile.
#[derive(Clone, Debug, Serialize)]
pub struct ProfileImpact {
    pub profile: String,
    #[serde(serialize_with = "nil_vec")]
    pub nodes: Vec<String>, // changed nodes the profile ships (now or before)
    pub total: usize,
}

impl Branch {
    pub fn theirs(&self) -> &Loaded {
        self.theirs.as_ref().unwrap_or(&self.base)
    }

    /// Whether the ref tip moved past the merge base.
    pub fn rebased(&self) -> bool {
        self.theirs.is_some()
    }

    /// Each branch changeset's bases compared with the ref tip. An identical
    /// change on both sides is not a conflict (CF-4).
    pub fn conflicts(&self) -> Vec<Conflict> {
        let th = self.theirs();
        let mut out = Vec::new();
        for c in &self.own {
            for n in &c.nodes {
                let theirs = th.tree.hash(&n.id);
                if n.base == theirs || n.new == theirs {
                    continue;
                }
                let moved_by = changeset::producer(&th.changesets, &n.id, &theirs).map(|m| m.slug.clone()).unwrap_or_default();
                out.push(Conflict { node: n.id.clone(), base: n.base.clone(), theirs, yours: n.new.clone(), changeset: c.slug.clone(), moved_by });
            }
        }
        out
    }

    /// Changed nodes no branch changeset records, and branch changesets that
    /// no longer match schema/ (CS-4).
    pub fn coverage(&self) -> Errors {
        let mut errs = Errors::new();
        let mut entry: BTreeMap<&str, (&NodeChange, &Changeset)> = BTreeMap::new();
        for c in &self.own {
            for n in &c.nodes {
                entry.insert(&n.id, (n, c));
            }
        }
        let mut changed = BTreeSet::new();
        for ch in &self.changes {
            changed.insert(ch.id.as_str());
            match entry.get(ch.id.as_str()) {
                None => errs.push(model::Error::new(CODE_NO_CHANGESET, &ch.id, self.pos(&ch.id),
                    format!("{} ({} → {}) is not recorded in a changeset", ch.change, ch.base, ch.new), r#"rizome change "<intent>""#)),
                Some((e, owner)) if e.new != ch.new || e.base != ch.base => errs.push(model::Error::new(CODE_STALE, &ch.id,
                    Pos { file: owner.file.clone(), line: 0 },
                    format!("changeset says {} → {}, schema/ says {} → {}", e.base, e.new, ch.base, ch.new), "rizome change --update")),
                _ => {}
            }
        }
        for (id, (e, owner)) in &entry {
            if !changed.contains(id) {
                errs.push(model::Error::new(CODE_STALE, id, Pos { file: owner.file.clone(), line: 0 },
                    format!("changeset records {} → {} but the node no longer changes", e.base, e.new), "rizome change --update"));
            }
        }
        errs.sort_by(|a, b| (a.node.clone() + &a.code).cmp(&(b.node.clone() + &b.code)));
        errs
    }

    pub fn pos(&self, id: &str) -> Pos {
        if let Some(n) = self.cur.tree.nodes.get(id) {
            return n.pos.clone();
        }
        if let Some(n) = self.base.tree.nodes.get(id) {
            return n.pos.clone();
        }
        Pos::default()
    }

    /// Per profile, the changed nodes it ships.
    pub fn impact(&self) -> Vec<ProfileImpact> {
        let mut out = Vec::new();
        for name in self.cur.profiles.keys() {
            let cur = profile::resolve(name, &self.cur.profiles, &self.cur.tree).ok().map(|r| r.0);
            let base = if self.base.profiles.contains_key(name) {
                profile::resolve(name, &self.base.profiles, &self.base.tree).ok().map(|r| r.0)
            } else {
                None
            };
            let mut pi = ProfileImpact { profile: name.clone(), nodes: vec![], total: self.changes.len() };
            for ch in &self.changes {
                if cur.as_ref().is_some_and(|r| r.ships(&ch.id)) || base.as_ref().is_some_and(|r| r.ships(&ch.id)) {
                    pi.nodes.push(ch.id.clone());
                }
            }
            out.push(pi);
        }
        out
    }
}

/// The outcome of rizome check.
#[derive(Clone, Debug, Serialize)]
pub struct CheckResult {
    #[serde(rename = "ref")]
    pub reference: String,
    #[serde(rename = "merge_base")]
    pub base: String,
    #[serde(serialize_with = "nil_vec")]
    pub changes: Vec<Change>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dependents: Vec<Dependent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<Plan>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub plan_sql: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<Conflict>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub profiles: Vec<ProfileImpact>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Errors,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Errors,
}

/// A node recreated because something it uses changed.
#[derive(Clone, Debug, Serialize)]
pub struct Dependent {
    pub node: String,
    pub pos: Pos,
    pub change: String,
}

#[derive(Clone, Debug, Default)]
pub struct CheckOptions {
    pub reference: String,
    pub no_plan: bool, // skip the scratch plan (offline hook)
}

fn or_dash(s: &str) -> &str {
    if s.is_empty() { "-" } else { s }
}

impl Project {
    /// rizome check: dependents, cost, hazards, conflicts, coverage.
    pub async fn check(&self, o: &CheckOptions) -> Result<CheckResult, Errors> {
        let b = self.load_branch(&o.reference).await?;
        let mut r = CheckResult {
            reference: b.reference.clone(), base: b.base.source.name.clone(), changes: b.changes.clone(), dependents: vec![],
            plan: None, plan_sql: String::new(), conflicts: vec![], profiles: b.impact(), errors: vec![], warnings: b.cur.tree.warnings.clone(),
        };
        for ch in &b.changes {
            if ch.op == "recreated" {
                r.dependents.push(Dependent { node: ch.id.clone(), pos: b.pos(&ch.id), change: ch.change.clone() });
            }
        }
        r.conflicts = b.conflicts();
        for k in &r.conflicts {
            r.errors.push(model::Error::new(CODE_CONFLICT, &k.node, b.pos(&k.node),
                format!("base {}, theirs {} (moved by {}), yours {}", k.base, k.theirs, or_dash(&k.moved_by), k.yours),
                format!("git rebase {}, resolve {}, then rizome change --update", b.reference, b.pos(&k.node))));
        }
        r.errors.extend(b.coverage());
        if !o.no_plan && !b.changes.is_empty() {
            match self.plan_trees(&b.base.schema, &b.cur.schema).await {
                Err(errs) => r.errors.extend(errs),
                Ok(plan) => {
                    r.plan_sql = plan.sql();
                    r.plan = Some(plan);
                }
            }
        }
        Ok(r)
    }

    /// Plans from one schema to another on the reference major. Plans are
    /// cached in .rizome/objects by the exact statements on both sides.
    pub async fn plan_trees(&self, from: &Schema, to: &Schema) -> Result<Plan, Errors> {
        let major = self.cfg.major();
        let key = plan_key(major, from, to);
        if let Some(cached) = self.store.get::<Plan>(&key) {
            return Ok(cached);
        }
        let plan = self.plan_trees_uncached(major, from, to).await?;
        self.store.put(&key, &plan);
        Ok(plan)
    }

    async fn plan_trees_uncached(&self, major: i32, from: &Schema, to: &Schema) -> Result<Plan, Errors> {
        let from_db = self.build(major, from, None).await.map_err(|e| prefix(e, "base schema: "))?;
        let to_db = match self.build(major, to, None).await {
            Ok(db) => db,
            Err(e) => {
                from_db.drop_db().await;
                return Err(e);
            }
        };
        let schemas = [from, to];
        let declared = declared_in(&schemas);
        let p = postgres::make_plan(&from_db, &to_db, Some(&declared), &online(to)).await;
        from_db.drop_db().await;
        to_db.drop_db().await;
        p
    }
}

/// Everything a plan depends on: both sides' statements (annotations
/// included, for @rizome:online) and the Postgres major.
fn plan_key(major: i32, from: &Schema, to: &Schema) -> String {
    let mut parts = BTreeMap::new();
    for (side, s) in [("from:", from), ("to:", to)] {
        for st in s.statements.iter().chain(s.grants.iter()) {
            let mut b = st.sql.clone();
            for n in &st.nodes {
                b += &format!("\n{} online={}", n.id, n.online);
            }
            parts.insert(format!("{side}{}", st.pos), b.into_bytes());
        }
    }
    state::key(&format!("plan/v2/pg{major}"), &parts)
}

#[derive(Clone, Debug, Default)]
pub struct ChangeOptions {
    pub intent: String,
    pub feature: String,
    pub update: bool,
    pub verify: bool,
    pub reference: String,
}

/// Written changesets.
#[derive(Clone, Debug, Default, Serialize)]
pub struct ChangeResult {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub written: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Errors,
}

fn quote_arg(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\\\""))
}

impl Project {
    /// Writes or refreshes the branch's changeset (CS-1..CS-4).
    pub async fn change(&self, o: &ChangeOptions) -> Result<ChangeResult, Errors> {
        let b = self.load_branch(&o.reference).await?;
        if o.verify {
            let mut errors = prefix_conflicts(&b);
            errors.extend(b.coverage());
            return Ok(ChangeResult { written: vec![], errors });
        }
        let mut covered = BTreeSet::new();
        let mut targets: Vec<Changeset> = if o.update {
            if b.own.is_empty() {
                return Err(fail(CODE_NO_CHANGESET, "this branch has no changeset to update", r#"rizome change "<intent>""#));
            }
            b.own.clone()
        } else {
            if o.intent.trim().is_empty() {
                return Err(fail(CODE_BAD_INPUT, "the intent is required", r#"rizome change "Why this change is made""#));
            }
            for c in &b.own {
                covered.extend(c.nodes.iter().map(|n| n.id.clone()));
            }
            let slug = changeset::slug(&o.intent);
            let file = self.dir.join(&self.cfg.project.changes_dir).join(format!("{slug}.change"));
            if file.exists() {
                return Err(fail(CODE_EXISTS, format!("changes/{slug}.change already exists"), "rizome change --update, or use another intent"));
            }
            vec![Changeset { slug: slug.clone(), author: self.author(), created: self.today(), feature: o.feature.clone(),
                intent: o.intent.clone(), file: format!("{}/{slug}.change", self.cfg.project.changes_dir), ..Default::default() }]
        };
        // A node stays in the changeset that already lists it; new ones go to
        // the new changeset, or to the only one being updated.
        let mut by_node: BTreeMap<String, String> = BTreeMap::new();
        for c in &b.own {
            for n in &c.nodes {
                by_node.insert(n.id.clone(), c.slug.clone());
            }
        }
        for c in &mut targets {
            c.nodes.clear();
        }
        let mut unassigned = Vec::new();
        let single = targets.len() == 1;
        for ch in &b.changes {
            let nc = NodeChange { id: ch.id.clone(), base: ch.base.clone(), new: ch.new.clone(), change: ch.change.clone() };
            match by_node.get(&ch.id) {
                Some(slug) => {
                    if let Some(c) = targets.iter_mut().find(|c| &c.slug == slug) {
                        c.nodes.push(nc);
                    }
                }
                None if !covered.contains(&ch.id) && single => targets[0].nodes.push(nc),
                None => unassigned.push(ch.id.clone()),
            }
        }
        if !unassigned.is_empty() {
            return Err(fail(CODE_NO_CHANGESET, format!("several changesets on this branch; cannot tell which one records {}", unassigned.join(", ")),
                r#"rizome change "<intent>" to record them in a new changeset"#));
        }
        let mut res = ChangeResult::default();
        for c in &mut targets {
            if c.nodes.is_empty() && !o.update {
                return Err(fail(CODE_BAD_INPUT, format!("nothing changed since {}", b.base.source.name), "edit schema/ first, then rizome check"));
            }
            self.fill_changeset(&b, c).await?;
            let mut cmd = format!("rizome change {}", quote_arg(&c.intent));
            if !c.feature.is_empty() {
                cmd += &format!(" --feature {}", c.feature);
            }
            let path = self.dir.join(&c.file);
            std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| fail(CODE_FILES, e.to_string(), ""))?;
            std::fs::write(&path, changeset::format(c, &cmd)).map_err(|e| fail(CODE_FILES, e.to_string(), ""))?;
            res.written.push(c.file.clone());
        }
        Ok(res)
    }

    /// Regenerates everything but the hand-written fields.
    async fn fill_changeset(&self, b: &Branch, c: &mut Changeset) -> Result<(), Errors> {
        let ids: BTreeSet<String> = c.nodes.iter().map(|n| n.id.clone()).collect();
        c.rebased = if b.rebased() { format!("base taken from {}", b.base.source.name) } else { String::new() };
        let plan = self.plan_trees(&b.base.schema, &b.cur.schema).await?;
        c.plan = plan.sql();
        c.cost = plan.cost.clone();
        c.hazards = Some(plan.hazards.iter().map(|h| format!("{}: {}", h.typ, h.message)).collect());
        c.gates = Some(vec![]);
        let mut checks = vec!["plan validated on scratch DB"];
        checks.push(if b.cur.tree.verified { "plpgsql_check available" } else { "plpgsql_check unavailable (PL/pgSQL unverified)" });
        c.checks = checks.join(" · ");
        let mut req = Vec::new();
        for id in &ids {
            if let Some(n) = b.cur.tree.nodes.get(id) {
                req.extend(n.requires.iter().map(|r| format!("{} | {}", r.sql, r.message)));
            }
        }
        c.requires = if req.is_empty() { None } else { Some(req) };
        c.diagram = diagram(&b.base.tree, &b.cur.tree, &c.nodes);
        Ok(())
    }
}

fn prefix_conflicts(b: &Branch) -> Errors {
    b.conflicts().iter().map(|k| model::Error::new(CODE_CONFLICT, &k.node, b.pos(&k.node),
        format!("base {}, theirs {}, yours {}", k.base, k.theirs, k.yours),
        format!("git rebase {}, then rizome change --update", b.reference))).collect()
}

use std::collections::BTreeMap;
