//! rizome.hcl, the hand-written project config.

use crate::hclfile;
use std::path::{Path, PathBuf};

/// The config file name. Always rizome.hcl.
pub const FILE_NAME: &str = "rizome.hcl";

#[derive(Clone, Debug, Default)]
pub struct Config {
    pub project: Project,
    pub planner: Option<Planner>,
    pub executors: Vec<Executor>,
    pub scratch: Option<Scratch>,
    pub drift: Option<Drift>,
    pub targets: Vec<Target>,
    pub dir: PathBuf, // directory holding rizome.hcl
}

#[derive(Clone, Debug, Default)]
pub struct Project {
    pub name: String,
    pub postgres: String, // reference major for hashes
    pub schema_dir: String,
    pub changes_dir: String,
    pub profiles_dir: String,
    pub versions_dir: String,
    pub base: String, // target ref for bases, default "main"
}

/// Planner block. "pg-schema-diff" names the planner the Go version uses;
/// the Rust port plans the same way and accepts the same value.
#[derive(Clone, Debug, Default)]
pub struct Planner {
    pub backend: String,
}

#[derive(Clone, Debug, Default)]
pub struct Executor {
    pub name: String,
    pub backend: String,
}

/// A local server (url) or a docker image.
#[derive(Clone, Debug, Default)]
pub struct Scratch {
    pub image: String,
    pub url: String,
}

#[derive(Clone, Debug, Default)]
pub struct Drift {
    pub ignore: Vec<String>,
}

/// A database rizome plans against and applies to.
#[derive(Clone, Debug, Default)]
pub struct Target {
    pub name: String,
    pub url: String,
    pub allow_force: bool,
    pub require_approval: bool,
    pub trusted: bool,       // may be pulled from
    pub profile: String,     // default selection for plan/apply
}

/// Reads dir/rizome.hcl.
pub fn load(dir: &Path) -> Result<Config, String> {
    let path = dir.join(FILE_NAME);
    let shown = path.display().to_string();
    let src = std::fs::read_to_string(&path).map_err(|e| format!("{shown}: {e}"))?;
    let f = hclfile::parse(&shown, &src, true)?;
    let mut c = Config { dir: dir.to_path_buf(), ..Default::default() };
    let projects = f.blocks("project");
    if projects.len() != 1 {
        return Err(format!("{shown}: want exactly one project block"));
    }
    let p = projects[0];
    c.project = Project {
        name: p.label(), postgres: p.str("postgres")?, schema_dir: p.str("schema_dir")?, changes_dir: p.str("changes_dir")?,
        profiles_dir: p.str("profiles_dir")?, versions_dir: p.str("versions_dir")?, base: p.str("base")?,
    };
    p.done()?;
    if let Some(b) = f.blocks("planner").first() {
        c.planner = Some(Planner { backend: b.str("backend")? });
        b.done()?;
    }
    for b in f.blocks("executor") {
        c.executors.push(Executor { name: b.label(), backend: b.str("backend")? });
        b.done()?;
    }
    if let Some(b) = f.blocks("scratch").first() {
        c.scratch = Some(Scratch { image: b.str("image")?, url: b.str("url")? });
        b.done()?;
    }
    if let Some(b) = f.blocks("drift").first() {
        c.drift = Some(Drift { ignore: b.list("ignore")?.unwrap_or_default() });
        b.done()?;
    }
    for b in f.blocks("target") {
        c.targets.push(Target {
            name: b.label(), url: b.required_str("url")?, allow_force: b.bool("allow_force")?,
            require_approval: b.bool("require_approval")?, trusted: b.bool("trusted")?, profile: b.str("profile")?,
        });
        b.done()?;
    }
    f.done()?;
    let p = &mut c.project;
    for (s, v) in [(&mut p.schema_dir, "schema"), (&mut p.changes_dir, "changes"), (&mut p.profiles_dir, "profiles"),
        (&mut p.versions_dir, "versions"), (&mut p.base, "main"), (&mut p.postgres, "18")] {
        if s.is_empty() {
            *s = v.to_string();
        }
    }
    if p.postgres.parse::<i32>().is_err() {
        return Err(format!("{shown}: project.postgres must be a major version like \"18\""));
    }
    if let Some(pl) = &c.planner {
        if !pl.backend.is_empty() && pl.backend != "pg-schema-diff" {
            return Err(format!("{shown}: planner backend {:?} is not supported; use \"pg-schema-diff\"", pl.backend));
        }
    }
    Ok(c)
}

impl Config {
    /// The reference Postgres major hashes are computed on.
    pub fn major(&self) -> i32 {
        self.project.postgres.parse().unwrap_or(0)
    }

    pub fn target(&self, name: &str) -> Option<&Target> {
        self.targets.iter().find(|t| t.name == name)
    }

    pub fn drift_ignore(&self) -> Vec<String> {
        self.drift.as_ref().map(|d| d.ignore.clone()).unwrap_or_default()
    }
}

/// The rizome.hcl written by rizome init.
pub fn template(name: &str) -> String {
    format!(r#"# Project config. Hand-written, committed. Rarely changes.

project "{name}" {{
  postgres     = "18"        # reference major: hashes are computed on this version
  schema_dir   = "schema"
  changes_dir  = "changes"
  profiles_dir = "profiles"
  versions_dir = "versions"
  base         = "main"      # branch changesets take their base hashes from
}}

planner {{
  backend = "pg-schema-diff"
}}

# Throwaway Postgres for check, verify and plan (ships with plpgsql_check).
# Default: a local docker container built from the rizome scratch image.
# scratch {{
#   url = env("RIZOME_SCRATCH_URL")   # or a local server you manage
# }}

# Objects that exist on purpose outside the schema, so they are not drift
drift {{
  ignore = []
}}

target "local" {{
  url         = env("LOCAL_DATABASE_URL")
  allow_force = true
  trusted     = true   # rizome pull may import from it
}}
"#)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_config() {
        std::env::set_var("PROD_DATABASE_URL", "postgres://prod");
        let c = load(Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/acme-db"))).unwrap();
        assert_eq!(c.project.name, "acme-db");
        assert_eq!(c.major(), 18);
        assert_eq!(c.target("prod").unwrap().url, "postgres://prod");
        assert!(c.target("prod").unwrap().require_approval);
        assert!(c.target("dev").unwrap().allow_force);
        assert_eq!(c.drift_ignore().len(), 2);
        assert_eq!(c.scratch.unwrap().image, "rizome-scratch:18");
    }
}
