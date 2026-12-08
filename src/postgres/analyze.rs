//! Analyze: build a schema on a scratch database, read it back, add PL/pgSQL
//! and declared edges, and compute hashes. Also the plpgsql_check helpers.

use super::{build, read_catalog, Catalog, Function, ObjKey, Res, TempDB, CODE_SCRATCH, TOOLS_SCHEMA};
use crate::graph::{self, Graph, Hashes};
use crate::model::{Error, Errors, Schema};
use regex::Regex;
use sqlx::{PgPool, Row};
use std::collections::BTreeMap;
use std::sync::LazyLock;

/// A schema built on a scratch database and read back.
pub struct Analysis {
    pub catalog: Catalog,
    pub hashes: BTreeMap<String, Hashes>,
    pub order: Vec<String>,
    pub warnings: Errors,
    pub verified: bool, // plpgsql_check was available
}

// Warning codes.
pub const CODE_EXECUTE_WITHOUT_USES: &str = "EXECUTE_WITHOUT_USES";
pub const CODE_USES_INCOMPLETE: &str = "USES_INCOMPLETE";
pub const CODE_UNVERIFIED: &str = "PLPGSQL_UNVERIFIED";

static EXECUTE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bEXECUTE\b(\s+(FUNCTION|PROCEDURE)\b)?").unwrap());

/// Builds s on db (an empty scratch database), reads the catalog, adds
/// PL/pgSQL and declared edges and computes hashes.
pub async fn analyze(db: &TempDB, s: &Schema) -> Result<Analysis, Errors> {
    let errs = build(&db.db, s).await;
    if !errs.is_empty() {
        return Err(errs);
    }
    let declared = |id: &str| s.nodes.contains_key(id);
    let scratch = |e: Box<dyn std::error::Error + Send + Sync>| vec![Error::msg(CODE_SCRATCH, e.to_string())];
    let mut cat = read_catalog(&db.db, Some(&declared)).await.map_err(scratch)?;
    let mut verified = false;
    let mut detected = BTreeMap::new();
    if ensure_plpgsql_check(&db.db).await {
        verified = true;
        detected = cat.add_plpgsql_edges(&db.db).await.map_err(scratch)?;
    }
    let errs = cat.graph.attach(s);
    if !errs.is_empty() {
        return Err(errs);
    }
    let order = cat.graph.order().map_err(|e| vec![Error {
        code: graph::CODE_CYCLE.into(), msg: e.to_string(), fix: "break the cycle; one of these nodes must not use the next".into(), ..Default::default()
    }])?;
    let hashes = cat.graph.compute();
    let mut warnings = Errors::new();
    for (id, f) in &cat.functions {
        let Some(src) = s.nodes.get(id) else { continue };
        if f.lang == "sql" {
            continue;
        }
        if !verified && f.lang == "plpgsql" {
            warnings.push(Error::new(CODE_UNVERIFIED, id, src.pos.clone(),
                "plpgsql_check is not installed on the scratch server; edges and errors inside this function are unknown",
                "use the rizome scratch image"));
        }
        let has_execute = EXECUTE_RE.captures_iter(&f.body).any(|m| m.get(2).is_none());
        if (has_execute || f.lang != "plpgsql") && src.uses.is_empty() {
            warnings.push(Error::new(CODE_EXECUTE_WITHOUT_USES, id, src.pos.clone(),
                "the body runs dynamic SQL (or a language rizome cannot read) and declares no edges",
                format!("add -- @rizome:uses <node>, ... above {}", src.pos)));
        }
        if !src.uses.is_empty() {
            for d in detected.get(id).map(|v: &Vec<String>| v.as_slice()).unwrap_or(&[]) {
                if !covers(&cat.graph, &src.uses, d) {
                    warnings.push(Error::new(CODE_USES_INCOMPLETE, id, src.pos.clone(),
                        format!("plpgsql_check sees {d} but @rizome:uses does not list it"),
                        format!("add {d} to @rizome:uses in {}", src.pos)));
                }
            }
        }
    }
    Ok(Analysis { catalog: cat, hashes, order, warnings, verified })
}

