//! rizome hashes, status and pull.

use super::*;
use crate::changeset::NodeChange;
use crate::fsys::MapFs;
use crate::model::{nil_vec, Pos};
use crate::postgres::{Stmt, Target};
use crate::state::{DriftItem, TargetState};
use crate::tree::{self, Change};
use std::collections::BTreeMap;

fn target_down(e: impl std::fmt::Display) -> Errors {
    fail(CODE_TARGET_DOWN, e.to_string(), "")
}

/// One node's applied migration hash (data app contract, PRD 11).
#[derive(Clone, Debug, Serialize)]
pub struct HashRow {
    pub node: String,
    pub hash: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub version: String,
}

/// rizome status.
#[derive(Clone, Debug, Serialize)]
pub struct StatusResult {
    pub target: String,
    pub current: TargetState,
    #[serde(rename = "nodes_recorded")]
    pub nodes: usize,
    #[serde(serialize_with = "nil_vec")]
    pub drift: Vec<DriftItem>,
    #[serde(serialize_with = "nil_vec")]
    pub pending: Vec<Change>, // working tree (target's profile) vs recorded
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changeset: Option<ChangesetStatus>,
}

/// Where a changeset is applied (CS-6).
#[derive(Clone, Debug, Serialize)]
pub struct ChangesetStatus {
    pub slug: String,
    pub applied: bool,
    pub nodes: BTreeMap<String, String>, // node -> applied | not applied | moved on
}

/// rizome pull.
#[derive(Clone, Debug, Default, Serialize)]
pub struct PullResult {
    #[serde(serialize_with = "nil_vec")]
    pub written: Vec<String>,
    #[serde(rename = "changed_nodes", serialize_with = "nil_vec")]
    pub changed: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub baseline: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Errors,
}

impl Project {
    async fn open_target(&self, db: &str) -> Result<Target, Errors> {
        let (url, _) = self.target_url(db)?;
        postgres::open_target(&url).await.map_err(|e| fail(CODE_TARGET_DOWN, e.to_string(), "check the target URL and that the database is up"))
    }

    /// The migration hashes recorded on a target.
    pub async fn hashes(&self, db: &str) -> Result<Vec<HashRow>, Errors> {
        let t = self.open_target(db).await?;
        let r = t.read().await;
        t.close().await;
        let (stored, _) = r.map_err(target_down)?;
        Ok(stored.into_iter().map(|(id, s)| HashRow { node: id, hash: s.hash, version: s.version }).collect())
    }

    /// A target's version, drift, pending nodes and, optionally, whether a
    /// changeset is applied there.
    pub async fn status(&self, db: &str, slug: &str) -> Result<StatusResult, Errors> {
        self.status_with_profile(db, slug, "").await
    }

    /// Like `status`, but a non-empty `profile` overrides the target config's.
    pub async fn status_with_profile(&self, db: &str, slug: &str, profile: &str) -> Result<StatusResult, Errors> {
        let (_, tcfg) = self.target_url(db)?;
        let t = self.open_target(db).await?;
        let r = self.status_on(&t, db, slug, tcfg, profile).await;
        t.close().await;
        r
    }

