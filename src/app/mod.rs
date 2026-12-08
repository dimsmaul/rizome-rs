//! Runs Rizome's commands: wires the database-neutral core to the Postgres
//! adapter, Git and the local store.

mod apply;
mod branch;
mod diagram;
mod history;
mod release;
mod targetops;
mod tooling;
mod render;
mod verify;

pub use apply::*;
pub use branch::*;
pub use diagram::*;
pub use history::*;
pub use release::*;
pub use targetops::*;
pub use tooling::*;
pub use verify::*;

use crate::changeset::{self, Changeset};
use crate::config::{self, Config};
use crate::fsys::{self, DirFs, Fsys};
use crate::gitfs::{self, Repo};
use crate::model::{self, Errors, Schema};
use crate::postgres::{self, Scratch, TempDB};
use crate::profile::{self, Profiles};
use crate::state::{self, Store};
use crate::tree::Tree;
use crate::version::{self, Version};
use serde::Serialize;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

// Error codes of the app layer.
pub const CODE_NO_PROJECT: &str = "NO_PROJECT";
pub const CODE_CONFIG: &str = "CONFIG_INVALID";
pub const CODE_GIT: &str = "GIT_UNAVAILABLE";
pub const CODE_FILES: &str = "FILE_INVALID";
pub const CODE_NO_TARGET: &str = "UNKNOWN_TARGET";
pub const CODE_NOT_ALLOWED: &str = "NOT_ALLOWED";
pub const CODE_NO_CHANGESET: &str = "CHANGESET_MISSING";
pub const CODE_STALE: &str = "CHANGESET_STALE";
pub const CODE_CONFLICT: &str = "BASE_CONFLICT";
pub const CODE_EXISTS: &str = "ALREADY_EXISTS";
pub const CODE_BAD_INPUT: &str = "BAD_INPUT";
pub const CODE_SEQUENCE: &str = "SEQUENCE_NOT_SERIAL";

/// A single error as Errors.
pub fn fail(code: &str, msg: impl Into<String>, fix: impl Into<String>) -> Errors {
    vec![model::Error { code: code.into(), msg: msg.into(), fix: fix.into(), ..Default::default() }]
}

/// One schema project (the folder holding rizome.hcl).
pub struct Project {
    pub dir: PathBuf,
    pub cfg: Config,
    pub repo: Option<Repo>,
    pub store: Store,
    pub progress: bool, // progress messages on stderr
    pub now: fn() -> chrono::DateTime<chrono::Local>,
    scratches: Mutex<HashMap<i32, Scratch>>,
}

/// Locates rizome.hcl in dir, dir/db or a parent of dir.
pub fn find(dir: &Path) -> Result<PathBuf, String> {
    let abs = std::path::absolute(dir).map_err(|e| e.to_string())?;
    let mut d = abs.as_path();
    loop {
        for cand in [d.to_path_buf(), d.join("db")] {
            if cand.join(config::FILE_NAME).exists() {
                return Ok(cand);
            }
        }
        match d.parent() {
            Some(p) => d = p,
            None => return Err(format!("no {} in {} or its parents", config::FILE_NAME, abs.display())),
        }
    }
}

/// Loads the project around dir.
pub fn open(dir: &Path, progress: bool) -> Result<Project, Errors> {
    let root = find(dir).map_err(|e| fail(CODE_NO_PROJECT, e, "run rizome init, or pass --project <dir>"))?;
    let cfg = config::load(&root).map_err(|e| fail(CODE_CONFIG, e, format!("fix {}", config::FILE_NAME)))?;
    let repo = gitfs::open(&root).map_err(|e| fail(CODE_GIT, e, ""))?;
    Ok(Project { store: Store::open(&root), dir: root, cfg, repo, progress, now: chrono::Local::now, scratches: Default::default() })
}

pub fn scratch_err(err: impl std::fmt::Display) -> Errors {
    fail(postgres::CODE_SCRATCH, err.to_string(), "start Docker (rizome runs a local scratch container), or set scratch.url to a local Postgres")
}

