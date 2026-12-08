//! Profiles (named node selections) resolved against a schema tree with the
//! PRD 8.1 selection rules.

use crate::fsys::{self, Fsys};
use crate::hclfile;
use crate::model::{self, is_empty, nil_vec, Errors, Kind, Pos};
use crate::tree::Tree;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

/// The built-in profile that selects every node (VR-3).
pub const BASE: &str = "base";

/// profiles/<name>.profile
#[derive(Clone, Debug, Default, Serialize)]
pub struct Profile {
    pub name: String,
    pub revision: i64,
    #[serde(skip_serializing_if = "is_empty")]
    pub description: String,
    #[serde(skip_serializing_if = "is_empty")]
    pub extends: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub features: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub nodes: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    pub file: String,
}

pub type Profiles = BTreeMap<String, Profile>;

/// Every profile in dir, keyed by name.
pub fn load(fs: &dyn Fsys, dir: &str) -> Result<Profiles, String> {
    let mut out = Profiles::new();
    let Some(entries) = fs.list(dir).map_err(|e| e.to_string())? else { return Ok(out) };
    for (name, is_dir) in entries {
        if is_dir || !name.ends_with(".profile") {
            continue;
        }
        let p = fsys::join(dir, &name);
        let src = fsys::read_string(fs, &p).map_err(|e| e.to_string())?;
        let f = hclfile::parse(&p, &src, false)?;
        for b in f.blocks("profile") {
            let pr = Profile {
                name: b.label(), revision: b.int("revision")?, description: b.str("description")?, extends: b.str("extends")?,
                features: b.list("features")?.unwrap_or_default(), nodes: b.list("nodes")?.unwrap_or_default(),
                exclude: b.list("exclude")?.unwrap_or_default(), file: p.clone(),
            };
            b.done()?;
            if pr.name == BASE {
                return Err(format!("{p}: {BASE:?} is reserved for the whole base schema"));
            }
            if let Some(prev) = out.get(&pr.name) {
                return Err(format!("{p}: profile {:?} is also defined in {}", pr.name, prev.file));
            }
            out.insert(pr.name.clone(), pr);
        }
        f.done()?;
    }
    Ok(out)
}

/// A node a profile does not ship, with the reason.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LeftOut {
    pub node: String,
    pub reason: String,
}

/// What a profile ships (PF-4).
#[derive(Clone, Debug, Default, Serialize)]
pub struct Resolution {
    pub profile: String,
    pub revision: i64,
    #[serde(serialize_with = "nil_vec")]
    pub shipped: Vec<String>,
    #[serde(serialize_with = "nil_vec")]
    pub left_out: Vec<LeftOut>,
    #[serde(rename = "behavioural_left_out", skip_serializing_if = "Vec::is_empty")]
    pub behavioural: Vec<LeftOut>, // triggers (FN-7)
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub refused: Vec<LeftOut>, // explicitly selected but cannot ship
}

impl Resolution {
    pub fn ships(&self, id: &str) -> bool {
        self.shipped.iter().any(|s| s == id)
    }
}

// Codes for profile problems.
pub const CODE_UNKNOWN_PROFILE: &str = "UNKNOWN_PROFILE";
pub const CODE_PROFILE_CYCLE: &str = "PROFILE_CYCLE";
pub const CODE_UNKNOWN_NODE: &str = "UNKNOWN_NODE";
pub const CODE_REFUSED: &str = "SELECTION_REFUSED";

fn with_base(all: &Profiles) -> Profiles {
    let mut out = all.clone();
    out.insert(BASE.into(), Profile { name: BASE.into(), nodes: vec!["*".into()], ..Default::default() });
    out
}

/// Applies the selection rules: nodes are opt-in (by feature or ID), a node
/// ships only if everything it uses ships, and exclusion cascades.
pub fn resolve(name: &str, all: &Profiles, t: &Tree) -> Result<(Resolution, Errors), Errors> {
    let mut r = Resolution { profile: name.into(), ..Default::default() };
    let (mut features, mut nodes, mut exclude) = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    let all = with_base(all);
    let mut errs = Errors::new();
    let mut seen = BTreeSet::new();
    let mut n = name.to_string();
    while !n.is_empty() {
        let Some(p) = all.get(&n) else {
            return Err(vec![model::Error { code: CODE_UNKNOWN_PROFILE.into(), msg: format!("profile {n} does not exist"),
                fix: "check profiles/ or extends".into(), ..Default::default() }]);
        };
        if !seen.insert(n.clone()) {
            return Err(vec![model::Error { code: CODE_PROFILE_CYCLE.into(), pos: Pos { file: p.file.clone(), line: 0 },
                msg: format!("extends loops back to {n}"), fix: "remove one extends".into(), ..Default::default() }]);
        }
        if n == name {
            r.revision = p.revision;
        }
        features.extend(p.features.iter().cloned());
        for id in &p.nodes {
            nodes.insert(id.clone());
            if id != "*" && !t.nodes.contains_key(id) {
                errs.push(model::Error::new(CODE_UNKNOWN_NODE, id, Pos { file: p.file.clone(), line: 0 },
                    format!("profile {} selects a node that is not in the schema", p.name), format!("fix the ID in {}", p.file)));
            }
        }
        exclude.extend(p.exclude.iter().cloned());
        n = p.extends.clone();
    }
    let mut ship: BTreeSet<String> = BTreeSet::new();
    let mut reason: BTreeMap<String, String> = BTreeMap::new();
    for id in &t.order {
        let tn = &t.nodes[id];
        if exclude.contains(id) {
            reason.insert(id.clone(), "excluded by the profile".into());
        } else if nodes.contains(id) || nodes.contains("*") || (!tn.feature.is_empty() && features.contains(&tn.feature)) {
            ship.insert(id.clone());
        } else if tn.feature.is_empty() {
            reason.insert(id.clone(), "no feature label and not selected by ID".into());
        } else {
            reason.insert(id.clone(), format!("feature {} is not selected", tn.feature));
        }
        if !ship.contains(id) {
            continue;
        }
        for u in &tn.uses {
            if t.nodes.contains_key(u) && !ship.contains(u) {
                ship.remove(id);
                let mut why = format!("needs {u}");
                let f = &t.nodes[u].feature;
                if !f.is_empty() {
                    why += &format!(" from feature {f}");
                }
                reason.insert(id.clone(), why.clone());
                if nodes.contains(id) {
                    r.refused.push(LeftOut { node: id.clone(), reason: why.clone() });
                    errs.push(model::Error::new(CODE_REFUSED, id, Pos { file: all[name].file.clone(), line: 0 },
                        format!("selected explicitly but {why}"), format!("select {u} too, or drop {id} from the profile")));
                }
                break;
            }
        }
    }
    for id in &t.order {
        if ship.contains(id) {
            r.shipped.push(id.clone());
            continue;
        }
        let lo = LeftOut { node: id.clone(), reason: reason.get(id).cloned().unwrap_or_default() };
        if t.nodes[id].kind == Kind::Trigger {
            r.behavioural.push(lo.clone());
        }
        r.left_out.push(lo);
    }
    Ok((r, errs))
}
