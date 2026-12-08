//! Reads a project's files at any Git ref without a checkout.

use crate::fsys::MapFs;
use gix::bstr::ByteSlice;
use gix::ObjectId;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub type Res<T> = Result<T, String>;

/// The Git repository holding a project.
pub struct Repo {
    r: gix::Repository,
    pub root: PathBuf, // worktree root
    pub rel: String,   // project dir relative to root, slash-separated ("" = root)
}

/// A commit id.
pub type Hash = ObjectId;

/// Finds the repository containing project_dir; None outside Git.
pub fn open(project_dir: &Path) -> Res<Option<Repo>> {
    let abs = std::path::absolute(project_dir).map_err(|e| e.to_string())?;
    if gix::discover::upwards(&abs).is_err() {
        return Ok(None); // not in a Git repository
    }
    let r = gix::discover(&abs).map_err(|e| e.to_string())?;
    let Some(root) = r.workdir().map(|p| p.to_path_buf()) else { return Ok(None) };
    let root = std::fs::canonicalize(&root).unwrap_or(root);
    let abs = std::fs::canonicalize(&abs).unwrap_or(abs);
    let rel = abs.strip_prefix(&root).map_err(|e| e.to_string())?
        .components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/");
    Ok(Some(Repo { r, root, rel }))
}

impl Repo {
    /// Turns a ref (branch, remote branch, tag, sha) into a commit.
    pub fn resolve(&self, reference: &str) -> Res<Hash> {
        for cand in [reference.to_string(), format!("refs/remotes/origin/{reference}"), format!("refs/heads/{reference}")] {
            if let Ok(id) = self.r.rev_parse_single(cand.as_bytes().as_bstr()) {
                if let Ok(obj) = id.object() {
                    if let Ok(c) = obj.peel_to_commit() {
                        return Ok(c.id);
                    }
                }
            }
        }
        Err(format!("git ref {reference:?} not found"))
    }

    /// Whether HEAD points at a commit.
    pub fn has_head(&self) -> bool {
        self.r.head_id().is_ok()
    }

    pub fn head(&self) -> Res<Hash> {
        self.r.head_id().map(|id| id.detach()).map_err(|e| e.to_string())
    }

    /// The current branch name ("" when detached).
    pub fn branch(&self) -> String {
        match self.r.head_name() {
            Ok(Some(n)) if n.as_bstr().starts_with(b"refs/heads/") => n.shorten().to_string(),
            _ => String::new(),
        }
    }

    /// The tracking branch of the current branch, e.g. "origin/main".
    pub fn upstream(&self) -> String {
        let b = self.branch();
        if b.is_empty() {
            return String::new();
        }
        let cfg = self.r.config_snapshot();
        let remote = cfg.string(format!("branch.{b}.remote").as_str()).map(|s| s.to_string()).unwrap_or_default();
        let merge = cfg.string(format!("branch.{b}.merge").as_str()).map(|s| s.to_string()).unwrap_or_default();
        if remote.is_empty() {
            return String::new();
        }
        let short = merge.strip_prefix("refs/heads/").unwrap_or(&merge);
        format!("{remote}/{short}")
    }

    /// The best common ancestor of a and b.
    pub fn merge_base(&self, a: Hash, b: Hash) -> Res<Hash> {
        match self.r.merge_base(a, b) {
            Ok(Some(id)) => Ok(id.detach()),
            Ok(None) => Err(format!("no common ancestor between {} and {}", &a.to_string()[..7], &b.to_string()[..7])),
            Err(e) => Err(e.to_string()),
        }
    }

    /// The project directory as it is at commit c.
    pub fn fs(&self, c: Hash) -> Res<MapFs> {
        let commit = self.r.find_commit(c).map_err(|e| e.to_string())?;
        let tree = commit.tree_id().map_err(|e| e.to_string())?.detach();
        let mut out = BTreeMap::new();
        let prefix = if self.rel.is_empty() { String::new() } else { format!("{}/", self.rel) };
        self.walk(tree, "", &prefix, &mut out)?;
        Ok(MapFs(out))
    }

    fn walk(&self, tree: ObjectId, dir: &str, prefix: &str, out: &mut BTreeMap<String, Vec<u8>>) -> Res<()> {
        let t = self.r.find_tree(tree).map_err(|e| e.to_string())?;
        for e in t.iter() {
            let e = e.map_err(|e| e.to_string())?;
            let name = format!("{dir}{}", e.filename());
            let mode = e.mode();
            if mode.is_tree() {
                // only descend where the project lives
                let d = format!("{name}/");
                if prefix.starts_with(&d) || d.starts_with(prefix) {
                    self.walk(e.object_id(), &d, prefix, out)?;
                }
            } else if mode.is_blob() && name.starts_with(prefix) {
                let blob = self.r.find_blob(e.object_id()).map_err(|e| e.to_string())?;
                out.insert(name[prefix.len()..].to_string(), blob.data.clone());
            }
        }
        Ok(())
    }

    /// The configured user.name (or "").
    pub fn user(&self) -> String {
        self.r.config_snapshot().string("user.name").map(|s| s.to_string()).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fsys::Fsys;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) {
        let ok = Command::new("git").args(args).current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@example.com")
            .status().unwrap().success();
        assert!(ok, "git {args:?}");
    }

    #[test]
    fn files_at_commit_and_merge_base() {
        let tmp = std::env::temp_dir().join(format!("rizome-gitfs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("db/schema")).unwrap();
        git(&tmp, &["init", "-q", "-b", "main"]);
        std::fs::write(tmp.join("db/schema/a.sql"), "CREATE TABLE a (id int);\n").unwrap();
        git(&tmp, &["add", "."]);
        git(&tmp, &["commit", "-qm", "one"]);
        git(&tmp, &["checkout", "-qb", "feature"]);
        std::fs::write(tmp.join("db/schema/b.sql"), "CREATE TABLE b (id int);\n").unwrap();
        git(&tmp, &["add", "."]);
        git(&tmp, &["commit", "-qm", "two"]);

        let r = open(&tmp.join("db")).unwrap().unwrap();
        assert_eq!(r.rel, "db");
        assert_eq!(r.branch(), "feature");
        let head = r.head().unwrap();
        let main = r.resolve("main").unwrap();
        assert_eq!(r.merge_base(head, main).unwrap(), main);
        let at_main = r.fs(main).unwrap();
        assert_eq!(at_main.list("schema").unwrap().unwrap(), vec![("a.sql".to_string(), false)]);
        let at_head = r.fs(head).unwrap();
        assert!(at_head.read("schema/b.sql").unwrap().is_some());
        std::fs::remove_dir_all(&tmp).unwrap();
    }
}