    async fn status_on(&self, t: &Target, db: &str, slug: &str, tcfg: Option<crate::config::Target>, profile: &str) -> Result<StatusResult, Errors> {
        let (stored, ts) = t.read().await.map_err(target_down)?;
        let profile = if profile.is_empty() { tcfg.map(|t| t.profile).unwrap_or_default() } else { profile.to_string() };
        let o = DesiredOptions { profile, ..Default::default() };
        let d = self.resolve_desired(&o).await?;
        let declared = |id: &str| stored.contains_key(id) || d.loaded.schema.nodes.contains_key(id);
        let live = postgres::read_catalog(&t.db, Some(&declared)).await.map_err(target_down)?;
        let mut r = StatusResult {
            target: db.into(), current: ts, nodes: stored.len(),
            drift: state::drift(&stored, &postgres::live_hashes(&live), &postgres::parents(&live), &self.cfg.drift_ignore()),
            pending: vec![], changeset: None,
        };
        for id in &d.loaded.tree.order {
            let Some(h) = d.hashes.get(id) else { continue };
            let at = stored.get(id).map(|s| s.hash.as_str()).unwrap_or("");
            if at == h {
                continue;
            }
            r.pending.push(Change { id: id.clone(), base: or_dash(at).into(), new: h.clone(), change: String::new(), op: "pending".into() });
        }
        for (id, s) in &stored {
            if !d.hashes.contains_key(id) {
                r.pending.push(Change { id: id.clone(), base: s.hash.clone(), new: "-".into(), change: String::new(), op: "removed".into() });
            }
        }
        if !slug.is_empty() {
            let Some(c) = d.loaded.changesets.iter().rev().find(|x| x.slug == slug) else {
                return Err(fail(CODE_NO_CHANGESET, format!("no changeset {slug}"), "ls changes/"));
            };
            let mut cs = ChangesetStatus { slug: slug.into(), applied: true, nodes: BTreeMap::new() };
            for n in &c.nodes {
                let at = stored.get(&n.id).map(|s| s.hash.clone()).unwrap_or_else(|| "-".into());
                let v = if at == n.new {
                    "applied".to_string()
                } else if at == n.base {
                    cs.applied = false;
                    "not applied".to_string()
                } else {
                    format!("moved on ({at})")
                };
                cs.nodes.insert(n.id.clone(), v);
            }
            r.changeset = Some(cs);
        }
        Ok(r)
    }

    /// Imports a database into state files (SM-5), or rewrites the
    /// statements whose nodes drifted, so the drift becomes a reviewable
    /// change (AP-10, mode A). The target is only read.
    pub async fn pull(&self, db: &str, dry_run: bool) -> Result<PullResult, Errors> {
        let (_, tcfg) = self.target_url(db)?;
        if tcfg.as_ref().is_some_and(|t| !t.trusted) {
            return Err(fail(CODE_NOT_ALLOWED, format!("target {db} is not trusted for pull"), "set trusted = true on the target in rizome.hcl, or pass a URL"));
        }
        let wt = self.load(self.working_tree()).await?;
        let t = self.open_target(db).await?;
        let r = self.pull_on(&t, db, dry_run, wt).await;
        t.close().await;
        r
    }

