//! Dependency graph of schema nodes and the hashes computed over it.
//! Database-neutral: adapters fill it with each node's canonical definition
//! and the edges they detect.

use crate::model::{self, Errors, Kind};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// One schema object as read from a catalog.
#[derive(Clone, Debug)]
pub struct Node {
    pub id: String,
    pub kind: Kind,
    pub def: String,   // canonical definition (JSON); the full hash covers it
    pub iface: String, // the part dependents rely on (JSON); the interface hash covers it
    pub src: Option<model::Node>,
}

/// Nodes and "uses" edges.
#[derive(Clone, Debug, Default)]
pub struct Graph {
    pub nodes: BTreeMap<String, Node>,
    uses: HashMap<String, BTreeSet<String>>,
    used: HashMap<String, BTreeSet<String>>,
}

impl Graph {
    pub fn add(&mut self, n: Node) {
        self.nodes.insert(n.id.clone(), n);
    }

    /// Records that from uses to. Self edges are ignored.
    pub fn use_(&mut self, from: &str, to: &str) {
        if from == to || from.is_empty() || to.is_empty() {
            return;
        }
        self.uses.entry(from.to_string()).or_default().insert(to.to_string());
        self.used.entry(to.to_string()).or_default().insert(from.to_string());
    }

    /// What id uses, sorted.
    pub fn uses(&self, id: &str) -> Vec<String> {
        self.uses.get(id).map(|s| s.iter().cloned().collect()).unwrap_or_default()
    }

    /// What uses id, sorted.
    pub fn used_by(&self, id: &str) -> Vec<String> {
        self.used.get(id).map(|s| s.iter().cloned().collect()).unwrap_or_default()
    }

    /// Every node, sorted.
    pub fn ids(&self) -> Vec<String> {
        self.nodes.keys().cloned().collect()
    }

    /// Everything that transitively uses any of ids, sorted, excluding ids.
    pub fn dependents(&self, ids: &[String]) -> Vec<String> {
        let start: BTreeSet<&String> = ids.iter().collect();
        let mut seen = BTreeSet::new();
        let mut stack: Vec<String> = ids.to_vec();
        while let Some(id) = stack.pop() {
            for d in self.used_by(&id) {
                if seen.insert(d.clone()) {
                    stack.push(d);
                }
            }
        }
        seen.into_iter().filter(|id| !start.contains(id)).collect()
    }

    /// Every node in dependency order (what a node uses comes first); ties
    /// are broken by ID, so the order is deterministic.
    pub fn order(&self) -> Result<Vec<String>, CycleError> {
        let mut indeg: HashMap<&str, usize> = HashMap::new();
        for id in self.nodes.keys() {
            let n = self.uses(id).iter().filter(|u| self.nodes.contains_key(*u)).count();
            indeg.insert(id, n);
        }
        let mut ready: Vec<String> = self.nodes.keys().filter(|id| indeg[id.as_str()] == 0).cloned().collect();
        let mut out = Vec::new();
        while !ready.is_empty() {
            let id = ready.remove(0);
            let mut next = Vec::new();
            for d in self.used_by(&id) {
                let Some((k, _)) = self.nodes.get_key_value(&d) else { continue };
                let e = indeg.get_mut(k.as_str()).unwrap();
                *e -= 1;
                if *e == 0 {
                    next.push(d);
                }
            }
            out.push(id);
            ready.extend(next);
            ready.sort();
        }
        if out.len() < self.nodes.len() {
            return Err(CycleError { path: self.cycle(&indeg) });
        }
        Ok(out)
    }

    /// Finds one cycle among the nodes left with indegree > 0.
    fn cycle(&self, indeg: &HashMap<&str, usize>) -> Vec<String> {
        let start = self.nodes.keys().find(|id| indeg[id.as_str()] > 0).cloned().unwrap_or_default();
        let mut pos: HashMap<String, usize> = HashMap::new();
        let mut path: Vec<String> = Vec::new();
        let mut id = start;
        loop {
            if let Some(&i) = pos.get(&id) {
                let mut p = path[i..].to_vec();
                p.push(id);
                return p;
            }
            pos.insert(id.clone(), path.len());
            path.push(id.clone());
            if let Some(u) = self.uses(&id).into_iter().find(|u| indeg.get(u.as_str()).copied().unwrap_or(0) > 0) {
                id = u;
            }
        }
    }

