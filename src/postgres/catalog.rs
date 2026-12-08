//! Catalog reader: what Rizome reads from one database. Definitions come from
//! Postgres's own pg_get_* functions on both sides, which is what makes
//! source files and live catalogs hash the same (GR-5).

use super::{Res, STATE_SCHEMA, TOOLS_SCHEMA};
use crate::gojson::J;
use crate::graph::{self, Graph};
use crate::model::{self, Kind};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Row};
use std::collections::{BTreeMap, HashMap};

#[derive(Clone, Debug, Default)]
pub struct Catalog {
    pub graph: Graph,
    pub tables: BTreeMap<String, Table>,
    pub indexes: BTreeMap<String, Index>,
    pub views: BTreeMap<String, View>,
    pub functions: BTreeMap<String, Function>,
    pub triggers: BTreeMap<String, Trigger>,
    pub extensions: BTreeMap<String, Extension>,
    pub schemas: BTreeMap<String, Schema>,
    pub major: i32,
    pub(crate) oids: HashMap<ObjKey, String>, // catalog object -> node ID
}

/// A table with its column and constraint nodes.
#[derive(Clone, Debug, Default)]
pub struct Table {
    pub id: String,
    pub schema: String,
    pub name: String,
    pub options: String,
    pub columns: Vec<Column>,
    pub constraints: Vec<Constraint>, // table-level constraint and fk nodes
}

/// A column node; inline holds the constraints folded into it.
#[derive(Clone, Debug, Default)]
pub struct Column {
    pub id: String,
    pub table: String,
    pub name: String,
    pub typ: String,
    pub collation: String,
    pub default: String,
    pub identity: String,
    pub generated: String,
    pub not_null: bool,
    pub inline: Vec<Constraint>,
    pub(crate) num: i32,
    pub(crate) seq: String,      // sequence the column owns and takes its default from (serial)
    pub(crate) seq_plain: bool,  // that sequence has serial's default settings
}

/// A constraint (own node, or folded into a column).
#[derive(Clone, Debug, Default)]
pub struct Constraint {
    pub id: String,
    pub table: String,
    pub name: String,
    pub typ: String, // p u c x f
    pub def: String, // pg_get_constraintdef
    pub(crate) cols: i32,
    pub(crate) col1: i32,
}

impl Constraint {
    pub fn kind(&self) -> Kind {
        if self.typ == "f" { Kind::FK } else { Kind::Constraint }
    }
}

/// A standalone index node (not backing a constraint).
#[derive(Clone, Debug, Default)]
pub struct Index {
    pub id: String,
    pub table: String,
    pub def: String,
    pub valid: bool,
}

#[derive(Clone, Debug, Default)]
pub struct View {
    pub id: String,
    pub schema: String,
    pub name: String,
    pub query: String,
    pub options: String,
    pub columns: Option<Vec<[String; 2]>>,
}

#[derive(Clone, Debug, Default)]
pub struct Function {
    pub id: String,
    pub def: String,
    pub result: String,
    pub acl: String,
    pub lang: String,
    pub body: String,
    pub(crate) oid: i64,
}

#[derive(Clone, Debug, Default)]
pub struct Trigger {
    pub id: String,
    pub table: String,
    pub def: String,
    pub enabled: String,
    pub(crate) table_oid: i64,
}

