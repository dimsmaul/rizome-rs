//! Prune (port of adapters/postgres/prune.go).

use super::{qname, quote_ident, read_catalog, Declared, Res};
use sqlx::PgPool;
use std::collections::BTreeSet;

/// Drops every node keep rejects, dependents first, leaving the subset a
/// profile selects. Folded constraints go with their column.
pub async fn prune(db: &PgPool, declared: Declared<'_>, keep: &dyn Fn(&str) -> bool) -> Res<()> {
    let cat = read_catalog(db, declared).await?;
    let order = cat.graph.order()?;
    let mut dropped = BTreeSet::new();
    for id in order.iter().rev() {
        if keep(id) {
            continue;
        }
        let mut stmt = cat.drop_sql(id);
        if !stmt.is_empty() {
            // a dependent
        } else if let Some(e) = cat.extensions.get(id) {
            stmt = format!("DROP EXTENSION {}", quote_ident(&e.name));
        } else if let Some(t) = cat.tables.get(id) {
            stmt = format!("DROP TABLE {}", qname(&t.schema, &t.name));
        } else {
            let Some((t, sub)) = cat.parent_of(id) else { continue };
            if dropped.contains(&t.id) || !keep(&t.id) {
                continue; // the table goes, and its parts with it
            }
            let what = if id.starts_with("column:") { "COLUMN" } else { "CONSTRAINT" };
            stmt = format!("ALTER TABLE {} DROP {what} {}", qname(&t.schema, &t.name), quote_ident(&sub));
        }
        sqlx::raw_sql(&stmt).execute(db).await.map_err(|e| format!("prune {id}: {e}"))?;
        dropped.insert(id.clone());
    }
    Ok(())
}
