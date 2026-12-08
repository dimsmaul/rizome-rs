//! Where hashes live outside schema files: the local object store
//! (.rizome/, gitignored) and the engine state recorded in each target.

use crate::fsys::{self, Fsys};
use crate::model::is_empty;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The local store directory name, next to rizome.hcl.
pub const DIR: &str = ".rizome";

/// A content-addressed cache under .rizome/objects. Safe to delete.
#[derive(Clone, Debug)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn open(project_dir: impl AsRef<Path>) -> Store {
        Store { root: project_dir.as_ref().join(DIR) }
    }

    fn path(&self, key: &str) -> PathBuf {
        self.root.join("objects").join(&key[..2]).join(format!("{}.json", &key[2..]))
    }

    /// Loads an object; None when it is missing or unreadable.
    pub fn get<T: DeserializeOwned>(&self, key: &str) -> Option<T> {
        let b = std::fs::read(self.path(key)).ok()?;
        serde_json::from_slice(&b).ok()
    }

    /// Stores an object (best effort: the cache is an optimisation).
    pub fn put<T: Serialize>(&self, key: &str, v: &T) {
        let Ok(b) = go_json(v) else { return };
        let p = self.path(key);
        if std::fs::create_dir_all(p.parent().unwrap()).is_err() {
            return;
        }
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let tmp = PathBuf::from(format!("{}.{nanos}.tmp", p.display()));
        if std::fs::write(&tmp, b).is_ok() {
            let _ = std::fs::rename(tmp, p);
        }
    }

    /// Writes a generated output under .rizome/ (renders, plans, comments).
    pub fn write_file(&self, name: &str, data: &[u8]) -> std::io::Result<PathBuf> {
        let p = self.root.join(name);
        std::fs::create_dir_all(p.parent().unwrap())?;
        std::fs::write(&p, data)?;
        Ok(p)
    }
}

/// JSON like Go's json.Marshal: compact, with <, > and & escaped.
pub fn go_json<T: Serialize>(v: &T) -> serde_json::Result<Vec<u8>> {
    let s = serde_json::to_string(v)?;
    Ok(escape_html(&s).into_bytes())
}

/// JSON like Go's json.MarshalIndent(v, "", "  "): Marshal, then Indent
/// (raw values are re-indented too; empty [] and {} stay on one line).
pub fn go_json_indent<T: Serialize>(v: &T) -> serde_json::Result<String> {
    let compact = String::from_utf8(go_json(v)?).expect("utf-8");
    let mut out = String::with_capacity(compact.len() * 2);
    let (mut depth, mut in_str, mut esc, mut open) = (0usize, false, false, false);
    let newline = |out: &mut String, depth: usize| {
        out.push('\n');
        out.push_str(&"  ".repeat(depth));
    };
    for c in compact.chars() {
        if in_str {
            out.push(c);
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
            continue;
        }
        if open {
            open = false;
            if c == '}' || c == ']' {
                depth -= 1;
                out.push(c);
                continue;
            }
            newline(&mut out, depth);
        }
        match c {
            '"' => {
                in_str = true;
                out.push(c);
            }
            '{' | '[' => {
                out.push(c);
                depth += 1;
                open = true;
            }
            ',' => {
                out.push(c);
                newline(&mut out, depth);
            }
            ':' => out.push_str(": "),
            '}' | ']' => {
                depth -= 1;
                newline(&mut out, depth);
                out.push(c);
            }
            c => out.push(c),
        }
    }
    Ok(out)
}

/// Escapes <, >, & and U+2028/2029 inside a JSON text the way Go does.
/// They only occur inside strings in valid JSON, so a plain replace is safe.
pub fn escape_html(s: &str) -> String {
    s.replace('<', "\\u003c").replace('>', "\\u003e").replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028").replace('\u{2029}', "\\u2029")
}

/// Hashes a list of named contents into an object key.
pub fn key(kind: &str, parts: &BTreeMap<String, Vec<u8>>) -> String {
    let mut h = Sha256::new();
    h.update(format!("{kind}\n").as_bytes());
    for (n, b) in parts {
        h.update(format!("{n}\n{}\n", b.len()).as_bytes());
        h.update(b);
    }
    hex::encode(h.finalize())
}

/// Every file under dir (for cache keys). A missing dir is empty.
pub fn read_dir(fs: &dyn Fsys, dir: &str) -> std::io::Result<BTreeMap<String, Vec<u8>>> {
    let mut out = BTreeMap::new();
    for p in fsys::walk(fs, dir)?.unwrap_or_default() {
        let b = fs.read(&p)?.unwrap_or_default();
        out.insert(p, b);
    }
    Ok(out)
}

/// One row of rizome_migration.node_state on a target.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct NodeState {
    #[serde(rename = "node")]
    pub id: String,
    pub hash: String,      // migration hash applied (canonical, reference major)
    pub live_hash: String, // definition hash read back from this target's catalog
    #[serde(default, skip_serializing_if = "is_empty")]
    pub version: String,
    #[serde(default, skip_serializing_if = "is_empty")]
    pub changeset: String,
    pub applied_at: String, // RFC 3339
}