    /// The hashes of every node (GR-4). A node's migration hash covers its own
    /// definition and only the interface hashes of what it uses.
    pub fn compute(&self) -> BTreeMap<String, Hashes> {
        let iface: HashMap<&str, String> = self.nodes.iter()
            .map(|(id, n)| (id.as_str(), sum(&["rizome/iface/v1", n.kind.as_str(), id, &n.iface])))
            .collect();
        let mut out = BTreeMap::new();
        for (id, n) in &self.nodes {
            let mut parts: Vec<String> = vec!["rizome/node/v1".into(), n.kind.as_str().into(), id.clone(), n.def.clone()];
            for u in self.uses(id) {
                let h = iface.get(u.as_str()).cloned().unwrap_or_default();
                parts.push(format!("{u}@{h}"));
            }
            let refs: Vec<&str> = parts.iter().map(|s| s.as_str()).collect();
            out.insert(id.clone(), Hashes { full: sum(&refs), iface: iface[id.as_str()].clone() });
        }
        out
    }

    /// Links the parsed source nodes to the catalog nodes, adds the declared
    /// @rizome:uses edges and reports nodes that exist on only one side.
    pub fn attach(&mut self, s: &model::Schema) -> Errors {
        let mut errs = Errors::new();
        for (id, src) in &s.nodes {
            let Some(n) = self.nodes.get_mut(id) else {
                errs.push(model::Error::new(CODE_NOT_IN_CATALOG, id, src.pos.clone(),
                    "the statement builds, but Postgres did not create this object under this name",
                    format!("check the object name in {}", src.pos)));
                continue;
            };
            n.src = Some(src.clone());
            for u in &src.uses {
                if !self.nodes.contains_key(u) {
                    errs.push(model::Error::new(CODE_UNKNOWN_USES, id, src.pos.clone(),
                        format!("@rizome:uses names {u}, which is not in the schema"),
                        format!("fix the node ID in {}; rizome show lists IDs", src.pos)));
                    continue;
                }
                self.use_(id, u);
            }
        }
        for id in self.nodes.keys() {
            if !s.nodes.contains_key(id) {
                errs.push(model::Error::new(CODE_NOT_IN_SOURCE, id, model::Pos::default(),
                    "Postgres created an object no statement declares",
                    "declare it in schema/ (for example name the constraint), then rizome check"));
            }
        }
        errs
    }

    /// A node's effective feature: its own label, else its parent table's.
    pub fn feature(&self, id: &str) -> String {
        let Some(src) = self.nodes.get(id).and_then(|n| n.src.as_ref()) else { return String::new() };
        if !src.feature.is_empty() || src.parent.is_empty() {
            return src.feature.clone();
        }
        self.nodes.get(&src.parent).and_then(|p| p.src.as_ref()).map(|p| p.feature.clone()).unwrap_or_default()
    }
}

/// A dependency cycle.
#[derive(Debug)]
pub struct CycleError {
    pub path: Vec<String>,
}

impl std::fmt::Display for CycleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "dependency cycle: {}", self.path.join(" -> "))
    }
}

impl std::error::Error for CycleError {}

/// Hashes of one node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hashes {
    pub full: String,  // migration hash: definition + interface hashes of what it uses
    pub iface: String, // interface hash
}

/// Number of hex characters kept from sha256.
pub const HASH_LEN: usize = 12;

pub fn sum(parts: &[&str]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update(format!("{}:{}\n", p.len(), p).as_bytes());
    }
    hex::encode(h.finalize())[..HASH_LEN].to_string()
}

/// Hashes a definition alone; targets record it to detect drift.
pub fn live_hash(n: &Node) -> String {
    sum(&["rizome/live/v1", n.kind.as_str(), &n.id, &n.def])
}

/// Hashes a set of node hashes (versions, targets).
pub fn snapshot(hashes: &BTreeMap<String, String>) -> String {
    let mut parts = vec!["rizome/snapshot/v1".to_string()];
    for (id, h) in hashes {
        parts.push(format!("{id}={h}"));
    }
    let refs: Vec<&str> = parts.iter().map(|s| s.as_str()).collect();
    sum(&refs)
}

// Error codes for graph problems.
pub const CODE_UNKNOWN_USES: &str = "UNKNOWN_NODE";
pub const CODE_CYCLE: &str = "DEPENDENCY_CYCLE";
pub const CODE_NOT_IN_CATALOG: &str = "NODE_NOT_BUILT";
pub const CODE_NOT_IN_SOURCE: &str = "NODE_NOT_DECLARED";

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str) -> Node {
        Node { id: id.into(), kind: Kind::Table, def: "{}".into(), iface: "{}".into(), src: None }
    }

    #[test]
    fn order_and_cycle() {
        let mut g = Graph::default();
        for id in ["a", "b", "c"] {
            g.add(node(id));
        }
        g.use_("a", "c");
        g.use_("b", "c");
        assert_eq!(g.order().unwrap(), vec!["c", "a", "b"]);
        assert_eq!(g.dependents(&["c".into()]), vec!["a", "b"]);
        g.use_("c", "a");
        assert_eq!(g.order().unwrap_err().path, vec!["a", "c", "a"]);
    }
}
