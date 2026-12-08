//! Renderer: turns a catalog into CREATE statements (state files or scripts).

use super::{default_constraint_name, quote_ident, Catalog, Column, Table, DEFAULT_SCHEMA};
use crate::model::{self, Kind};
use std::collections::HashMap;

/// One rendered CREATE statement and the nodes it creates.
#[derive(Clone, Debug, Default)]
pub struct Stmt {
    pub kind: String, // kind of the main node, or "grant"
    pub main: String, // main node ID
    pub nodes: Vec<String>,
    pub sql: String,    // without trailing semicolon
    pub file: String,   // suggested state file, e.g. tables/account.sql
    pub target: String, // GRANT/REVOKE statements: the function they apply to
}

/// Source annotations of a node (None if none).
pub type Annotations<'a> = Option<&'a dyn Fn(&str) -> Option<model::Node>>;

pub fn qname(schema: &str, name: &str) -> String {
    if schema == DEFAULT_SCHEMA {
        return quote_ident(name);
    }
    format!("{}.{}", quote_ident(schema), quote_ident(name))
}

/// Puts objects of schemas other than public in a folder named after it.
pub fn in_schema(schema: &str, file: &str) -> String {
    if schema == DEFAULT_SCHEMA { file.to_string() } else { format!("{schema}/{file}") }
}

fn annotation_lines(n: Option<&model::Node>, indent: &str, element: bool) -> String {
    let Some(n) = n else { return String::new() };
    let mut b = String::new();
    if !n.feature.is_empty() {
        b += &format!("{indent}-- @rizome:feature {}\n", n.feature);
    }
    if element {
        return b;
    }
    if !n.uses.is_empty() {
        b += &format!("{indent}-- @rizome:uses {}\n", n.uses.join(", "));
    }
    if n.online {
        b += &format!("{indent}-- @rizome:online\n");
    }
    for r in &n.requires {
        b += &format!("{indent}-- @rizome:requires {}\n{indent}--   | {}\n", r.sql, r.message);
    }
    b
}

impl Catalog {
    /// CREATE statements, one per object, in dependency order, keeping only
    /// nodes keep accepts. With ann, source annotations are written back.
    pub fn render(&self, order: &[String], keep: Option<&dyn Fn(&str) -> bool>, ann: Annotations) -> Vec<Stmt> {
        let all = |_: &str| true;
        let keep: &dyn Fn(&str) -> bool = keep.unwrap_or(&all);
        let mut out = Vec::new();
        for id in order {
            if !keep(id) {
                continue;
            }
            if let Some(st) = self.render_node(id, keep, ann) {
                let file = st.file.clone();
                out.push(st);
                if let Some(f) = self.functions.get(id).filter(|f| !f.acl.is_empty()) {
                    out.push(Stmt { kind: "grant".into(), sql: f.grant_sql().join(";\n"), file, target: id.clone(), ..Default::default() });
                }
            }
        }
        out
    }

    /// Render for one script that runs top to bottom: foreign keys go last as
    /// ALTER TABLE (like pg_dump).
    pub fn render_script(&self, order: &[String], keep: Option<&dyn Fn(&str) -> bool>, ann: Annotations) -> Vec<Stmt> {
        let all = |_: &str| true;
        let keep: &dyn Fn(&str) -> bool = keep.unwrap_or(&all);
        let no_fk = |id: &str| keep(id) && !id.starts_with("fk:");
        let mut out = self.render(order, Some(&no_fk), ann);
        let mut fks: HashMap<&str, (&Table, &super::Constraint)> = HashMap::new();
        for t in self.tables.values() {
            for k in &t.constraints {
                if k.typ == "f" {
                    fks.insert(&k.id, (t, k));
                }
            }
        }
        for id in order {
            if let Some((t, k)) = fks.get(id.as_str()).filter(|_| keep(id)) {
                out.push(Stmt { kind: Kind::FK.to_string(), main: id.clone(), nodes: vec![id.clone()],
                    sql: format!("ALTER TABLE {} ADD CONSTRAINT {} {}", qname(&t.schema, &t.name), quote_ident(&k.name), k.def),
                    file: in_schema(&t.schema, &format!("tables/{}.sql", t.name)), ..Default::default() });
            }
        }
        out
    }

