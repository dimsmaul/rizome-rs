//! Targets: the engine state recorded in each database (schema
//! rizome_migration), the advisory lock and the apply executor.

use super::{first_line, open_pool, read_catalog, read_catalog_tx, Catalog, Declared, Plan, Res, Step, DEFAULT_SCHEMA, STATE_SCHEMA};
use crate::graph;
use crate::state::{NodeState, TargetState};
use sqlx::pool::PoolConnection;
use sqlx::{Connection, PgConnection, PgPool, Postgres, Row};
use std::collections::BTreeMap;

/// Creates the engine state on a target: applied hash per node, the current
/// version, an audit log and a read-only hashes view for the data app.
fn state_ddl() -> String {
    let s = STATE_SCHEMA;
    format!("
CREATE SCHEMA IF NOT EXISTS {s};
CREATE TABLE IF NOT EXISTS {s}.node_state (
  node_id    text PRIMARY KEY,
  hash       text NOT NULL,
  live_hash  text NOT NULL,
  version    text,
  changeset  text,
  applied_at timestamptz NOT NULL DEFAULT now()
);
CREATE TABLE IF NOT EXISTS {s}.target (
  id         boolean PRIMARY KEY DEFAULT true CHECK (id),
  version    text,
  snapshot   text,
  updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE TABLE IF NOT EXISTS {s}.audit (
  id            bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  at            timestamptz NOT NULL DEFAULT now(),
  actor         text,
  command       text,
  version       text,
  from_snapshot text,
  to_snapshot   text,
  result        text,
  plan          text,
  nodes         jsonb
);
CREATE OR REPLACE VIEW {s}.hashes AS
  SELECT node_id, hash, version, applied_at FROM {s}.node_state;")
}

/// A database rizome applies to.
pub struct Target {
    pub db: PgPool,
}

/// Connects to a target database.
pub async fn open_target(url: &str) -> Res<Target> {
    let db = open_pool(url).await.map_err(|e| format!("connect to target: {e}"))?;
    Ok(Target { db })
}

impl Target {
    pub async fn close(&self) {
        self.db.close().await;
    }

    /// The recorded node state and current version (empty when rizome never applied here).
    pub async fn read(&self) -> Res<(BTreeMap<String, NodeState>, TargetState)> {
        let mut out = BTreeMap::new();
        let mut ts = TargetState::default();
        let exists: bool = sqlx::query_scalar(&format!(
            "SELECT to_regclass('{STATE_SCHEMA}.node_state') IS NOT NULL AND to_regclass('{STATE_SCHEMA}.target') IS NOT NULL"))
            .fetch_one(&self.db).await?;
        if !exists {
            return Ok((out, ts));
        }
        for r in sqlx::query(&format!("SELECT node_id, hash, live_hash, coalesce(version, ''), coalesce(changeset, ''), to_json(applied_at)#>>'{{}}' FROM {STATE_SCHEMA}.node_state"))
            .fetch_all(&self.db).await? {
            let n = NodeState { id: r.try_get(0)?, hash: r.try_get(1)?, live_hash: r.try_get(2)?, version: r.try_get(3)?, changeset: r.try_get(4)?, applied_at: r.try_get(5)? };
            out.insert(n.id.clone(), n);
        }
        if let Some(r) = sqlx::query(&format!("SELECT coalesce(version, ''), coalesce(snapshot, '') FROM {STATE_SCHEMA}.target"))
            .fetch_optional(&self.db).await? {
            ts = TargetState { version: r.try_get(0)?, snapshot: r.try_get(1)? };
        }
        Ok((out, ts))
    }

    /// Takes the target's advisory lock (one apply per database).
    pub async fn lock(&self) -> Res<Session> {
        let mut conn = self.db.acquire().await?;
        let ok: bool = sqlx::query_scalar(&format!("SELECT pg_try_advisory_lock({LOCK_KEY})")).fetch_one(&mut *conn).await?;
        if !ok {
            return Err(LOCKED.into());
        }
        Ok(Session { conn, db: self.db.clone() })
    }

    /// Runs a @rizome:requires query read-only; true if it returns a row.
    pub async fn requirement(&self, query: &str) -> Res<bool> {
        let mut conn = self.db.acquire().await?;
        let mut tx = conn.begin().await?;
        sqlx::raw_sql("SET TRANSACTION READ ONLY").execute(&mut *tx).await?;
        let row = sqlx::query(query).fetch_optional(&mut *tx).await?;
        tx.rollback().await?;
        Ok(row.is_some())
    }
}

/// Identifies rizome's advisory lock.
const LOCK_KEY: &str = "hashtext('rizome_migration')";

const LOCKED: &str = "another rizome apply holds the lock on this database";

/// Whether err is the lock error.
pub fn is_locked(err: &(dyn std::error::Error + Send + Sync)) -> bool {
    err.to_string() == LOCKED
}

/// One locked connection for an apply.
pub struct Session {
    pub conn: PoolConnection<Postgres>,
    db: PgPool,
}

/// What an apply writes into the engine state.
#[derive(Clone, Debug, Default)]
pub struct Record {
    pub hashes: BTreeMap<String, String>, // node -> migration hash, for every node now applied
    pub removed: Vec<String>,
    pub version: String,
    pub snapshot: String,
    pub changeset: BTreeMap<String, String>, // node -> changeset that produced it
    pub actor: String,
    pub command: String,
    pub from: String,
    pub plan_sql: String,
}

fn null_if(s: &str) -> Option<String> {
    if s.is_empty() { None } else { Some(s.to_string()) }
}

impl Session {
    /// Releases the lock and the connection.
    pub async fn unlock(mut self) {
        let _ = sqlx::raw_sql(&format!("SELECT pg_advisory_unlock({LOCK_KEY})")).execute(&mut *self.conn).await;
    }

    /// Runs the plan: the catalog-only step and the state record in one
    /// transaction, then each online step on its own. A failed CONCURRENTLY
    /// build leaves an INVALID index, which is dropped (AP-6).
    pub async fn execute(&mut self, p: &Plan, rec: &Record, declared: Declared<'_>) -> Res<()> {
        sqlx::raw_sql(&state_ddl()).execute(&mut *self.conn).await.map_err(|e| format!("create {STATE_SCHEMA}: {e}"))?;
        let mut online: Vec<&Step> = Vec::new();
        {
            let mut tx = self.conn.begin().await?;
            for st in &p.steps {
                if st.online {
                    online.push(st);
                    continue;
                }
                for q in &st.statements {
                    if let Err(e) = sqlx::raw_sql(q).execute(&mut *tx).await {
                        return Err(format!("{}: {e} (nothing was changed: the transaction rolled back)", first_line(q)).into());
                    }
                }
            }
            let pending: Vec<&str> = online.iter().map(|s| s.node.as_str()).collect();
            let cat = read_catalog_tx(&mut tx, declared).await?;
            write_state(&mut tx, &cat, rec, &pending).await?;
            tx.commit().await?;
        }
        for st in online {
            if let Err(e) = self.run_online(st).await {
                self.audit(rec, &format!("failed: {e}")).await;
                return Err(e);
            }
            let cat = read_catalog(&self.db, declared).await?;
            upsert(&mut self.conn, &cat, rec, &st.node).await?;
        }
        Ok(())
    }

    async fn run_online(&mut self, st: &Step) -> Res<()> {
        for q in &st.statements {
            if let Err(e) = sqlx::raw_sql(q).execute(&mut *self.conn).await {
                let name = st.node.strip_prefix("index:").unwrap_or(&st.node);
                let name = name.strip_prefix(&format!("{DEFAULT_SCHEMA}.")).unwrap_or(name).to_string();
                let invalid: Option<bool> = sqlx::query_scalar("SELECT NOT indisvalid FROM pg_index WHERE indexrelid = to_regclass($1)")
                    .bind(&name).fetch_optional(&mut *self.conn).await.ok().flatten();
                if invalid == Some(true) {
                    let _ = sqlx::raw_sql(&format!("DROP INDEX CONCURRENTLY IF EXISTS {name}")).execute(&mut *self.conn).await;
                    return Err(format!("{} failed and left an INVALID index, which was dropped: {e}", st.node).into());
                }
                return Err(format!("{}: {e}", st.node).into());
            }
        }
        Ok(())
    }

    async fn audit(&mut self, rec: &Record, result: &str) {
        let _ = sqlx::query(&format!("INSERT INTO {STATE_SCHEMA}.audit (actor, command, version, from_snapshot, to_snapshot, result, plan)
            VALUES ($1, $2, $3, $4, $5, $6, $7)"))
            .bind(&rec.actor).bind(&rec.command).bind(null_if(&rec.version)).bind(&rec.from).bind(&rec.snapshot).bind(result).bind(&rec.plan_sql)
            .execute(&mut *self.conn).await;
    }
}

async fn write_state(tx: &mut PgConnection, cat: &Catalog, rec: &Record, skip: &[&str]) -> Res<()> {
    for id in &rec.removed {
        sqlx::query(&format!("DELETE FROM {STATE_SCHEMA}.node_state WHERE node_id = $1")).bind(id).execute(&mut *tx).await?;
    }
    for id in rec.hashes.keys() {
        if skip.contains(&id.as_str()) {
            continue;
        }
        upsert(tx, cat, rec, id).await?;
    }
    sqlx::query(&format!("INSERT INTO {STATE_SCHEMA}.target (id, version, snapshot, updated_at) VALUES (true, $1, $2, now())
        ON CONFLICT (id) DO UPDATE SET version = $1, snapshot = $2, updated_at = now()"))
        .bind(null_if(&rec.version)).bind(&rec.snapshot).execute(&mut *tx).await?;
    let nodes = String::from_utf8(crate::state::go_json(&rec.hashes)?)?;
    sqlx::query(&format!("INSERT INTO {STATE_SCHEMA}.audit (actor, command, version, from_snapshot, to_snapshot, result, plan, nodes)
        VALUES ($1, $2, $3, $4, $5, 'applied', $6, $7::jsonb)"))
        .bind(&rec.actor).bind(&rec.command).bind(null_if(&rec.version)).bind(&rec.from).bind(&rec.snapshot).bind(&rec.plan_sql).bind(nodes)
        .execute(&mut *tx).await?;
    Ok(())
}

async fn upsert(q: &mut PgConnection, cat: &Catalog, rec: &Record, id: &str) -> Res<()> {
    let Some(n) = cat.graph.nodes.get(id) else {
        return Err(format!("after apply, {id} is missing from the database").into());
    };
    sqlx::query(&format!("INSERT INTO {STATE_SCHEMA}.node_state (node_id, hash, live_hash, version, changeset, applied_at)
        VALUES ($1, $2, $3, $4, $5, now())
        ON CONFLICT (node_id) DO UPDATE SET hash = $2, live_hash = $3, version = $4, changeset = $5,
          applied_at = CASE WHEN node_state.hash = $2 THEN node_state.applied_at ELSE now() END"))
        .bind(id).bind(rec.hashes.get(id).cloned().unwrap_or_default()).bind(graph::live_hash(n))
        .bind(null_if(&rec.version)).bind(rec.changeset.get(id).and_then(|c| null_if(c)))
        .execute(&mut *q).await?;
    Ok(())
}

/// Maps each column, constraint, foreign key, index and trigger to its table.
pub fn parents(cat: &Catalog) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for t in cat.tables.values() {
        for col in &t.columns {
            out.insert(col.id.clone(), t.id.clone());
        }
        for k in &t.constraints {
            out.insert(k.id.clone(), t.id.clone());
        }
    }
    for (id, ix) in &cat.indexes {
        out.insert(id.clone(), ix.table.clone());
    }
    for (id, tg) in &cat.triggers {
        out.insert(id.clone(), tg.table.clone());
    }
    out
}

/// Each node's live hash.
pub fn live_hashes(cat: &Catalog) -> BTreeMap<String, String> {
    cat.graph.nodes.iter().map(|(id, n)| (id.clone(), graph::live_hash(n))).collect()
}