/// The project's files at one point: the working tree or a commit.
#[derive(Clone, Serialize)]
pub struct Source {
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub commit: String,
    #[serde(skip)]
    pub fs: Option<Arc<dyn Fsys>>,
}

impl Source {
    pub fn fs(&self) -> &dyn Fsys {
        self.fs.as_deref().expect("source has files")
    }
}

/// Everything read from one Source.
#[derive(Clone)]
pub struct Loaded {
    pub source: Source,
    pub schema: Schema,
    pub tree: Tree,
    pub changesets: Vec<Changeset>,
    pub profiles: Profiles,
    pub versions: Vec<Version>,
}

impl Loaded {
    pub fn empty(name: &str) -> Loaded {
        Loaded {
            source: Source { name: name.into(), commit: String::new(), fs: None },
            schema: Schema::default(),
            tree: Tree { nodes: Default::default(), order: vec![], warnings: vec![], verified: false },
            changesets: vec![], profiles: Default::default(), versions: vec![],
        }
    }
}

impl Project {
    pub fn logf(&self, msg: impl AsRef<str>) {
        if self.progress {
            eprintln!("{}", msg.as_ref());
        }
    }

    /// Moves the local store (bundles: the cache must never live inside one).
    pub fn use_cache(&mut self, dir: &Path) {
        self.store = Store::open(dir);
    }

    /// Makes the project use s for its major (tests, embedding).
    pub fn use_scratch(&self, s: Scratch) {
        self.scratches.lock().unwrap().insert(s.major, s);
    }

    /// The scratch server for a Postgres major.
    pub async fn scratch(&self, major: i32) -> postgres::Res<Scratch> {
        if let Some(s) = self.scratches.lock().unwrap().get(&major) {
            return Ok(s.clone());
        }
        let s = match self.cfg.scratch.as_ref().filter(|s| !s.url.is_empty()) {
            Some(sc) => {
                let s = postgres::open_scratch(&sc.url).await?;
                if s.major != major {
                    return Err(format!("scratch server is Postgres {}, but {major} is needed; unset scratch.url to use docker", s.major).into());
                }
                s
            }
            None => {
                let image = match &self.cfg.scratch {
                    Some(sc) if major == self.cfg.major() => sc.image.clone(),
                    _ => String::new(),
                };
                self.logf(format!("scratch: Postgres {major} in docker container rizome-scratch-{major}"));
                postgres::start_scratch(&image, major).await?
            }
        };
        self.scratches.lock().unwrap().insert(major, s.clone());
        Ok(s)
    }

    /// The files on disk.
    pub fn working_tree(&self) -> Source {
        Source { name: "working tree".into(), commit: String::new(), fs: Some(Arc::new(DirFs::new(&self.dir))) }
    }

    /// The project at a Git ref.
    pub fn at(&self, reference: &str) -> Result<Source, Errors> {
        let Some(repo) = &self.repo else {
            return Err(fail(CODE_GIT, "the project is not in a Git repository", "git init, or run without a ref"));
        };
        let h = repo.resolve(reference).map_err(|e| fail(CODE_GIT, e, format!("fetch the ref (git fetch origin {reference})")))?;
        let fs = repo.fs(h).map_err(|e| fail(CODE_GIT, e, ""))?;
        let hs = h.to_string();
        Ok(Source { name: format!("{reference}@{}", &hs[..7]), commit: hs, fs: Some(Arc::new(fs)) })
    }

    /// The project at the merge base of HEAD and ref.
    pub fn merge_base(&self, reference: &str) -> Result<Source, Errors> {
        let repo = self.repo.as_ref().filter(|r| r.has_head())
            .ok_or_else(|| fail(CODE_GIT, "no Git history to take base hashes from", "commit first (git commit)"))?;
        let head = repo.head().map_err(|e| fail(CODE_GIT, e, ""))?;
        let other = repo.resolve(reference).map_err(|e| fail(CODE_GIT, e, "fetch the ref, or set project.base in rizome.hcl"))?;
        let mb = repo.merge_base(head, other).map_err(|e| fail(CODE_GIT, e, ""))?;
        let mbs = mb.to_string();
        let mut src = self.at(&mbs)?;
        src.name = format!("merge base with {reference}@{}", &mbs[..7]);
        Ok(src)
    }