/// A (non-public) schema node.
#[derive(Clone, Debug, Default)]
pub struct Schema {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Default)]
pub struct Extension {
    pub id: String,
    pub schema: String,
    pub name: String,
    pub version: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ObjKey {
    pub class: String,
    pub oid: i64,
    pub sub: i32,
}

fn key(class: &str, oid: i64, sub: i32) -> ObjKey {
    ObjKey { class: class.to_string(), oid, sub }
}

fn user_schemas() -> String {
    format!("n.nspname NOT IN ('pg_catalog','information_schema','pg_toast','{STATE_SCHEMA}','{TOOLS_SCHEMA}')
  AND n.nspname NOT LIKE 'pg_temp_%' AND n.nspname NOT LIKE 'pg_toast_temp_%'")
}

fn not_ext_member(class: &str, oid: &str) -> String {
    format!("NOT EXISTS (SELECT 1 FROM pg_depend x WHERE x.classid = '{class}'::regclass AND x.objid = {oid} AND x.deptype = 'e')")
}

/// Tells read_catalog which constraints are their own nodes. None means "no
/// source": fold single-column constraints with Postgres's default name.
pub type Declared<'a> = Option<&'a dyn Fn(&str) -> bool>;

/// Reads every user object from db.
pub async fn read_catalog(db: &PgPool, declared: Declared<'_>) -> Res<Catalog> {
    let mut conn = db.acquire().await?;
    // Unqualified names in pg_get_* output depend on search_path; pin it.
    sqlx::raw_sql("SET search_path = public").execute(&mut *conn).await?;
    read(&mut conn, declared).await
}

/// Reads the catalog inside a transaction (sees its changes).
pub async fn read_catalog_tx(tx: &mut PgConnection, declared: Declared<'_>) -> Res<Catalog> {
    sqlx::raw_sql("SET LOCAL search_path = public").execute(&mut *tx).await?;
    read(tx, declared).await
}

async fn rows(conn: &mut PgConnection, q: &str) -> Res<Vec<PgRow>> {
    sqlx::query(q).fetch_all(&mut *conn).await.map_err(|e| format!("read catalog: {e}").into())
}

async fn read(conn: &mut PgConnection, declared: Declared<'_>) -> Res<Catalog> {
    let us = user_schemas();
    let mut c = Catalog::default();
    let v: i32 = sqlx::query_scalar("SELECT current_setting('server_version_num')::int").fetch_one(&mut *conn).await?;
    c.major = v / 10000;

    // Schemas (public always exists and is not a node).
    for r in rows(conn, &format!("SELECT n.oid::bigint, n.nspname FROM pg_namespace n
        WHERE n.nspname <> 'public' AND {us} AND {} ORDER BY 2", not_ext_member("pg_namespace", "n.oid"))).await? {
        let (oid, name): (i64, String) = (r.try_get(0)?, r.try_get(1)?);
        let id = model::id(Kind::Schema, &name, &name, "");
        c.oids.insert(key("pg_namespace", oid, 0), id.clone());
        c.schemas.insert(id.clone(), Schema { id, name });
    }

    // Extensions.
    for r in rows(conn, "SELECT e.oid::bigint, n.nspname, e.extname, e.extversion FROM pg_extension e
        JOIN pg_namespace n ON n.oid = e.extnamespace
        WHERE e.extname NOT IN ('plpgsql', 'plpgsql_check') ORDER BY 3").await? {
        let oid: i64 = r.try_get(0)?;
        let e = Extension { id: String::new(), schema: r.try_get(1)?, name: r.try_get(2)?, version: r.try_get(3)? };
        let id = model::id(Kind::Extension, &e.schema, &e.name, "");
        c.oids.insert(key("pg_extension", oid, 0), id.clone());
        c.extensions.insert(id.clone(), Extension { id, ..e });
    }

    // Tables and views.
    let mut rel_oid: HashMap<i64, String> = HashMap::new();
    for r in rows(conn, &format!("SELECT c.oid::bigint, c.relkind::text, n.nspname, c.relname, coalesce(array_to_string(c.reloptions, ','), '')
        FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE c.relkind IN ('r', 'v') AND NOT c.relispartition AND {us} AND {}
        ORDER BY 3, 4", not_ext_member("pg_class", "c.oid"))).await? {
        let (oid, kind, schema, name, opts): (i64, String, String, String, String) =
            (r.try_get(0)?, r.try_get(1)?, r.try_get(2)?, r.try_get(3)?, r.try_get(4)?);
        if kind == "r" {
            let id = model::id(Kind::Table, &schema, &name, "");
            c.tables.insert(id.clone(), Table { id: id.clone(), schema, name, options: opts, ..Default::default() });
            rel_oid.insert(oid, id);
        } else {
            let id = model::id(Kind::View, &schema, &name, "");
            c.views.insert(id.clone(), View { id: id.clone(), schema, name, options: opts, ..Default::default() });
            rel_oid.insert(oid, id);
        }
        c.oids.insert(key("pg_class", oid, 0), rel_oid[&oid].clone());
    }

    // Columns (of tables and views).
    let mut col_by_num: HashMap<i64, HashMap<i32, (String, usize)>> = HashMap::new(); // rel -> num -> (table id, index)
    for r in rows(conn, &format!("SELECT a.attrelid::bigint, a.attnum::int, a.attname::text, format_type(a.atttypid, a.atttypmod), a.attnotnull,
        coalesce(pg_get_expr(d.adbin, d.adrelid), ''), a.attidentity::text, a.attgenerated::text,
        CASE WHEN a.attcollation <> t.typcollation THEN coalesce(co.collname::text, '') ELSE '' END,
        coalesce(sq.relname::text, ''), coalesce(sq.plain, true)
        FROM pg_attribute a
        JOIN pg_class c ON c.oid = a.attrelid JOIN pg_namespace n ON n.oid = c.relnamespace
        JOIN pg_type t ON t.oid = a.atttypid
        LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
        LEFT JOIN pg_collation co ON co.oid = a.attcollation
        LEFT JOIN LATERAL (SELECT s.relname, (q.seqstart = 1 AND q.seqincrement = 1 AND q.seqmin = 1 AND q.seqcache = 1
                AND NOT q.seqcycle AND q.seqmax = CASE t.typname WHEN 'int2' THEN 32767 WHEN 'int4' THEN 2147483647 ELSE 9223372036854775807 END) AS plain
            FROM pg_depend dp JOIN pg_class s ON s.oid = dp.objid AND s.relkind = 'S' JOIN pg_sequence q ON q.seqrelid = s.oid
            WHERE dp.classid = 'pg_class'::regclass AND dp.refclassid = 'pg_class'::regclass AND dp.refobjid = a.attrelid
            AND dp.refobjsubid = a.attnum AND dp.deptype = 'a'
            AND pg_get_expr(d.adbin, d.adrelid) = 'nextval(' || quote_literal(s.oid::regclass::text) || '::regclass)') sq ON true
        WHERE c.relkind IN ('r', 'v') AND a.attnum > 0 AND NOT a.attisdropped AND {us}
        ORDER BY 1, 2")).await? {
        let rel: i64 = r.try_get(0)?;
        let mut col = Column {
            num: r.try_get(1)?, name: r.try_get(2)?, typ: r.try_get(3)?, not_null: r.try_get(4)?, default: r.try_get(5)?,
            identity: r.try_get(6)?, generated: r.try_get(7)?, collation: r.try_get(8)?, seq: r.try_get(9)?, seq_plain: r.try_get(10)?,
            ..Default::default()
        };
        let Some(owner) = rel_oid.get(&rel) else { continue };
        if let Some(t) = c.tables.get_mut(owner) {
            col.table = t.id.clone();
            col.id = model::id(Kind::Column, &t.schema, &t.name, &col.name);
            c.oids.insert(key("pg_class", rel, col.num), col.id.clone());
            col_by_num.entry(rel).or_default().insert(col.num, (t.id.clone(), t.columns.len()));
            t.columns.push(col);
        } else if let Some(vw) = c.views.get_mut(owner) {
            vw.columns.get_or_insert_with(Vec::new).push([col.name, col.typ]);
        }
    }

    // Constraints. NOT NULL constraints (PG18 'n') are read from attnotnull.
    for r in rows(conn, &format!("SELECT co.oid::bigint, co.conrelid::bigint, co.conname::text, co.contype::text, pg_get_constraintdef(co.oid, true),
        coalesce(array_length(co.conkey, 1), 0)::int, coalesce(co.conkey[1], 0)::int, co.conindid::bigint
        FROM pg_constraint co JOIN pg_class c ON c.oid = co.conrelid JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE co.contype IN ('p', 'u', 'c', 'x', 'f') AND c.relkind = 'r' AND {us}
        ORDER BY 2, 3")).await? {
        let (oid, rel, idx): (i64, i64, i64) = (r.try_get(0)?, r.try_get(1)?, r.try_get(7)?);
        let mut k = Constraint { name: r.try_get(2)?, typ: r.try_get(3)?, def: r.try_get(4)?, cols: r.try_get(5)?, col1: r.try_get(6)?, ..Default::default() };
        let Some(tid) = rel_oid.get(&rel).filter(|id| c.tables.contains_key(*id)).cloned() else { continue };
        let t = c.tables.get_mut(&tid).unwrap();
        k.table = t.id.clone();
        k.id = model::id(k.kind(), &t.schema, &t.name, &k.name);
        let mut node = k.id.clone();
        let col = col_by_num.get(&rel).and_then(|m| m.get(&k.col1)).map(|(_, i)| *i);
        let mut fold = k.typ != "f" && k.cols == 1 && col.is_some();
        if fold {
            fold = match declared {
                Some(d) => !d(&k.id),
                None => k.name == default_constraint_name(&k.typ, &t.name, &t.columns[col.unwrap()].name),
            };
        }
        if fold {
            let col = &mut t.columns[col.unwrap()];
            node = col.id.clone();
            col.inline.push(k.clone());
        } else {
            t.constraints.push(k.clone());
        }
        c.oids.insert(key("pg_constraint", oid, 0), node.clone());
        if idx != 0 && k.typ != "f" {
            c.oids.insert(key("pg_class", idx, 0), node);
        }
    }

    // Standalone indexes.
    for r in rows(conn, &format!("SELECT i.indexrelid::bigint, i.indrelid::bigint, n.nspname::text, ic.relname::text, pg_get_indexdef(i.indexrelid), i.indisvalid
        FROM pg_index i JOIN pg_class ic ON ic.oid = i.indexrelid JOIN pg_namespace n ON n.oid = ic.relnamespace
        JOIN pg_class tc ON tc.oid = i.indrelid
        WHERE tc.relkind = 'r' AND {us}
          AND NOT EXISTS (SELECT 1 FROM pg_constraint co WHERE co.conindid = i.indexrelid AND co.conrelid = i.indrelid AND co.contype IN ('p', 'u', 'x'))
        ORDER BY 3, 4")).await? {
        let (oid, rel, schema, name): (i64, i64, String, String) = (r.try_get(0)?, r.try_get(1)?, r.try_get(2)?, r.try_get(3)?);
        let Some(table) = rel_oid.get(&rel).filter(|id| c.tables.contains_key(*id)).cloned() else { continue };
        let id = model::id(Kind::Index, &schema, &name, "");
        c.oids.insert(key("pg_class", oid, 0), id.clone());
        c.indexes.insert(id.clone(), Index { id, table, def: r.try_get(4)?, valid: r.try_get(5)? });
    }

    // Views: definition and rewrite rules (what pg_depend points at).
    for r in rows(conn, &format!("SELECT c.oid::bigint, pg_get_viewdef(c.oid, true), r.oid::bigint
        FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
        JOIN pg_rewrite r ON r.ev_class = c.oid AND r.rulename = '_RETURN'
        WHERE c.relkind = 'v' AND {us}")).await? {
        let (oid, def, rule): (i64, String, i64) = (r.try_get(0)?, r.try_get(1)?, r.try_get(2)?);
        if let Some(vw) = rel_oid.get(&oid).and_then(|id| c.views.get_mut(id)) {
            let q = def.trim();
            vw.query = q.strip_suffix(';').unwrap_or(q).to_string();
            c.oids.insert(key("pg_rewrite", rule, 0), vw.id.clone());
        }
    }

    // Functions.
    for r in rows(conn, &format!("SELECT p.oid::bigint, n.nspname::text, p.proname::text,
        coalesce((SELECT string_agg(format_type(t, NULL), ',' ORDER BY o) FROM unnest(p.proargtypes::oid[]) WITH ORDINALITY u(t, o)), ''),
        pg_get_functiondef(p.oid), pg_get_function_result(p.oid),
        {}, {},
        l.lanname::text, coalesce(p.prosrc, '')
        FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace JOIN pg_language l ON l.oid = p.prolang
        WHERE p.prokind = 'f' AND {us} AND {}
        ORDER BY 2, 3, 4", acl_list("coalesce(p.proacl, acldefault('f', p.proowner))"), acl_list("acldefault('f', p.proowner)"),
        not_ext_member("pg_proc", "p.oid"))).await? {
        let (schema, name, args, def_acl): (String, String, String, String) = (r.try_get(1)?, r.try_get(2)?, r.try_get(3)?, r.try_get(7)?);
        let mut f = Function { oid: r.try_get(0)?, def: r.try_get(4)?, result: r.try_get(5)?, acl: r.try_get(6)?, lang: r.try_get(8)?,
            body: r.try_get(9)?, ..Default::default() };
        if f.acl == def_acl {
            f.acl = String::new(); // default privileges (EXECUTE to PUBLIC)
        } else if f.acl.is_empty() {
            f.acl = ACL_NONE.into(); // everything revoked
        }
        f.id = model::id(Kind::Function, &schema, &format!("{name}({args})"), "");
        c.oids.insert(key("pg_proc", f.oid, 0), f.id.clone());
        c.functions.insert(f.id.clone(), f);
    }

    // Triggers.
    for r in rows(conn, &format!("SELECT t.oid::bigint, t.tgrelid::bigint, t.tgname::text, pg_get_triggerdef(t.oid, true), t.tgenabled::text
        FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE NOT t.tgisinternal AND {us} ORDER BY 2, 3")).await? {
        let (oid, table_oid, name): (i64, i64, String) = (r.try_get(0)?, r.try_get(1)?, r.try_get(2)?);
        let Some(t) = rel_oid.get(&table_oid).and_then(|id| c.tables.get(id)) else { continue };
        let id = model::id(Kind::Trigger, &t.schema, &t.name, &name);
        let tg = Trigger { id: id.clone(), table: t.id.clone(), def: r.try_get(3)?, enabled: r.try_get(4)?, table_oid };
        c.oids.insert(key("pg_trigger", oid, 0), id.clone());
        c.triggers.insert(id, tg);
    }

    // Types: extension types, table row types and arrays resolve to nodes.
    let mut ext_of: HashMap<i64, i64> = HashMap::new();
    for r in rows(conn, "SELECT objid::bigint, refobjid::bigint FROM pg_depend
        WHERE classid = 'pg_type'::regclass AND refclassid = 'pg_extension'::regclass AND deptype = 'e'").await? {
        ext_of.insert(r.try_get(0)?, r.try_get(1)?);
    }
    for r in rows(conn, "SELECT oid::bigint, typelem::bigint, typrelid::bigint FROM pg_type WHERE oid >= 16384").await? {
        let (t, elem, rel): (i64, i64, i64) = (r.try_get(0)?, r.try_get(1)?, r.try_get(2)?);
        let base = if elem != 0 { elem } else { t };
        if let Some(e) = ext_of.get(&base).filter(|e| **e != 0) {
            let v = c.oids.get(&key("pg_extension", *e, 0)).cloned().unwrap_or_default();
            c.oids.insert(key("pg_type", t, 0), v);
        } else if rel != 0 && rel_oid.get(&rel).is_some_and(|s| !s.is_empty()) {
            c.oids.insert(key("pg_type", t, 0), rel_oid[&rel].clone());
        }
    }
    // Column defaults resolve to their column.
    for r in rows(conn, "SELECT oid::bigint, adrelid::bigint, adnum::int FROM pg_attrdef").await? {
        let (oid, rel, num): (i64, i64, i32) = (r.try_get(0)?, r.try_get(1)?, r.try_get(2)?);
        if let Some((tid, i)) = col_by_num.get(&rel).and_then(|m| m.get(&num)) {
            let id = c.tables[tid].columns[*i].id.clone();
            c.oids.insert(key("pg_attrdef", oid, 0), id);
        }
    }

    c.build_nodes();

    // Edges Postgres records itself (GR-2, FN-1).
    for r in rows(conn, "SELECT classid::regclass::text, objid::bigint, objsubid::int, refclassid::regclass::text, refobjid::bigint, refobjsubid::int
        FROM pg_depend WHERE deptype IN ('n', 'a') AND objid >= 16384 AND refobjid >= 16384").await? {
        let from = key(r.try_get::<String, _>(0)?.as_str(), r.try_get(1)?, r.try_get(2)?);
        let to = key(r.try_get::<String, _>(3)?.as_str(), r.try_get(4)?, r.try_get(5)?);
        let (f, t) = (c.resolve(&from), c.resolve(&to));
        c.graph.use_(&f, &t);
    }
    Ok(c)
}

impl Catalog {
    /// Maps a pg_depend reference to a node ID ("" if not a node).
    pub(crate) fn resolve(&self, k: &ObjKey) -> String {
        if let Some(id) = self.oids.get(k) {
            return id.clone();
        }
        if k.sub != 0 {
            // e.g. a view column: the view itself
            return self.oids.get(&key(&k.class, k.oid, 0)).cloned().unwrap_or_default();
        }
        String::new()
    }

    /// Turns typed objects into graph nodes with canonical definitions, plus
    /// the parent edges (column -> table and so on).
    fn build_nodes(&mut self) {
        let g = &mut self.graph;
        let add = |g: &mut Graph, id: &str, k: Kind, def: J, iface: Option<J>| {
            let d = def.encode();
            let i = iface.map(|i| i.encode()).unwrap_or_else(|| d.clone());
            g.add(graph::Node { id: id.to_string(), kind: k, def: d, iface: i, src: None });
        };
        for sc in self.schemas.values() {
            add(g, &sc.id, Kind::Schema, J::obj([("name", J::s(&sc.name))]), None);
        }
        for e in self.extensions.values() {
            add(g, &e.id, Kind::Extension, J::obj([("name", J::s(&e.name)), ("schema", J::s(&e.schema))]), Some(J::obj([("name", J::s(&e.name))])));
        }
        for t in self.tables.values() {
            add(g, &t.id, Kind::Table, J::obj([("options", J::s(&t.options))]), Some(J::obj([])));
            for col in &t.columns {
                let mut inline: Vec<[String; 2]> = col.inline.iter().map(|k| [k.name.clone(), k.def.clone()]).collect();
                inline.sort_by(|a, b| a[0].cmp(&b[0]));
                add(g, &col.id, Kind::Column, J::obj([
                    ("type", J::s(&col.typ)), ("collation", J::s(&col.collation)), ("not_null", J::Bool(col.not_null)),
                    ("default", J::s(&col.default)), ("identity", J::s(&col.identity)), ("generated", J::s(&col.generated)),
                    ("constraints", J::pairs(Some(&inline))),
                ]), Some(J::obj([("type", J::s(&col.typ)), ("collation", J::s(&col.collation))])));
                g.use_(&col.id, &t.id);
            }
            for k in &t.constraints {
                add(g, &k.id, k.kind(), J::obj([("def", J::s(&k.def))]), None);
                g.use_(&k.id, &t.id);
            }
        }
        for ix in self.indexes.values() {
            add(g, &ix.id, Kind::Index, J::obj([("def", J::s(&ix.def)), ("valid", J::Bool(ix.valid))]), None);
            g.use_(&ix.id, &ix.table);
        }
        for vw in self.views.values() {
            add(g, &vw.id, Kind::View, J::obj([("query", J::s(&vw.query)), ("options", J::s(&vw.options)), ("columns", J::pairs(vw.columns.as_deref()))]),
                Some(J::obj([("columns", J::pairs(vw.columns.as_deref()))])));
        }
        for f in self.functions.values() {
            add(g, &f.id, Kind::Function, J::obj([("def", J::s(&f.def)), ("acl", J::s(&f.acl))]), Some(J::obj([("result", J::s(&f.result))])));
        }
        for tg in self.triggers.values() {
            add(g, &tg.id, Kind::Trigger, J::obj([("def", J::s(&tg.def)), ("enabled", J::s(&tg.enabled))]), None);
            g.use_(&tg.id, &tg.table);
        }
    }

    /// The table of a column or constraint node and its name.
    pub fn parent_of(&self, id: &str) -> Option<(&Table, String)> {
        for t in self.tables.values() {
            if let Some(col) = t.columns.iter().find(|c| c.id == id) {
                return Some((t, col.name.clone()));
            }
            if let Some(k) = t.constraints.iter().find(|k| k.id == id) {
                return Some((t, k.name.clone()));
            }
        }
        None
    }
}

/// Marks an ACL with no entries besides the owner's.
pub const ACL_NONE: &str = "none";

impl Function {
    /// The explicit "grantee=PRIVILEGE[*]" entries (empty = default).
    pub fn grants(&self) -> Vec<String> {
        if self.acl.is_empty() || self.acl == ACL_NONE {
            return vec![];
        }
        self.acl.split(',').map(String::from).collect()
    }

    /// Sets the function's privileges from scratch: revoke the default, then grant.
    pub fn grant_sql(&self) -> Vec<String> {
        let sig = self.id.strip_prefix("function:").unwrap_or(&self.id);
        let mut out = vec![format!("REVOKE ALL ON FUNCTION {sig} FROM PUBLIC")];
        for e in self.grants() {
            let (who, priv_) = e.split_once('=').unwrap_or((&e, ""));
            let mut q = format!("GRANT {} ON FUNCTION {sig} TO {who}", priv_.strip_suffix('*').unwrap_or(priv_));
            if priv_.ends_with('*') {
                q += " WITH GRANT OPTION";
            }
            out.push(q);
        }
        out
    }
}

/// Renders an ACL as sorted "grantee=PRIVILEGE[*]" entries without the
/// owner's own rows, so it reads the same whoever owns the object.
fn acl_list(acl: &str) -> String {
    format!("coalesce((SELECT string_agg(e, ',' ORDER BY e) FROM (
        SELECT CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE quote_ident(pg_get_userbyid(a.grantee)) END
               || '=' || a.privilege_type || CASE WHEN a.is_grantable THEN '*' ELSE '' END AS e
        FROM aclexplode({acl}) a WHERE a.grantee <> p.proowner) x), '')")
}

pub fn default_constraint_name(contype: &str, table: &str, col: &str) -> String {
    match contype {
        "p" => format!("{table}_pkey"),
        "u" => format!("{table}_{col}_key"),
        "c" => format!("{table}_{col}_check"),
        "x" => format!("{table}_{col}_excl"),
        _ => String::new(),
    }
}

/// Every key of a map, sorted (BTreeMap keys already are).
pub fn sorted_keys<V>(m: &BTreeMap<String, V>) -> Vec<String> {
    m.keys().cloned().collect()
}