/// Whether a declared uses list names d or one of its columns.
fn covers(g: &Graph, uses: &[String], d: &str) -> bool {
    uses.iter().any(|u| u == d || g.nodes.get(u).and_then(|n| n.src.as_ref()).is_some_and(|s| s.parent == d))
}

/// Installs plpgsql_check into the rizome_tools schema of a scratch database.
/// False when the server does not have it.
pub async fn ensure_plpgsql_check(db: &PgPool) -> bool {
    sqlx::raw_sql(&format!("CREATE SCHEMA IF NOT EXISTS {TOOLS_SCHEMA}; CREATE EXTENSION IF NOT EXISTS plpgsql_check SCHEMA {TOOLS_SCHEMA}"))
        .execute(db).await.is_ok()
}

/// One plpgsql_check finding.
/// JSON keys are Go's field names (the Go struct has no json tags).
#[derive(Clone, Debug, serde::Serialize)]
pub struct FunctionIssue {
    #[serde(rename = "Node")]
    pub node: String,
    #[serde(rename = "Level")]
    pub level: String,
    #[serde(rename = "Message")]
    pub message: String,
    #[serde(rename = "SQLState")]
    pub sqlstate: String,
    #[serde(rename = "Line")]
    pub line: i32,
}

impl Catalog {
    /// A table that fires f, needed to analyse trigger functions.
    fn trigger_table(&self, f: &Function) -> i64 {
        self.triggers.values().find(|tg| self.graph.uses(&tg.id).contains(&f.id)).map(|tg| tg.table_oid).unwrap_or(0)
    }

    /// Adds the table- and function-level edges plpgsql_check sees in
    /// PL/pgSQL bodies (FN-2). Needs ensure_plpgsql_check first.
    pub async fn add_plpgsql_edges(&mut self, db: &PgPool) -> Res<BTreeMap<String, Vec<String>>> {
        let mut detected: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let ids: Vec<String> = self.functions.keys().cloned().collect();
        for id in ids {
            let f = self.functions[&id].clone();
            if f.lang != "plpgsql" {
                continue;
            }
            let rel = self.trigger_table(&f);
            if f.result == "trigger" && rel == 0 {
                continue; // a trigger function no trigger uses cannot be analysed
            }
            let rows = sqlx::query(&format!("SELECT type, oid::bigint FROM {TOOLS_SCHEMA}.plpgsql_show_dependency_tb($1::oid::regprocedure, $2::oid::regclass)"))
                .bind(f.oid).bind(rel).fetch_all(db).await.map_err(|e| format!("plpgsql_check {}: {e}", f.id))?;
            for r in rows {
                let (typ, oid): (String, i64) = (r.try_get(0)?, r.try_get(1)?);
                let class = match typ.as_str() {
                    "RELATION" => "pg_class",
                    "FUNCTION" => "pg_proc",
                    _ => continue,
                };
                let to = self.oids.get(&ObjKey { class: class.into(), oid, sub: 0 }).cloned().unwrap_or_default();
                if !to.is_empty() && to != f.id {
                    self.graph.use_(&f.id, &to);
                    detected.entry(f.id.clone()).or_default().push(to);
                }
            }
        }
        Ok(detected)
    }

    /// Runs plpgsql_check on every PL/pgSQL function (FN-4).
    pub async fn check_functions(&self, db: &PgPool) -> Res<Vec<FunctionIssue>> {
        let mut out = Vec::new();
        for f in self.functions.values() {
            if f.lang != "plpgsql" {
                continue;
            }
            let rel = self.trigger_table(f);
            if f.result == "trigger" && rel == 0 {
                continue;
            }
            let rows = sqlx::query(&format!("SELECT coalesce(level, ''), coalesce(message, ''), coalesce(sqlstate, ''), coalesce(lineno, 0)::int
                FROM {TOOLS_SCHEMA}.plpgsql_check_function_tb($1::oid::regprocedure, $2::oid::regclass)"))
                .bind(f.oid).bind(rel).fetch_all(db).await.map_err(|e| format!("plpgsql_check {}: {e}", f.id))?;
            for r in rows {
                out.push(FunctionIssue { node: f.id.clone(), level: r.try_get(0)?, message: r.try_get(1)?, sqlstate: r.try_get(2)?, line: r.try_get(3)? });
            }
        }
        Ok(out)
    }
}