/// rizome_migration.target
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TargetState {
    #[serde(default, skip_serializing_if = "is_empty")]
    pub version: String,
    #[serde(default, skip_serializing_if = "is_empty")]
    pub snapshot: String,
}

/// A node whose live definition differs from what was applied.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriftItem {
    pub node: String,
    #[serde(rename = "stored_live_hash")]
    pub stored: String,
    #[serde(rename = "live_hash")]
    pub live: String, // "-" when the object is gone
}

/// Whether id matches one of the drift ignore patterns (Go path.Match).
pub fn ignored(id: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|p| path_match(p, id))
}

/// Go's path.Match: '*' matches any run of non-'/' chars, '?' one non-'/'
/// char, '[...]' a class, '\\' escapes. A malformed pattern matches nothing.
pub fn path_match(pattern: &str, name: &str) -> bool {
    fn class(p: &[char], c: char) -> Option<(bool, usize)> {
        // p starts after '['; returns (matched, chars consumed incl. ']')
        let mut i = 0;
        let negate = p.first() == Some(&'^');
        if negate {
            i += 1;
        }
        let mut matched = false;
        let mut first = true;
        loop {
            let ch = *p.get(i)?;
            if ch == ']' && !first {
                return Some((matched != negate, i + 1));
            }
            first = false;
            let mut lo = ch;
            if lo == '\\' {
                i += 1;
                lo = *p.get(i)?;
            }
            i += 1;
            let mut hi = lo;
            if p.get(i) == Some(&'-') && p.get(i + 1).is_some_and(|c| *c != ']') {
                i += 1;
                hi = *p.get(i)?;
                if hi == '\\' {
                    i += 1;
                    hi = *p.get(i)?;
                }
                i += 1;
            }
            if lo <= c && c <= hi {
                matched = true;
            }
        }
    }
    fn m(p: &[char], n: &[char]) -> bool {
        match p.first() {
            None => n.is_empty(),
            Some('*') => (0..=n.len()).take_while(|&k| k == 0 || n[k - 1] != '/').any(|k| m(&p[1..], &n[k..])),
            Some('?') => n.first().is_some_and(|c| *c != '/') && m(&p[1..], &n[1..]),
            Some('[') => match n.first() {
                Some(&c) if c != '/' => match class(&p[1..], c) {
                    Some((true, used)) => m(&p[1 + used..], &n[1..]),
                    _ => false,
                },
                _ => false,
            },
            Some('\\') => p.get(1).is_some_and(|c| n.first() == Some(c)) && m(&p[2..], &n[1..]),
            Some(c) => n.first() == Some(c) && m(&p[1..], &n[1..]),
        }
    }
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    m(&p, &n)
}

/// Compares stored live hashes with the live catalog. An object rizome never
/// applied is someone else's, unless it was added to an object rizome manages
/// (parent maps it to its owner); those come back with stored "-".
pub fn drift(stored: &BTreeMap<String, NodeState>, live: &BTreeMap<String, String>, parent: &BTreeMap<String, String>, ignore: &[String]) -> Vec<DriftItem> {
    let mut out = Vec::new();
    for (id, s) in stored {
        if ignored(id, ignore) {
            continue;
        }
        let l = live.get(id).cloned().unwrap_or_else(|| "-".into());
        if l != s.live_hash {
            out.push(DriftItem { node: id.clone(), stored: s.live_hash.clone(), live: l });
        }
    }
    for (id, l) in live {
        if stored.contains_key(id) || ignored(id, ignore) {
            continue;
        }
        if parent.get(id).is_some_and(|p| stored.contains_key(p)) {
            out.push(DriftItem { node: id.clone(), stored: "-".into(), live: l.clone() });
        }
    }
    out.sort_by(|a, b| a.node.cmp(&b.node));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_path_match() {
        assert!(path_match("table:public.events_p*", "table:public.events_p2026_01"));
        assert!(path_match("*:public._pgroll_*", "column:public._pgroll_x"));
        assert!(!path_match("a*", "a/b"));
        assert!(path_match("[a-c]x", "bx"));
        assert!(!path_match("[^a-c]x", "bx"));
        assert!(path_match("a?c", "abc"));
    }

    #[test]
    fn drift_items() {
        let mut stored = BTreeMap::new();
        stored.insert("table:public.t".to_string(), NodeState { id: "table:public.t".into(), live_hash: "a".into(), ..Default::default() });
        let mut live = BTreeMap::new();
        live.insert("table:public.t".to_string(), "b".to_string());
        live.insert("column:public.t.x".to_string(), "c".to_string());
        let mut parent = BTreeMap::new();
        parent.insert("column:public.t.x".to_string(), "table:public.t".to_string());
        let d = drift(&stored, &live, &parent, &[]);
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].node, "column:public.t.x");
        assert_eq!(d[0].stored, "-");
    }
}