    async fn pull_on(&self, t: &Target, db: &str, dry_run: bool, wt: Loaded) -> Result<PullResult, Errors> {
        let (stored, _) = t.read().await.map_err(target_down)?;
        let declared_fn = |id: &str| stored.contains_key(id) || wt.schema.nodes.contains_key(id);
        let declared: postgres::Declared = if !wt.schema.nodes.is_empty() || !stored.is_empty() { Some(&declared_fn) } else { None };
        let live = postgres::read_catalog(&t.db, declared).await.map_err(target_down)?;
        let order = live.graph.order().map_err(|e| fail(CODE_CLONE_FAILED, e.to_string(), ""))?;
        let ignore = self.cfg.drift_ignore();
        let keep = |id: &str| !state::ignored(id, &ignore);
        let (mut seq_errs, mut seq_warns) = (Errors::new(), Errors::new());
        for n in live.sequences() {
            if !keep(&n.column) {
                continue;
            }
            if n.renamed {
                seq_errs.push(model::Error::new(CODE_SEQUENCE, &n.column, Pos::default(),
                    format!("its sequence {} is not named like serial's, and state files have no CREATE SEQUENCE", n.sequence),
                    format!("rename it on {db}: ALTER SEQUENCE {} RENAME TO {}, then pull again", n.sequence, postgres::quote_ident(&n.want))));
                continue;
            }
            seq_warns.push(model::Error::new(CODE_SEQUENCE, &n.column, Pos::default(),
                format!("its sequence {} has its own settings (start, increment, min, max, cache or cycle); the schema file says serial, so a database built from files gets the defaults", n.sequence),
                format!("nothing changes on {db}; set them by hand where it matters, or reset them to the defaults")));
        }
        if !seq_errs.is_empty() {
            return Err(seq_errs);
        }
        let ann = |id: &str| wt.schema.nodes.get(id).cloned();
        let rendered = live.render(&order, Some(&keep), Some(&ann));
        let sdir = &self.cfg.project.schema_dir;
        let mut res = PullResult { warnings: seq_warns, ..Default::default() };
        let mut files: BTreeMap<String, String> = BTreeMap::new();
        let read_file = |f: &str| std::fs::read_to_string(self.dir.join(f));

        if wt.schema.statements.is_empty() {
            for st in &rendered {
                let f = fsys::join(sdir, &st.file);
                let e = files.entry(f).or_default();
                if !e.is_empty() {
                    e.push('\n');
                }
                *e += &format!("{};\n", st.sql);
            }
        } else {
            // Compare canonically: render the live schema into files and hash it.
            let mut mem = MapFs::default();
            for st in &rendered {
                mem.0.entry(fsys::join(sdir, &st.file)).or_default().extend(format!("{};\n", st.sql).into_bytes());
            }
            let live_l = self.load(Source { name: format!("target {db}"), commit: String::new(), fs: Some(Arc::new(mem)) }).await
                .map_err(|e| prefix(e, "rendering the target: "))?;
            let by_main: BTreeMap<&str, &Stmt> = rendered.iter().map(|st| (st.main.as_str(), st)).collect();
            let mut changed = BTreeSet::new();
            for ch in tree::diff(Some(&wt.tree), &live_l.tree) {
                changed.insert(ch.id.clone());
                res.changed.push(ch.id);
            }
            let mut placed = BTreeSet::new();
            for st in &wt.schema.statements {
                placed.extend(st.nodes.iter().map(|n| n.id.clone()));
                let main = st.nodes[0].id.as_str();
                let dirty = st.nodes.iter().any(|n| changed.contains(&n.id))
                    || by_main.get(main).is_some_and(|r| r.nodes.iter().any(|id| changed.contains(id)));
                if !dirty {
                    continue;
                }
                let file = st.pos.file.clone();
                let text = match files.get(&file) {
                    Some(t) => t.clone(),
                    None => read_file(&file).map_err(|e| fail(CODE_FILES, e.to_string(), ""))?,
                };
                let text = match by_main.get(main) {
                    Some(r) => text.replacen(&st.sql, &strip_head(&r.sql), 1),
                    None => remove_statement(&text, &st.sql),
                };
                files.insert(file, text);
            }
            // A changed function's privileges come from the target: drop its
            // GRANT/REVOKE statements and write the target's after it. A
            // statement that names several functions takes all of them along.
            let mut regrant: BTreeSet<String> = changed.iter().filter(|id| placed.contains(*id) && id.starts_with("function:")).cloned().collect();
            let mut grew = true;
            while grew {
                grew = false;
                for g in &wt.schema.grants {
                    let Some(gr) = &g.grant else { continue };
                    if gr.targets.iter().any(|id| regrant.contains(id)) {
                        for id in &gr.targets {
                            grew |= regrant.insert(id.clone());
                        }
                    }
                }
            }
            let mut home: BTreeMap<String, String> = BTreeMap::new(); // function -> the file that declares it
            for st in &wt.schema.statements {
                if regrant.contains(&st.nodes[0].id) {
                    home.insert(st.nodes[0].id.clone(), st.pos.file.clone());
                }
            }
            for g in &wt.schema.grants {
                let Some(gr) = &g.grant else { continue };
                if !regrant.contains(&gr.targets[0]) {
                    continue;
                }
                let text = match files.get(&g.pos.file) {
                    Some(t) => t.clone(),
                    None => read_file(&g.pos.file).map_err(|e| fail(CODE_FILES, e.to_string(), ""))?,
                };
                files.insert(g.pos.file.clone(), remove_statement(&text, &g.sql));
            }
            for st in &rendered {
                let f = if !st.target.is_empty() && regrant.contains(&st.target) {
                    home.get(&st.target).cloned().unwrap_or_default()
                } else if placed.contains(&st.main) || (!st.target.is_empty() && placed.contains(&st.target)) {
                    continue;
                } else {
                    fsys::join(sdir, &st.file)
                };
                let mut text = match files.get(&f) {
                    Some(t) => t.clone(),
                    None => read_file(&f).unwrap_or_default(),
                };
                if !text.is_empty() && !text.ends_with("\n\n") {
                    text = text.trim_end_matches('\n').to_string() + "\n\n";
                }
                files.insert(f, text + &st.sql + ";\n");
            }
        }
        for (f, text) in &files {
            res.written.push(f.clone());
            if dry_run {
                continue;
            }
            let fp = self.dir.join(f);
            std::fs::create_dir_all(fp.parent().unwrap()).map_err(|e| fail(CODE_FILES, e.to_string(), ""))?;
            std::fs::write(&fp, text).map_err(|e| fail(CODE_FILES, e.to_string(), ""))?;
        }
        if wt.schema.statements.is_empty() && !dry_run {
            let l = self.load(self.working_tree()).await?;
            let mut c = Changeset {
                slug: "init-baseline".into(), kind: "baseline".into(), author: self.author(), created: self.today(),
                intent: format!("Adopt the existing schema of {db}."), cost: format!("baseline · nothing executed on {db}"),
                file: format!("{}/init-baseline.change", self.cfg.project.changes_dir), ..Default::default()
            };
            c.nodes = l.tree.order.iter().map(|id| NodeChange { id: id.clone(), base: "-".into(), new: l.tree.nodes[id].hash.clone(), change: "adopted".into() }).collect();
            c.plan = postgres::script(&live.render_script(&order, Some(&keep), Some(&ann)));
            let fp = self.dir.join(&c.file);
            if fp.exists() {
                return Err(fail(CODE_EXISTS, format!("{} exists", c.file), "remove it, or pull into an empty project"));
            }
            let _ = std::fs::create_dir_all(fp.parent().unwrap());
            std::fs::write(&fp, changeset::format(&c, &format!("rizome pull --db {db}   (one-time bootstrap)"))).map_err(|e| fail(CODE_FILES, e.to_string(), ""))?;
            res.baseline = c.file;
            res.changed.extend(l.tree.order.iter().cloned());
        }
        Ok(res)
    }
}