    fn render_node(&self, id: &str, keep: &dyn Fn(&str) -> bool, ann: Annotations) -> Option<Stmt> {
        let get = |id: &str| ann.and_then(|a| a(id));
        let head = annotation_lines(get(id).as_ref(), "", false);
        let one = |k: Kind, sql: String, file: String| Some(Stmt {
            kind: k.to_string(), main: id.to_string(), nodes: vec![id.to_string()], sql: format!("{head}{sql}"), file, ..Default::default()
        });
        if let Some(sc) = self.schemas.get(id) {
            return one(Kind::Schema, format!("CREATE SCHEMA {}", quote_ident(&sc.name)), format!("{}/schema.sql", sc.name));
        }
        if let Some(e) = self.extensions.get(id) {
            let mut sql = format!("CREATE EXTENSION {}", quote_ident(&e.name));
            if e.schema != DEFAULT_SCHEMA {
                sql += &format!(" SCHEMA {}", quote_ident(&e.schema));
            }
            return one(Kind::Extension, sql, format!("extensions/{}.sql", e.name));
        }
        if let Some(t) = self.tables.get(id) {
            let mut nodes = vec![id.to_string()];
            let mut lines: Vec<String> = Vec::new();
            for col in &t.columns {
                if !keep(&col.id) {
                    continue;
                }
                nodes.push(col.id.clone());
                let mut pre = annotation_lines(get(&col.id).as_ref(), "  ", true);
                if !pre.is_empty() && !lines.is_empty() {
                    pre = format!("\n{pre}");
                }
                lines.push(format!("{pre}  {}", self.column_sql(t, col)));
            }
            for k in &t.constraints {
                if !keep(&k.id) {
                    continue;
                }
                nodes.push(k.id.clone());
                let pre = annotation_lines(get(&k.id).as_ref(), "  ", true);
                lines.push(format!("{pre}  CONSTRAINT {} {}", quote_ident(&k.name), k.def));
            }
            let mut sql = format!("CREATE TABLE {} (\n{}\n)", qname(&t.schema, &t.name), lines.join(",\n"));
            if !t.options.is_empty() {
                sql += &format!(" WITH ({})", t.options);
            }
            return Some(Stmt { kind: Kind::Table.to_string(), main: id.to_string(), nodes, sql: format!("{head}{sql}"),
                file: in_schema(&t.schema, &format!("tables/{}.sql", t.name)), ..Default::default() });
        }
        if let Some(ix) = self.indexes.get(id) {
            let t = &self.tables[&ix.table];
            return one(Kind::Index, ix.def.clone(), in_schema(&t.schema, &format!("tables/{}.sql", t.name)));
        }
        if let Some(v) = self.views.get(id) {
            let mut sql = format!("CREATE VIEW {}", qname(&v.schema, &v.name));
            if !v.options.is_empty() {
                sql += &format!(" WITH ({})", v.options);
            }
            sql += &format!(" AS\n{}", v.query);
            return one(Kind::View, sql, in_schema(&v.schema, &format!("views/{}.sql", v.name)));
        }
        if let Some(f) = self.functions.get(id) {
            let def = f.def.trim();
            let def = def.replacen("CREATE OR REPLACE FUNCTION public.", "CREATE FUNCTION ", 1);
            let def = def.replacen("CREATE OR REPLACE FUNCTION ", "CREATE FUNCTION ", 1);
            let name = id.split_once('(').map(|x| x.0).unwrap_or(id);
            let name = name.strip_prefix("function:").unwrap_or(name);
            let (schema, name) = name.split_once('.').unwrap_or((name, ""));
            return one(Kind::Function, def, in_schema(schema, &format!("functions/{name}.sql")));
        }
        if let Some(tg) = self.triggers.get(id) {
            let t = &self.tables[&tg.table];
            let name = &id[id.rfind('.').unwrap() + 1..];
            return one(Kind::Trigger, tg.def.clone(), in_schema(&t.schema, &format!("triggers/{}_{name}.sql", t.name)));
        }
        None
    }

    /// Serial columns whose sequence was renamed or has its own settings.
    pub fn sequences(&self) -> Vec<SequenceNote> {
        let mut out = Vec::new();
        for t in self.tables.values() {
            for col in &t.columns {
                if col.seq.is_empty() {
                    continue;
                }
                let want = format!("{}_{}_seq", t.name, col.name);
                // ponytail: Postgres shortens names over 63 bytes its own way; those are not checked.
                let renamed = want.len() <= 63 && col.seq != want;
                if renamed || !col.seq_plain {
                    out.push(SequenceNote { column: col.id.clone(), sequence: qname(&t.schema, &col.seq), want, renamed });
                }
            }
        }
        out.sort_by(|a, b| a.column.cmp(&b.column));
        out
    }

    fn column_sql(&self, t: &Table, col: &Column) -> String {
        // Renders as serial; sequences() reports what serial cannot spell.
        let serial = if col.seq.is_empty() {
            ""
        } else {
            match col.typ.as_str() {
                "smallint" => "smallserial",
                "integer" => "serial",
                "bigint" => "bigserial",
                _ => "",
            }
        };
        let mut s = format!("{} {}", quote_ident(&col.name), if serial.is_empty() { &col.typ } else { serial });
        if !col.collation.is_empty() {
            s += &format!(" COLLATE {}", quote_ident(&col.collation));
        }
        if col.identity == "a" {
            s += " GENERATED ALWAYS AS IDENTITY";
        } else if col.identity == "d" {
            s += " GENERATED BY DEFAULT AS IDENTITY";
        } else if col.generated == "s" {
            s += &format!(" GENERATED ALWAYS AS ({}) STORED", col.default);
        } else if !serial.is_empty() {
            // the default is the serial's own sequence
        } else if !col.default.is_empty() {
            s += &format!(" DEFAULT {}", col.default);
        }
        if col.not_null && !col.inline.iter().any(|k| k.typ == "p") {
            s += " NOT NULL";
        }
        for k in &col.inline {
            let mut def = k.def.clone();
            if k.typ == "p" || k.typ == "u" {
                def = def.replacen(&format!(" ({})", quote_ident(&col.name)), "", 1);
            }
            if k.name != default_constraint_name(&k.typ, &t.name, &col.name) {
                def = format!("CONSTRAINT {} {def}", quote_ident(&k.name));
            }
            s += &format!(" {def}");
        }
        s
    }
}

/// A column's sequence that serial cannot spell exactly.
#[derive(Clone, Debug)]
pub struct SequenceNote {
    pub column: String,
    pub sequence: String,
    pub want: String, // serial's name for it, when renamed
    pub renamed: bool,
}

/// Joins statements into one SQL script.
pub fn script(stmts: &[Stmt]) -> String {
    let mut b = String::new();
    for (i, s) in stmts.iter().enumerate() {
        if i > 0 {
            b.push('\n');
        }
        b += &format!("{};\n", s.sql);
    }
    b
}
