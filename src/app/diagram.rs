//! Mermaid diagrams: changeset scope, whole graph, ERD.

use crate::changeset::NodeChange;
use crate::model::Kind;
use crate::tree::{Tree, TreeNode};
use std::collections::BTreeMap;
use std::fmt::Write;

/// Mermaid node IDs must be simple; the label shows the node.
fn mid(id: &str) -> String {
    id.chars().map(|c| if ":.(), []".contains(c) { '_' } else { c }).collect()
}

fn label(id: &str) -> String {
    let (kind, mut rest) = id.split_once(':').unwrap_or((id, ""));
    if let Some(i) = rest.find('.') {
        if !rest[..i].contains('(') {
            rest = &rest[i + 1..];
        }
    }
    if kind == "column" { rest.to_string() } else { format!("{kind} {rest}") }
}

const CLASS_DEFS: &str = "  classDef new fill:#bbf7d0,stroke:#15803d
  classDef changed fill:#fde68a,stroke:#b45309
  classDef affected fill:#e0e7ff,stroke:#4338ca
  classDef removed fill:#fecaca,stroke:#b91c1c,stroke-dasharray:4 3";

/// Draws the nodes of a changeset and the edges between them (CS-3).
/// Arrows point from a node to what uses it.
pub fn diagram(base: &Tree, cur: &Tree, nodes: &[NodeChange]) -> String {
    let mut inn: BTreeMap<&str, &str> = BTreeMap::new();
    for n in nodes {
        let class = if n.base == "-" {
            "new"
        } else if n.new == "-" {
            "removed"
        } else {
            match (cur.nodes.get(&n.id), base.nodes.get(&n.id)) {
                (Some(c), Some(b)) if c.def_str() == b.def_str() => "affected",
                _ => "changed",
            }
        };
        inn.insert(&n.id, class);
    }
    let mut b = String::from("flowchart LR\n");
    for (id, class) in &inn {
        let _ = writeln!(b, "  {}[{:?}]:::{class}", mid(id), label(id));
    }
    for (id, class) in &inn {
        let t = if *class == "removed" { base } else { cur };
        for u in t.nodes.get(*id).map(|n| n.uses.as_slice()).unwrap_or_default() {
            if inn.contains_key(u.as_str()) {
                let _ = writeln!(b, "  {} --> {}", mid(u), mid(id));
            }
        }
    }
    b + CLASS_DEFS + "\n"
}

/// Draws a whole tree; nodes outside keep are drawn dashed.
pub fn graph_diagram(t: &Tree, keep: Option<&dyn Fn(&str) -> bool>) -> String {
    let mut b = String::from("flowchart LR\n");
    let mut features = std::collections::BTreeSet::new();
    for id in &t.order {
        let n = &t.nodes[id];
        let mut class = if n.feature.is_empty() { "shared".to_string() } else { format!("f_{}", mid(&n.feature)) };
        if keep.is_some_and(|k| !k(id)) {
            class = "out".into();
        } else if !n.feature.is_empty() {
            features.insert(n.feature.clone());
        }
        let _ = writeln!(b, "  {}[{:?}]:::{class}", mid(id), label(id));
    }
    for id in &t.order {
        for u in &t.nodes[id].uses {
            let arrow = if keep.is_some_and(|k| !k(id) || !k(u)) { "-.->" } else { "-->" };
            let _ = writeln!(b, "  {} {arrow} {}", mid(u), mid(id));
        }
    }
    const PALETTE: [&str; 8] = ["#e5e7eb,stroke:#374151", "#bfdbfe,stroke:#1d4ed8", "#fde68a,stroke:#b45309", "#bbf7d0,stroke:#15803d",
        "#fbcfe8,stroke:#be185d", "#ddd6fe,stroke:#6d28d9", "#fed7aa,stroke:#c2410c", "#a5f3fc,stroke:#0e7490"];
    for (i, f) in features.iter().enumerate() {
        let _ = writeln!(b, "  classDef f_{} fill:{}", mid(f), PALETTE[i % PALETTE.len()]);
    }
    b += "  classDef shared fill:#ffffff,stroke:#374151\n";
    b += "  classDef out fill:#ffffff,stroke:#9ca3af,stroke-dasharray:4 3,color:#9ca3af\n";
    b
}

fn erd_type(t: &str) -> &str {
    match t {
        "timestamp with time zone" => "timestamptz",
        "timestamp without time zone" => "timestamp",
        "character varying" => "varchar",
        "double precision" => "float8",
        "time with time zone" => "timetz",
        "time without time zone" => "time",
        _ => t,
    }
}

fn def_map(n: &TreeNode) -> serde_json::Map<String, serde_json::Value> {
    serde_json::from_str(n.def_str()).unwrap_or_default()
}

fn after_last_dot(id: &str) -> &str {
    &id[id.rfind('.').map_or(0, |i| i + 1)..]
}

/// Draws tables, columns (in file order) and foreign keys.
pub fn erd(t: &Tree) -> String {
    let mut b = String::from("erDiagram\n");
    let mut tables: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut order = Vec::new();
    for id in &t.order {
        let n = &t.nodes[id];
        match n.kind {
            Kind::Table => order.push(id.as_str()),
            Kind::Column => tables.entry(n.parent.as_str()).or_default().push(id),
            _ => {}
        }
    }
    for cols in tables.values_mut() {
        cols.sort_by_key(|c| t.nodes[*c].pos.line); // stable
    }
    let upper = |id: &str| mid(id.strip_prefix("table:public.").unwrap_or(id)).to_uppercase();
    for tid in &order {
        let _ = writeln!(b, "  {} {{", upper(tid));
        for cid in tables.get(tid).map(|v| v.as_slice()).unwrap_or_default() {
            let def = def_map(&t.nodes[*cid]);
            let mut typ = match def.get("type") {
                Some(serde_json::Value::String(s)) => s.clone(),
                Some(v) => v.to_string(),
                None => "<nil>".into(),
            };
            if let Some(i) = typ.find('(').filter(|&i| i > 0) {
                typ.truncate(i);
            }
            let typ = erd_type(&typ).replace(' ', "_");
            let mut key = String::new();
            if def.get("constraints").is_some_and(|c| c.to_string().contains("PRIMARY KEY")) {
                key = " PK".into();
            }
            if t.used_by(cid).iter().any(|u| u.starts_with("fk:") && t.nodes[u].parent == *tid) {
                key += " FK";
            }
            let _ = writeln!(b, "    {typ} {}{key}", after_last_dot(cid));
        }
        b += "  }\n";
    }
    for id in &t.order {
        let n = &t.nodes[id];
        if n.kind != Kind::FK {
            continue;
        }
        if let Some(un) = n.uses.iter().filter_map(|u| t.nodes.get(u)).find(|un| un.kind == Kind::Column && un.parent != n.parent) {
            let _ = writeln!(b, "  {} ||--o{{ {} : {:?}", upper(&un.parent), upper(&n.parent), after_last_dot(id));
        }
    }
    b
}
