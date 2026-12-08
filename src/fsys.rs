//! Read-only project files: the working tree on disk, or a Git commit.
//! Paths are slash-separated and relative to the project root.

use std::path::{Path, PathBuf};

pub trait Fsys: Send + Sync {
    /// The file's bytes, or None if it does not exist.
    fn read(&self, path: &str) -> std::io::Result<Option<Vec<u8>>>;
    /// Entries of a directory as (name, is_dir), sorted by name; None if missing.
    fn list(&self, dir: &str) -> std::io::Result<Option<Vec<(String, bool)>>>;
}

/// Every file under dir, sorted by path (fs.WalkDir order). Missing dir = None.
pub fn walk(fs: &dyn Fsys, dir: &str) -> std::io::Result<Option<Vec<String>>> {
    let Some(entries) = fs.list(dir)? else { return Ok(None) };
    let mut out = Vec::new();
    for (name, is_dir) in entries {
        let p = join(dir, &name);
        if is_dir {
            out.extend(walk(fs, &p)?.unwrap_or_default());
        } else {
            out.push(p);
        }
    }
    Ok(Some(out))
}

pub fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() || dir == "." { name.to_string() } else { format!("{}/{name}", dir.trim_end_matches('/')) }
}

pub fn read_string(fs: &dyn Fsys, path: &str) -> std::io::Result<String> {
    match fs.read(path)? {
        Some(b) => String::from_utf8(b).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, format!("{path}: {e}"))),
        None => Err(std::io::Error::new(std::io::ErrorKind::NotFound, format!("open {path}: file does not exist"))),
    }
}

/// Files held in memory (a Git commit), keyed by slash path.
#[derive(Clone, Debug, Default)]
pub struct MapFs(pub std::collections::BTreeMap<String, Vec<u8>>);

impl Fsys for MapFs {
    fn read(&self, path: &str) -> std::io::Result<Option<Vec<u8>>> {
        Ok(self.0.get(path).cloned())
    }

    fn list(&self, dir: &str) -> std::io::Result<Option<Vec<(String, bool)>>> {
        let prefix = if dir.is_empty() || dir == "." { String::new() } else { format!("{}/", dir.trim_end_matches('/')) };
        let mut out = std::collections::BTreeMap::new();
        for p in self.0.keys() {
            if let Some(rest) = p.strip_prefix(&prefix) {
                match rest.split_once('/') {
                    Some((d, _)) => out.insert(d.to_string(), true),
                    None => out.insert(rest.to_string(), false),
                };
            }
        }
        if out.is_empty() {
            return Ok(None);
        }
        Ok(Some(out.into_iter().collect()))
    }
}

/// The files on disk under a root.
pub struct DirFs(pub PathBuf);

impl DirFs {
    pub fn new(root: impl AsRef<Path>) -> DirFs {
        DirFs(root.as_ref().to_path_buf())
    }
}

impl Fsys for DirFs {
    fn read(&self, path: &str) -> std::io::Result<Option<Vec<u8>>> {
        match std::fs::read(self.0.join(path)) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn list(&self, dir: &str) -> std::io::Result<Option<Vec<(String, bool)>>> {
        let rd = match std::fs::read_dir(self.0.join(dir)) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let mut out = Vec::new();
        for e in rd {
            let e = e?;
            out.push((e.file_name().to_string_lossy().into_owned(), e.file_type()?.is_dir()));
        }
        out.sort();
        Ok(Some(out))
    }
}
