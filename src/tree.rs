//! Tree: the hashed view of one schema tree (a ref or the working tree). It
//! is what gets cached in .rizome/objects and what changesets, conflicts,
//! profiles and versions are computed from. Its JSON is the Go layout, so
//! both implementations can share one cache.

use crate::graph::Graph;
use crate::model::{self, is_empty, is_false, nil_vec, null_vec, Kind, Pos, Requirement};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Tree {
    pub nodes: BTreeMap<String, TreeNode>,
    #[serde(serialize_with = "nil_vec", deserialize_with = "null_vec")]
    pub order: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty", deserialize_with = "null_vec")]
    pub warnings: model::Errors,
    pub verified: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TreeNode {
    pub kind: Kind,
    pub hash: String,
    pub iface: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty", deserialize_with = "null_vec")]
    pub uses: Vec<String>,
    #[serde(default, skip_serializing_if = "is_empty")]
    pub feature: String, // effective (inherited from the table)
    #[serde(default, rename = "own_feature", skip_serializing_if = "is_empty")]
    pub own: String,
    #[serde(default, skip_serializing_if = "is_empty")]
    pub parent: String,
    #[serde(default)]
    pub pos: Pos,
    #[serde(default, skip_serializing_if = "is_false")]
    pub online: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty", deserialize_with = "null_vec")]
    pub requires: Vec<Requirement>,
    #[serde(default, rename = "declared_uses", skip_serializing_if = "Vec::is_empty", deserialize_with = "null_vec")]
    pub declared: Vec<String>,
    pub def: Box<RawValue>,
}

impl TreeNode {
    pub fn def_str(&self) -> &str {
        self.def.get()
    }
}

impl Tree {
    /// Summarises a graph whose nodes are attached to their source.
    pub fn new(g: &Graph, order: Vec<String>, verified: bool, warnings: model::Errors) -> Tree {
        let hashes = g.compute();
        let mut nodes = BTreeMap::new();
        for (id, n) in &g.nodes {
            let h = &hashes[id];
            let mut tn = TreeNode {
                kind: n.kind, hash: h.full.clone(), iface: h.iface.clone(), uses: g.uses(id), feature: g.feature(id),
                own: String::new(), parent: String::new(), pos: Pos::default(), online: false, requires: vec![], declared: vec![],
                def: RawValue::from_string(n.def.clone()).expect("canonical definitions are JSON"),
            };
            if let Some(s) = &n.src {
                tn.own = s.feature.clone();
                tn.parent = s.parent.clone();
                tn.pos = s.pos.clone();
                tn.online = s.online;
                tn.requires = s.requires.clone();
                tn.declared = s.uses.clone();
            }
            nodes.insert(id.clone(), tn);
        }
        Tree { nodes, order, warnings, verified }
    }

    /// A node's hash, or "-" when the node does not exist.
    pub fn hash(&self, id: &str) -> String {
        self.nodes.get(id).map(|n| n.hash.clone()).unwrap_or_else(|| "-".into())
    }

    /// The nodes using id, sorted.
    pub fn used_by(&self, id: &str) -> Vec<String> {
        self.nodes.iter().filter(|(_, n)| n.uses.iter().any(|u| u == id)).map(|(k, _)| k.clone()).collect()
    }
}

/// Hash of id in an optional tree ("-" when absent).
pub fn hash_in(t: Option<&Tree>, id: &str) -> String {
    t.map(|t| t.hash(id)).unwrap_or_else(|| "-".into())
}

/// One node that differs between two trees.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    #[serde(rename = "node")]
    pub id: String,
    pub base: String,
    pub new: String,
    pub change: String,
    pub op: String, // created, removed, changed, recreated
}

