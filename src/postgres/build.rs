//! Build: run state files on an empty database.

use crate::model::{Error, Errors, Kind, Schema, Statement};
use sqlx::PgPool;
use std::collections::BTreeSet;

fn kind_order(k: Kind) -> i32 {
    match k {
        Kind::Schema => -1,
        Kind::Extension => 0,
        Kind::Function => 1,
        Kind::Table => 2,
        Kind::View => 3,
        Kind::Index => 4,
        Kind::Trigger => 5,
        _ => 0,
    }
}

// Error codes of the Postgres adapter.
pub const CODE_SCRATCH: &str = "SCRATCH_UNAVAILABLE";
pub const CODE_BUILD_FAILED: &str = "BUILD_FAILED";
pub const CODE_MISSING_DEPENDENCY: &str = "DEPENDENT_BLOCKS";

/// Runs every statement of s on an empty database. State files carry no
/// order, so statements are tried in kind order and failed ones retried
/// until a round makes no progress.
pub async fn build(db: &PgPool, s: &Schema) -> Errors {
    let mut conn = match db.acquire().await {
        Ok(c) => c,
        Err(e) => return vec![Error { code: CODE_SCRATCH.into(), msg: e.to_string(), fix: "check that the scratch database is running".into(), ..Default::default() }],
    };
    if let Err(e) = sqlx::raw_sql("SET check_function_bodies = off").execute(&mut *conn).await {
        return vec![Error::msg(CODE_SCRATCH, e.to_string())];
    }
    let mut pending: Vec<&Statement> = s.statements.iter().collect();
    pending.sort_by_key(|st| kind_order(st.nodes[0].kind)); // stable
    let mut failures: Vec<Option<sqlx::Error>> = (0..s.statements.len()).map(|_| None).collect();
    let index = |st: &Statement| s.statements.iter().position(|x| std::ptr::eq(x, st)).unwrap();
    while !pending.is_empty() {
        let mut next = Vec::new();
        for st in &pending {
            match sqlx::raw_sql(&st.sql).execute(&mut *conn).await {
                Err(e) => {
                    failures[index(st)] = Some(e);
                    next.push(*st);
                }
                Ok(_) => failures[index(st)] = None,
            }
        }
        if next.len() == pending.len() {
            break;
        }
        pending = next;
    }
    let mut errs: Errors = pending.iter().map(|st| statement_error(st, failures[index(st)].as_ref().unwrap())).collect();
    if !errs.is_empty() || s.grants.is_empty() {
        return errs;
    }
    // Privileges last: every object exists now. Grantees are created on the
    // scratch server (roles are cluster-wide); never on a target.
    let roles: BTreeSet<&String> = s.grants.iter().flat_map(|g| g.grant.as_ref().unwrap().roles.iter()).collect();
    for r in roles {
        let q = format!("DO $r$ BEGIN CREATE ROLE {} NOLOGIN; EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL; END $r$", quote_ident(r));
        if let Err(e) = sqlx::raw_sql(&q).execute(&mut *conn).await {
            return vec![Error::msg(CODE_SCRATCH, format!("create role {r} on scratch: {e}"))];
        }
    }
    for g in &s.grants {
        if let Err(e) = sqlx::raw_sql(&g.sql).execute(&mut *conn).await {
            let mut e = statement_error(g, &e);
            e.node = g.grant.as_ref().unwrap().targets[0].clone();
            errs.push(e);
        }
    }
    errs
}

/// The Postgres error code and message of a database error, if it is one.
pub fn pg_error(err: &sqlx::Error) -> Option<(String, String)> {
    match err {
        sqlx::Error::Database(d) => Some((d.code().map(|c| c.into_owned()).unwrap_or_default(), d.message().to_string())),
        _ => None,
    }
}

pub fn statement_error(st: &Statement, err: &sqlx::Error) -> Error {
    let node = st.nodes.first().map(|n| n.id.clone()).unwrap_or_default();
    let mut e = Error::new(CODE_BUILD_FAILED, &node, st.pos.clone(), err.to_string(),
        format!("fix {} so Postgres accepts it, then rizome check", st.pos));
    if let Some((code, msg)) = pg_error(err) {
        e.msg = msg.clone();
        if ["42P01", "42703", "42883", "42704", "3F000"].contains(&code.as_str()) {
            e.code = CODE_MISSING_DEPENDENCY.into();
            e.msg = format!("uses something that is not in the schema: {msg}");
            e.fix = format!("update {} (or restore what it uses), then rizome check", st.pos);
        }
    }
    e
}

/// Quotes an identifier when Postgres would need it.
pub fn quote_ident(s: &str) -> String {
    let mut plain = !s.is_empty();
    for (i, r) in s.chars().enumerate() {
        if r != '_' && !r.is_ascii_lowercase() && (i == 0 || !r.is_ascii_digit()) {
            plain = false;
            break;
        }
    }
    if plain && !RESERVED.contains(&s) {
        return s.to_string();
    }
    format!("\"{}\"", s.replace('"', "\"\""))
}

/// The reserved keywords most likely to show up as names.
const RESERVED: &[&str] = &[
    "all", "and", "any", "array", "as", "asc", "case", "check", "column", "constraint", "create", "default", "desc",
    "distinct", "do", "else", "end", "for", "foreign", "from", "grant", "group", "having", "in", "into", "limit", "not",
    "null", "offset", "on", "or", "order", "primary", "references", "select", "table", "then", "to", "union", "unique",
    "user", "using", "when", "where", "with",
];