fn strip_head(sql: &str) -> String {
    let lines: Vec<&str> = sql.split('\n').collect();
    let i = lines.iter().take_while(|l| l.starts_with("-- @rizome:") || l.starts_with("--   |")).count();
    lines[i..].join("\n")
}

/// Deletes a statement, its semicolon and the annotation lines right above it.
fn remove_statement(text: &str, sql: &str) -> String {
    let Some(i) = text.find(sql) else { return text.to_string() };
    let mut end = i + sql.len();
    let rest = &text[end..];
    if rest.trim_start_matches([' ', '\t']).starts_with(';') {
        end += rest.find(';').unwrap() + 1;
    }
    let mut start = i;
    loop {
        let Some(prev) = text[..start].rfind('\n') else { break };
        let line_start = text[..prev].rfind('\n').map_or(0, |j| j + 1);
        let line = text[line_start..prev].trim();
        if !line.starts_with("-- @rizome:") && !line.starts_with("-- @engine:") && !line.starts_with("--   |") {
            break;
        }
        start = line_start;
    }
    text[..start].to_string() + text[end..].trim_start_matches('\n')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remove_statement_takes_annotations_along() {
        let text = "CREATE TABLE a (id int);\n\n-- @rizome:feature x\n--   | why\nCREATE TABLE b (id int);\n\nCREATE TABLE c (id int);\n";
        assert_eq!(remove_statement(text, "CREATE TABLE b (id int)"), "CREATE TABLE a (id int);\n\nCREATE TABLE c (id int);\n");
        assert_eq!(strip_head("-- @rizome:online\nCREATE INDEX i ON t (a)"), "CREATE INDEX i ON t (a)");
    }
}