/// The nodes that differ from base to cur, in dependency order (removed
/// nodes last). Descriptions are one line each (CS-2).
pub fn diff(base: Option<&Tree>, cur: &Tree) -> Vec<Change> {
    let mut out = Vec::new();
    for id in &cur.order {
        let n = &cur.nodes[id];
        let b = hash_in(base, id);
        if b == n.hash {
            continue;
        }
        let mut c = Change { id: id.clone(), base: b.clone(), new: n.hash.clone(), change: String::new(), op: String::new() };
        if b == "-" {
            c.op = "created".into();
            c.change = "created".into();
        } else {
            let base = base.unwrap();
            let bn = &base.nodes[id];
            if bn.def_str() == n.def_str() {
                c.op = "recreated".into();
                c.change = recreated(base, cur, id);
            } else {
                c.op = "changed".into();
                c.change = describe(n.kind, bn, n);
            }
        }
        out.push(c);
    }
    if let Some(base) = base {
        let removed: Vec<&String> = base.nodes.keys().filter(|id| !cur.nodes.contains_key(*id)).collect();
        for id in removed {
            out.push(Change { id: id.clone(), base: base.hash(id), new: "-".into(), op: "removed".into(), change: "removed".into() });
        }
    }
    out
}

fn short(id: &str) -> String {
    let s = &id[id.find(':').map(|i| i + 1).unwrap_or(0)..];
    if let Some(i) = s.find('.') {
        if !s[..i].contains('(') {
            return s[i + 1..].to_string();
        }
    }
    s.to_string()
}

fn recreated(base: &Tree, cur: &Tree, id: &str) -> String {
    let mut why = Vec::new();
    for u in &cur.nodes[id].uses {
        match base.nodes.get(u) {
            Some(bu) if bu.iface == cur.nodes[u].iface => {}
            _ => why.push(short(u)),
        }
    }
    let verb = if cur.nodes[id].kind == Kind::Index { "rebuilt" } else { "recreated" };
    if why.is_empty() {
        return verb.into();
    }
    format!("{verb} (uses {})", why.join(", "))
}

/// Go's fmt %v of a decoded JSON value.
fn go_v(v: Option<&serde_json::Value>) -> String {
    use serde_json::Value as V;
    match v {
        None | Some(V::Null) => "<nil>".into(),
        Some(V::String(s)) => s.clone(),
        Some(V::Bool(b)) => b.to_string(),
        Some(V::Number(n)) => n.to_string(),
        Some(V::Array(a)) => format!("[{}]", a.iter().map(|x| go_v(Some(x))).collect::<Vec<_>>().join(" ")),
        Some(V::Object(m)) => format!("map[{}]", m.iter().map(|(k, x)| format!("{k}:{}", go_v(Some(x)))).collect::<Vec<_>>().join(" ")),
    }
}

/// Go's %q of a value (strings quoted, nil as %!q(<nil>)).
fn go_q(v: Option<&serde_json::Value>) -> String {
    match v {
        Some(serde_json::Value::String(s)) => format!("{s:?}"),
        None | Some(serde_json::Value::Null) => "%!q(<nil>)".into(),
        Some(other) => format!("%!q({})", go_v(Some(other))),
    }
}

fn describe(k: Kind, a: &TreeNode, b: &TreeNode) -> String {
    let x: serde_json::Map<String, serde_json::Value> = serde_json::from_str(a.def_str()).unwrap_or_default();
    let y: serde_json::Map<String, serde_json::Value> = serde_json::from_str(b.def_str()).unwrap_or_default();
    let mut parts = Vec::new();
    if k == Kind::Column {
        if x.get("type") != y.get("type") {
            parts.push(format!("type {} → {}", go_v(x.get("type")), go_v(y.get("type"))));
        }
        if x.get("not_null") != y.get("not_null") {
            parts.push(if y.get("not_null") == Some(&serde_json::Value::Bool(true)) { "now NOT NULL" } else { "now nullable" }.to_string());
        }
        if x.get("default") != y.get("default") {
            parts.push(format!("default {} → {}", go_q(x.get("default")), go_q(y.get("default"))));
        }
        if go_v(x.get("constraints")) != go_v(y.get("constraints")) {
            parts.push("constraints changed".into());
        }
        if x.get("identity") != y.get("identity") || x.get("generated") != y.get("generated") || x.get("collation") != y.get("collation") {
            parts.push("identity/generated/collation changed".into());
        }
    }
    if k == Kind::Function {
        if x.get("def") == y.get("def") {
            return "privileges changed".into();
        }
        if a.iface == b.iface {
            return "body changed".into();
        }
        return "signature changed".into();
    }
    if k == Kind::View && go_v(x.get("columns")) != go_v(y.get("columns")) {
        return "columns changed".into();
    }
    if parts.is_empty() {
        return "definition changed".into();
    }
    parts.join(", ")
}