    /// Parses a source, computes its tree (cached in .rizome/objects, or built
    /// on the scratch database) and reads its changesets, profiles and versions.
    pub async fn load(&self, src: Source) -> Result<Loaded, Errors> {
        let pr = &self.cfg.project;
        let fs = src.fs();
        let changesets = changeset::load(fs, &pr.changes_dir)
            .map_err(|e| fail(CODE_FILES, e, "fix the changeset file, or regenerate it with rizome change --update"))?;
        let profiles = profile::load(fs, &pr.profiles_dir).map_err(|e| fail(CODE_FILES, e, "fix the profile file"))?;
        let versions = version::load(fs, &pr.versions_dir).map_err(|e| fail(CODE_FILES, e, "version files are generated; restore it from Git"))?;
        let schema = match postgres::parse_dir(fs, &pr.schema_dir) {
            Ok(s) => s,
            Err(postgres::ParseError::Schema(_, errs)) => return Err(errs),
            Err(postgres::ParseError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => Schema::default(),
            Err(postgres::ParseError::Io(e)) => return Err(fail(CODE_FILES, e.to_string(), "")),
        };
        let files = state::read_dir(fs, &pr.schema_dir).map_err(|e| fail(CODE_FILES, e.to_string(), ""))?;
        let key = state::key(&format!("tree/v1/pg{}", self.cfg.major()), &files);
        let tree = match self.store.get::<Tree>(&key) {
            Some(t) => t,
            None => {
                let s = self.scratch(self.cfg.major()).await.map_err(scratch_err)?;
                let db = s.create().await.map_err(scratch_err)?;
                let a = postgres::analyze(&db, &schema).await;
                db.drop_db().await;
                let a = a?;
                let t = Tree::new(&a.catalog.graph, a.order, a.verified, a.warnings);
                self.store.put(&key, &t);
                t
            }
        };
        Ok(Loaded { source: src, schema, tree, changesets, profiles, versions })
    }

    /// Builds a schema on a scratch database of the given major, then prunes
    /// the nodes keep rejects (profiles). The caller drops the database.
    pub async fn build(&self, major: i32, sch: &Schema, keep: Option<&dyn Fn(&str) -> bool>) -> Result<TempDB, Errors> {
        let s = self.scratch(major).await.map_err(scratch_err)?;
        let db = s.create().await.map_err(scratch_err)?;
        let errs = postgres::build(&db.db, sch).await;
        if !errs.is_empty() {
            db.drop_db().await;
            return Err(errs);
        }
        if let Some(keep) = keep {
            let declared = |id: &str| sch.nodes.contains_key(id);
            if let Err(e) = postgres::prune(&db.db, Some(&declared), keep).await {
                db.drop_db().await;
                return Err(fail(postgres::CODE_PLAN_FAILED, e.to_string(), ""));
            }
        }
        Ok(db)
    }

    /// The git user, else the OS user.
    pub fn author(&self) -> String {
        if let Some(u) = self.repo.as_ref().map(|r| r.user()).filter(|u| !u.is_empty()) {
            return u;
        }
        for k in ["USER", "USERNAME"] {
            if let Ok(u) = std::env::var(k) {
                if !u.is_empty() {
                    return u;
                }
            }
        }
        "unknown".into()
    }

    pub fn today(&self) -> String {
        (self.now)().format("%Y-%m-%d").to_string()
    }
}

/// The folding rule for schemas (see postgres::read_catalog).
pub fn declared_in<'a>(schemas: &'a [&'a Schema]) -> impl Fn(&str) -> bool + 'a {
    move |id: &str| schemas.iter().any(|s| s.nodes.contains_key(id))
}

/// The @rizome:online index nodes of a schema.
pub fn online(s: &Schema) -> BTreeSet<String> {
    s.nodes.iter().filter(|(_, n)| n.online).map(|(id, _)| id.clone()).collect()
}
