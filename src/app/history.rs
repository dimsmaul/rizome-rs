//! rizome show, log and blame.

use super::*;
use crate::changeset::Entry;
use crate::model::{is_empty, is_false, nil_vec, Kind, Pos, Requirement};

/// The code for an ID that matches nothing.
pub const UNKNOWN_NODE: &str = "UNKNOWN_NODE";

/// rizome show <node>.
#[derive(Clone, Debug, Serialize)]
pub struct NodeCard {
    #[serde(rename = "node")]
    pub id: String,
    pub kind: Kind,
    pub pos: Pos,
    #[serde(skip_serializing_if = "is_empty")]
    pub feature: String,
    #[serde(rename = "own_feature", skip_serializing_if = "is_empty")]
    pub own: String,
    pub hash: String,
    #[serde(rename = "interface_hash")]
    pub iface: String,
    #[serde(serialize_with = "nil_vec")]
    pub uses: Vec<String>,
    #[serde(serialize_with = "nil_vec")]
    pub used_by: Vec<String>,
    #[serde(rename = "declared_uses", skip_serializing_if = "Vec::is_empty")]
    pub declared: Vec<String>,
    #[serde(skip_serializing_if = "is_false")]
    pub online: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<Requirement>,
    pub sql: String,
    #[serde(serialize_with = "nil_vec")]
    pub history: Vec<Entry>,
    #[serde(rename = "current_changeset")]
    pub current: String, // changeset that produced the current hash, or "uncommitted"
}

fn resolve_node(l: &Loaded, id: &str) -> Result<String, Errors> {
    if l.tree.nodes.contains_key(id) {
        return Ok(id.to_string());
    }
    // Short forms: "account.email" or "public.account.email".
    let hits: Vec<&String> = l.tree.nodes.keys().filter(|full| {
        let rest = &full[full.find(':').map_or(0, |i| i + 1)..];
        rest == id || rest.strip_prefix("public.").unwrap_or(rest) == id
    }).collect();
    if hits.len() == 1 {
        return Ok(hits[0].clone());
    }
    Err(fail(UNKNOWN_NODE, format!("no single node matches {id}"),
        "use a full ID like column:public.account.email (rizome render --format sql lists them)"))
}

fn current(all: &[Changeset], id: &str, hash: &str) -> String {
    changeset::producer(all, id, hash).map(|c| c.slug.clone()).unwrap_or_else(|| "uncommitted".into())
}

/// rizome log <node>.
#[derive(Clone, Debug, Serialize)]
pub struct LogResult {
    pub node: String,
    pub hash: String,
    #[serde(serialize_with = "nil_vec")]
    pub history: Vec<Entry>,
    #[serde(rename = "current_changeset")]
    pub current: String,
}

/// One node of a table and who produced it.
#[derive(Clone, Debug, Serialize)]
pub struct BlameRow {
    pub node: String,
    pub hash: String,
    pub changeset: String,
    #[serde(skip_serializing_if = "is_empty")]
    pub feature: String,
}

impl Project {
    /// Builds a node card.
    pub async fn show(&self, id: &str) -> Result<NodeCard, Errors> {
        let l = self.load(self.working_tree()).await?;
        let id = resolve_node(&l, id)?;
        let n = &l.tree.nodes[&id];
        let sql = l.schema.nodes.get(&id).and_then(|s| l.schema.statements.get(s.stmt)).map(|s| s.sql.clone()).unwrap_or_default();
        Ok(NodeCard {
            kind: n.kind, pos: n.pos.clone(), feature: n.feature.clone(), own: n.own.clone(), hash: n.hash.clone(),
            iface: n.iface.clone(), uses: n.uses.clone(), used_by: l.tree.used_by(&id), declared: n.declared.clone(),
            online: n.online, requires: n.requires.clone(), sql, history: changeset::history(&l.changesets, &id),
            current: current(&l.changesets, &id, &n.hash), id,
        })
    }

    /// Lists a node's history from changesets (CS-7).
    pub async fn log(&self, id: &str) -> Result<LogResult, Errors> {
        let l = self.load(self.working_tree()).await?;
        match resolve_node(&l, id) {
            Ok(full) => {
                let h = l.tree.nodes[&full].hash.clone();
                Ok(LogResult { history: changeset::history(&l.changesets, &full), current: current(&l.changesets, &full, &h), node: full, hash: h })
            }
            Err(errs) => {
                // A removed node still has history.
                let history = changeset::history(&l.changesets, id);
                if history.is_empty() {
                    return Err(errs);
                }
                Ok(LogResult { node: id.into(), hash: "-".into(), history, current: "removed".into() })
            }
        }
    }

    /// Lists a table and its parts with the changeset and feature of each.
    pub async fn blame(&self, table: &str) -> Result<Vec<BlameRow>, Errors> {
        let l = self.load(self.working_tree()).await?;
        let table = if table.starts_with("table:") {
            table.to_string()
        } else if table.contains('.') {
            format!("table:{table}")
        } else {
            format!("table:public.{table}")
        };
        let Some(tn) = l.tree.nodes.get(&table) else {
            return Err(fail(UNKNOWN_NODE, format!("no table {table}"), "use rizome blame <table>, e.g. rizome blame account"));
        };
        let row = |id: &str, n: &crate::tree::TreeNode| BlameRow {
            node: id.into(), hash: n.hash.clone(), changeset: current(&l.changesets, id, &n.hash), feature: n.feature.clone(),
        };
        let mut out = vec![row(&table, tn)];
        for id in &l.tree.order {
            let n = &l.tree.nodes[id];
            if n.parent == table {
                out.push(row(id, n));
            }
        }
        Ok(out)
    }
}
