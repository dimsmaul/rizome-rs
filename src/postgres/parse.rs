//! State-file parser: turns SQL files into statements and nodes.

use super::lex::{lex, TokKind, Token};
use crate::fsys::{self, Fsys};
use crate::model::{self, Error, Errors, Kind, Node, Pos, Schema, Statement, Target};
use std::collections::HashMap;
use std::sync::LazyLock;

/// The schema of unqualified names.
pub const DEFAULT_SCHEMA: &str = "public";

/// A GRANT on a node that does not exist.
pub const CODE_UNKNOWN_TARGET: &str = "UNKNOWN_NODE";

/// Postgres's NAMEDATALEN-1: longer generated names need an explicit name.
const MAX_IDENT: usize = 63;

/// Failure of parse_dir: an I/O error, or the schema parsed so far plus every error.
#[derive(Debug)]
pub enum ParseError {
    Io(std::io::Error),
    Schema(Box<Schema>, Errors),
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ParseError::Io(e) => write!(f, "{e}"),
            ParseError::Schema(_, es) => f.write_str(&model::errors_string(es)),
        }
    }
}

impl std::error::Error for ParseError {}

/// Parses every .sql file under dir into one schema. All errors are returned.
pub fn parse_dir(fsys: &dyn Fsys, dir: &str) -> Result<Schema, ParseError> {
    let Some(mut files) = fsys::walk(fsys, dir).map_err(ParseError::Io)? else {
        return Err(ParseError::Io(std::io::Error::new(std::io::ErrorKind::NotFound, format!("open {dir}: file does not exist"))));
    };
    files.retain(|f| f.ends_with(".sql"));
    files.sort();
    let mut s = Schema::default();
    let mut errs = Errors::new();
    for f in files {
        let src = fsys::read_string(fsys, &f).map_err(ParseError::Io)?;
        let (stmts, ferrs) = parse_file(&f, &src);
        errs.extend(ferrs);
        for st in stmts {
            if let Err(e) = s.add(st) {
                errs.push(e);
            }
        }
    }
    errs.extend(check_grants(&s));
    if !errs.is_empty() {
        return Err(ParseError::Schema(Box::new(s), errs));
    }
    Ok(s)
}

/// Reports GRANT/REVOKE statements on functions the schema does not declare.
pub fn check_grants(s: &Schema) -> Errors {
    let mut errs = Errors::new();
    for g in &s.grants {
        for id in &g.grant.as_ref().unwrap().targets {
            if !s.nodes.contains_key(id) {
                errs.push(Error::new(CODE_UNKNOWN_TARGET, id, g.pos.clone(),
                    "privileges are set on a function the schema does not declare",
                    format!("check the function name and argument types in {}", g.pos)));
            }
        }
    }
    errs
}

fn clean_path(p: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for c in p.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(c),
        }
    }
    let s = parts.join("/");
    if p.starts_with('/') {
        format!("/{s}")
    } else if s.is_empty() {
        ".".into()
    } else {
        s
    }
}

/// Parses one state file.
pub fn parse_file(file: &str, src: &str) -> (Vec<Statement>, Errors) {
    let file = clean_path(file);
    let toks = match lex(src) {
        Ok(t) => t,
        Err(le) => {
            return (Vec::new(), vec![Error::new(model::CODE_SYNTAX, "", Pos { file, line: le.line }, le.msg,
                "fix the SQL; Postgres must accept the file as-is")]);
        }
    };
    let mut p = Parser { file, src, errs: Errors::new() };
    let mut out = Vec::new();
    let mut pending: Vec<model::Comment> = Vec::new();
    for raw in split_statements(&toks) {
        let mut body: Vec<Token> = Vec::new();
        for t in raw {
            if t.kind == TokKind::Comment && body.is_empty() {
                pending.push(p.comment(&t));
                continue;
            }
            body.push(t);
        }
        if body.is_empty() {
            continue;
        }
        let (anns, errs) = model::parse_annotations(&pending);
        p.errs.extend(errs);
        pending.clear();
        if let Some(st) = p.statement(&body, &anns) {
            out.push(st);
        }
    }
    let (anns, errs) = model::parse_annotations(&pending);
    p.errs.extend(errs);
    for a in anns {
        p.errs.push(Error::new(model::CODE_DANGLING_ANNOTATION, "", a.pos,
            format!("@rizome:{} is not followed by a statement", a.name), "move it above a CREATE statement or remove it"));
    }
    (out, p.errs)
}

/// Cuts tokens at top-level semicolons. A BEGIN ATOMIC body holds semicolons
/// until its matching END.
fn split_statements(toks: &[Token]) -> Vec<Vec<Token>> {
    let mut out = Vec::new();
    let mut cur = Vec::new();
    let mut atomic = 0i32;
    for (i, t) in toks.iter().enumerate() {
        if t.kind == TokKind::Ident && t.val == "atomic" && i > 0 && toks[i - 1].is("begin") {
            atomic = 1;
        } else if atomic > 0 && t.kind == TokKind::Ident {
            match t.val.as_str() {
                "case" => atomic += 1,
                "end" => atomic -= 1,
                _ => {}
            }
        }
        if t.is_punct(";") && atomic == 0 {
            out.push(std::mem::take(&mut cur));
            continue;
        }
        cur.push(t.clone());
    }
    out.push(cur);
    out
}

struct Parser<'a> {
    file: String,
    src: &'a str,
    errs: Errors,
}

const DATA_STATEMENTS: [&str; 11] =
    ["insert", "update", "delete", "truncate", "copy", "merge", "select", "with", "values", "call", "do"];

fn is_annotation(comment: &str) -> bool {
    let t = comment.trim();
    t.starts_with("@rizome:") || t.starts_with("@engine:")
}

fn quote_tok(s: &str) -> String {
    format!("\"{s}\"")
}

impl Parser<'_> {
    fn pos(&self, t: &Token) -> Pos {
        Pos { file: self.file.clone(), line: t.line }
    }

    fn comment(&self, t: &Token) -> model::Comment {
        model::Comment { text: t.val.clone(), pos: self.pos(t) }
    }

    fn comments(&self, ts: &[Token]) -> Vec<model::Comment> {
        ts.iter().map(|t| self.comment(t)).collect()
    }

    fn fail(&mut self, t: &Token, code: &str, node: &str, msg: impl Into<String>, fix: impl Into<String>) {
        let pos = self.pos(t);
        self.errs.push(Error::new(code, node, pos, msg, fix));
    }

    fn expected(&mut self, t: &Token, what: &str) {
        let got = if t.val.is_empty() { "end of statement" } else { &t.val };
        let msg = format!("expected {what}, found {}", quote_tok(got));
        self.fail(t, model::CODE_SYNTAX, "", msg, "fix the SQL; Postgres must accept the file as-is");
    }

    /// Classifies one statement and builds its nodes.
    fn statement(&mut self, all: &[Token], anns: &[model::Annotation]) -> Option<Statement> {
        let (first, last) = (&all[0], &all[all.len() - 1]);
        let mut st = Statement { pos: self.pos(first), sql: self.src[first.start..last.end].to_string(), ..Default::default() };
        let toks: Vec<Token> = all.iter().filter(|t| t.kind != TokKind::Comment).cloned().collect();
        let head = toks[0].val.clone();
        let up = head.to_uppercase();
        if head == "alter" || head == "drop" {
            self.fail(first, model::CODE_FORBIDDEN_STATEMENT, "", format!("{up} is not allowed in state files"),
                format!("describe the end state with CREATE; rizome plans the {up} for you"));
            return None;
        }
        if DATA_STATEMENTS.contains(&head.as_str()) {
            self.fail(first, model::CODE_FORBIDDEN_STATEMENT, "", format!("data statement {up} is not allowed in state files"),
                "move data changes to a data job");
            return None;
        }
        if head == "grant" || head == "revoke" {
            if !anns.is_empty() {
                self.fail(first, model::CODE_MISPLACED_ANNOTATION, "", format!("annotations cannot be set on {up}"),
                    "move them above the CREATE statement of the object");
            }
            let g = self.grant(&mut Cursor { toks: &toks, i: 1 }, head == "revoke")?;
            st.grant = Some(g);
            return Some(st);
        }
        if head != "create" {
            self.fail(first, model::CODE_UNSUPPORTED_STMT, "", format!("{up} statements are not supported in state files"),
                "remove it; state files hold CREATE statements only");
            return None;
        }

        let mut c = Cursor { toks: &toks, i: 1 };
        c.accept(&["or", "replace"]);
        let pk = c.peek();
        let n = if pk.is("unique") || pk.is("index") {
            self.index(&mut c)
        } else if pk.is("table") {
            c.next();
            if !self.table(&mut c, &mut st, all, anns) {
                return None;
            }
            return Some(st);
        } else if pk.is("view") {
            c.next();
            self.view(&mut c)
        } else if pk.is("function") {
            c.next();
            self.function(&mut c)
        } else if pk.is("trigger") || pk.is("constraint") {
            self.trigger(&mut c)
        } else if pk.is("extension") {
            c.next();
            self.extension(&mut c)
        } else if pk.is("schema") {
            c.next();
            self.schema(&mut c)
        } else {
            let mut what = pk.val.to_uppercase();
            if pk.is("temp") || pk.is("temporary") || pk.is("unlogged") {
                what += " objects";
            }
            self.fail(&pk, model::CODE_UNSUPPORTED_STMT, "", format!("CREATE {what} is not supported in this release"),
                "remove it, or keep it outside schema/");
            return None;
        };
        let mut n = n?;
        n.pos = st.pos.clone();
        let errs = model::apply(&mut n, anns, Target::Statement);
        self.errs.extend(errs);
        self.reject_inner_annotations(all, &n.id);
        st.nodes = vec![n];
        Some(st)
    }

    fn reject_inner_annotations(&mut self, all: &[Token], node: &str) {
        for t in all {
            if t.kind == TokKind::Comment && is_annotation(&t.val) {
                self.fail(t, model::CODE_MISPLACED_ANNOTATION, node, "annotation inside a statement is ignored by Postgres and by rizome",
                    "move it above the statement");
            }
        }
    }

    // ---- CREATE TABLE

    /// Parses CREATE TABLE [IF NOT EXISTS] name ( elements ) and adds the
    /// table, column, constraint and FK nodes to st.
    fn table(&mut self, c: &mut Cursor, st: &mut Statement, all: &[Token], anns: &[model::Annotation]) -> bool {
        c.accept(&["if", "not", "exists"]);
        let Some((s, name)) = c.qualified() else {
            let t = c.peek();
            self.expected(&t, "table name");
            return false;
        };
        let open = c.peek();
        if !open.is_punct("(") {
            self.fail(&open, model::CODE_UNSUPPORTED_STMT, "", "only CREATE TABLE name (columns ...) is supported",
                "write the columns out; PARTITION OF, OF type and AS query are not supported in this release");
            return false;
        }
        if c.group().is_none() {
            self.expected(&open, "closing parenthesis");
            return false;
        }
        while c.i < c.toks.len() {
            let t = c.next();
            if t.is("inherits") || t.is("partition") {
                self.fail(&t, model::CODE_UNSUPPORTED_STMT, "", format!("{} is not supported in this release", t.val.to_uppercase()),
                    "remove it");
                return false;
            }
        }

        let table_id = model::id(Kind::Table, &s, &name, "");
        let mut tbl = Node::new(table_id.clone(), Kind::Table, &s, &name);
        tbl.pos = st.pos.clone();
        let errs = model::apply(&mut tbl, anns, Target::Statement);
        self.errs.extend(errs);
        st.nodes.push(tbl);

        let k = all.iter().position(|t| t.start == open.start).unwrap();
        for el in split_elements(&all[k + 1..]) {
            let (el_anns, errs) = model::parse_annotations(&self.comments(&el.lead));
            self.errs.extend(errs);
            for t in &el.trail {
                if is_annotation(&t.val) {
                    self.fail(t, model::CODE_DANGLING_ANNOTATION, &table_id, "annotation is not followed by a column or constraint",
                        "move it above a column or remove it");
                }
            }
            if el.body.is_empty() {
                for a in el_anns {
                    self.errs.push(Error::new(model::CODE_DANGLING_ANNOTATION, &table_id, a.pos,
                        "annotation is not followed by a column or constraint", "move it above a column or remove it"));
                }
                continue;
            }
            let mut code = Vec::new();
            for t in &el.body {
                if t.kind == TokKind::Comment {
                    if is_annotation(&t.val) {
                        self.fail(t, model::CODE_MISPLACED_ANNOTATION, &table_id, "annotation inside a column definition",
                            "move it to its own line above the column");
                    }
                    continue;
                }
                code.push(t.clone());
            }
            for mut n in self.element(&s, &name, &code) {
                n.pos = self.pos(&code[0]);
                let errs = model::apply(&mut n, &el_anns, Target::Element);
                self.errs.extend(errs);
                st.nodes.push(n);
            }
        }
        true
    }

    /// Builds the nodes of one column or table constraint.
    fn element(&mut self, schema: &str, table: &str, code: &[Token]) -> Vec<Node> {
        let table_id = model::id(Kind::Table, schema, table, "");
        let mk = |k: Kind, sub: &str| {
            let mut n = Node::new(model::id(k, schema, table, sub), k, schema, table);
            n.sub = sub.to_string();
            n.parent = table_id.clone();
            n
        };
        let mut c = Cursor { toks: code, i: 0 };
        let mut named = String::new();
        if c.accept(&["constraint"]) {
            match c.name() {
                Some(n) => named = n,
                None => {
                    let t = c.peek();
                    self.expected(&t, "constraint name");
                    return vec![];
                }
            }
        }
        let t = c.peek();
        if t.is("primary") || t.is("unique") || t.is("check") || t.is("exclude") || t.is("foreign") {
            let mut kind = Kind::Constraint;
            let mut suffix = "";
            match t.val.as_str() {
                "primary" => {
                    c.accept(&["primary", "key"]);
                    if named.is_empty() {
                        named = format!("{table}_pkey");
                    }
                }
                "unique" => {
                    c.accept(&["unique"]);
                    c.accept(&["nulls", "not", "distinct"]);
                    c.accept(&["nulls", "distinct"]);
                    suffix = "key";
                }
                "foreign" => {
                    c.accept(&["foreign", "key"]);
                    kind = Kind::FK;
                    suffix = "fkey";
                }
                _ => {}
            }
            if named.is_empty() && !suffix.is_empty() {
                if let Some(cols) = c.group() {
                    let mut parts = vec![table.to_string()];
                    for col in cols {
                        if let Some(f) = col.first() {
                            parts.push(f.val.clone());
                        }
                    }
                    parts.push(suffix.to_string());
                    named = parts.join("_");
                }
            }
            if named.is_empty() || named.len() > MAX_IDENT {
                let up = t.val.to_uppercase();
                self.fail(&t, model::CODE_UNNAMED_OBJECT, &table_id, format!("{up} constraint needs a name"),
                    format!("write CONSTRAINT <name> {up} ...; the name is the node ID"));
                return vec![];
            }
            return vec![mk(kind, &named)];
        }
        if t.is("like") {
            self.fail(&t, model::CODE_UNSUPPORTED_STMT, &table_id, "LIKE in CREATE TABLE is not supported", "write the columns out");
            return vec![];
        }
        if !named.is_empty() {
            self.expected(&t, "PRIMARY KEY, UNIQUE, CHECK, EXCLUDE or FOREIGN KEY");
            return vec![];
        }

        let Some(col) = c.name() else {
            let t = c.peek();
            self.expected(&t, "column name");
            return vec![];
        };
        let mut out = vec![mk(Kind::Column, &col)];
        // Inline REFERENCES become fk nodes; everything else stays on the column.
        let mut depth = 0i32;
        let mut pending = String::new();
        while c.i < c.toks.len() {
            let t = c.next();
            if t.is_punct("(") {
                depth += 1;
            } else if t.is_punct(")") {
                depth -= 1;
            } else if depth > 0 {
            } else if t.is("constraint") {
                pending = c.name().unwrap_or_default();
            } else if t.is("references") {
                let fk = if pending.is_empty() { format!("{table}_{col}_fkey") } else { pending.clone() };
                if fk.len() > MAX_IDENT {
                    self.fail(&t, model::CODE_UNNAMED_OBJECT, &table_id, "foreign key needs a name",
                        "write CONSTRAINT <name> REFERENCES ...; the name is the node ID");
                    continue;
                }
                out.push(mk(Kind::FK, &fk));
                pending.clear();
            } else if t.is("not") || t.is("null") || t.is("unique") || t.is("primary") || t.is("check") || t.is("default") {
                pending.clear();
            }
        }
        out
    }

    // ---- other objects

    /// CREATE [UNIQUE] INDEX [CONCURRENTLY] [IF NOT EXISTS] name ON [ONLY] table ...
    fn index(&mut self, c: &mut Cursor) -> Option<Node> {
        c.accept(&["unique"]);
        c.accept(&["index"]);
        let online = c.accept(&["concurrently"]);
        c.accept(&["if", "not", "exists"]);
        if c.peek().is("on") {
            let t = c.peek();
            self.fail(&t, model::CODE_UNNAMED_OBJECT, "", "index has no name",
                "name it: CREATE INDEX <name> ON ...; the name is the node ID");
            return None;
        }
        let name = c.name();
        if name.is_none() || !c.accept(&["on"]) {
            let t = c.peek();
            self.expected(&t, "index name and ON");
            return None;
        }
        let name = name.unwrap();
        c.accept(&["only"]);
        let Some((ts, tn)) = c.qualified() else {
            let t = c.peek();
            self.expected(&t, "table name");
            return None;
        };
        let mut n = Node::new(model::id(Kind::Index, &ts, &name, ""), Kind::Index, &ts, &name);
        n.parent = model::id(Kind::Table, &ts, &tn, "");
        n.online = online;
        Some(n)
    }

    /// CREATE [OR REPLACE] VIEW name ...
    fn view(&mut self, c: &mut Cursor) -> Option<Node> {
        let Some((s, n)) = c.qualified() else {
            let t = c.peek();
            self.expected(&t, "view name");
            return None;
        };
        Some(Node::new(model::id(Kind::View, &s, &n, ""), Kind::View, &s, &n))
    }

    /// CREATE [CONSTRAINT] TRIGGER name ... ON table ...
    fn trigger(&mut self, c: &mut Cursor) -> Option<Node> {
        c.accept(&["constraint"]);
        if !c.accept(&["trigger"]) {
            let t = c.peek();
            self.expected(&t, "TRIGGER");
            return None;
        }
        let Some(name) = c.name() else {
            let t = c.peek();
            self.expected(&t, "trigger name");
            return None;
        };
        while c.i < c.toks.len() && !c.peek().is("on") {
            c.next();
        }
        if !c.accept(&["on"]) {
            let t = c.peek();
            self.expected(&t, "ON <table>");
            return None;
        }
        let Some((s, t)) = c.qualified() else {
            let tk = c.peek();
            self.expected(&tk, "table name");
            return None;
        };
        let mut n = Node::new(model::id(Kind::Trigger, &s, &t, &name), Kind::Trigger, &s, &t);
        n.sub = name;
        n.parent = model::id(Kind::Table, &s, &t, "");
        Some(n)
    }

    /// CREATE SCHEMA [IF NOT EXISTS] name [AUTHORIZATION role]
    fn schema(&mut self, c: &mut Cursor) -> Option<Node> {
        c.accept(&["if", "not", "exists"]);
        if c.peek().is("authorization") {
            let t = c.peek();
            self.fail(&t, model::CODE_UNNAMED_OBJECT, "", "schema has no name", "write CREATE SCHEMA <name>");
            return None;
        }
        let Some(name) = c.name() else {
            let t = c.peek();
            self.expected(&t, "schema name");
            return None;
        };
        Some(Node::new(model::id(Kind::Schema, &name, &name, ""), Kind::Schema, &name, &name))
    }

    /// CREATE EXTENSION [IF NOT EXISTS] name [WITH] [SCHEMA s] ...
    fn extension(&mut self, c: &mut Cursor) -> Option<Node> {
        c.accept(&["if", "not", "exists"]);
        let Some(name) = c.name() else {
            let t = c.peek();
            self.expected(&t, "extension name");
            return None;
        };
        let mut schema = DEFAULT_SCHEMA.to_string();
        c.accept(&["with"]);
        if c.accept(&["schema"]) {
            match c.name() {
                Some(s) => schema = s,
                None => {
                    let t = c.peek();
                    self.expected(&t, "schema name");
                    return None;
                }
            }
        }
        Some(Node::new(model::id(Kind::Extension, &schema, &name, ""), Kind::Extension, &schema, &name))
    }

    /// CREATE [OR REPLACE] FUNCTION name(args) ...; the ID carries the
    /// identity argument types in regprocedure spelling.
    fn function(&mut self, c: &mut Cursor) -> Option<Node> {
        let id = self.func_sig(c)?;
        let s = id.strip_prefix("function:").unwrap();
        let (schema, rest) = s.split_once('.').unwrap_or(("", s));
        Some(Node::new(id.clone(), Kind::Function, schema, rest))
    }

    /// Reads name(args) and returns the function node ID.
    fn func_sig(&mut self, c: &mut Cursor) -> Option<String> {
        let Some((s, name)) = c.qualified() else {
            let t = c.peek();
            self.expected(&t, "function name");
            return None;
        };
        let arg_tok = c.peek();
        let Some(args) = c.group() else {
            self.expected(&arg_tok, "argument list");
            return None;
        };
        let mut types = Vec::new();
        for a in &args {
            match identity_arg(a) {
                Some(t) => {
                    if !t.is_empty() {
                        types.push(t);
                    }
                }
                None => {
                    self.fail(&arg_tok, model::CODE_SYNTAX, "", format!("cannot read function argument {}", quote_tok(&join(a))),
                        "write arguments as [mode] [name] type [DEFAULT value]");
                    return None;
                }
            }
        }
        let sig = format!("{name}({})", types.join(","));
        Some(model::id(Kind::Function, &s, &sig, ""))
    }

    /// GRANT privs ON FUNCTION f(args)[, ...] TO roles, or the REVOKE form.
    fn grant(&mut self, c: &mut Cursor, revoke: bool) -> Option<model::Grant> {
        let verb = if revoke { "REVOKE" } else { "GRANT" };
        if revoke {
            c.accept(&["grant", "option", "for"]);
        }
        while c.i < c.toks.len() && !c.peek().is("on") && !c.peek().is("to") && !c.peek().is("from") {
            c.next();
        }
        if !c.accept(&["on"]) {
            let t = c.peek();
            self.fail(&t, model::CODE_UNSUPPORTED_STMT, "", format!("{verb} of a role is not supported in state files"),
                "manage role membership outside rizome");
            return None;
        }
        if !c.accept(&["function"]) && !c.accept(&["routine"]) {
            let t = c.peek();
            let what = t.val.to_uppercase();
            self.fail(&t, model::CODE_UNSUPPORTED_STMT, "",
                format!("{verb} ON {what} is not supported in this release; only function privileges are"),
                "remove it, or keep it outside schema/");
            return None;
        }
        let mut g = model::Grant { revoke, ..Default::default() };
        loop {
            let id = self.func_sig(c)?;
            g.targets.push(id);
            if !c.punct(",") {
                break;
            }
        }
        if !c.accept(&["to"]) && !c.accept(&["from"]) {
            let t = c.peek();
            self.expected(&t, "TO or FROM");
            return None;
        }
        loop {
            let t = c.next();
            if t.is("public") {
            } else if t.is("current_user") || t.is("session_user") || t.is("current_role") {
                self.fail(&t, model::CODE_UNSUPPORTED_STMT, "", format!("{} differs per database", t.val.to_uppercase()), "name the role");
                return None;
            } else if t.kind == TokKind::Ident || t.kind == TokKind::Quoted {
                g.roles.push(t.val.clone());
            } else {
                self.expected(&t, "role name");
                return None;
            }
            if !c.punct(",") {
                break;
            }
        }
        Some(g)
    }
}

struct Element {
    lead: Vec<Token>,
    body: Vec<Token>,
    trail: Vec<Token>,
}

/// Splits the tokens after "(" of CREATE TABLE into elements up to the
/// matching ")".
fn split_elements(toks: &[Token]) -> Vec<Element> {
    let mut out = Vec::new();
    let mut cur: Vec<Token> = Vec::new();
    let mut depth = 1i32;
    fn flush(cur: &mut Vec<Token>, out: &mut Vec<Element>) {
        let mut i = 0;
        while i < cur.len() && cur[i].kind == TokKind::Comment {
            i += 1;
        }
        let mut j = cur.len();
        while j > i && cur[j - 1].kind == TokKind::Comment {
            j -= 1;
        }
        out.push(Element { lead: cur[..i].to_vec(), body: cur[i..j].to_vec(), trail: cur[j..].to_vec() });
        cur.clear();
    }
    for t in toks {
        if t.kind == TokKind::Punct {
            match t.val.as_str() {
                "(" | "[" => depth += 1,
                ")" | "]" => {
                    depth -= 1;
                    if depth == 0 {
                        flush(&mut cur, &mut out);
                        return out;
                    }
                }
                "," if depth == 1 => {
                    // comments after the last code token belong to the next element
                    let mut j = cur.len();
                    while j > 0 && cur[j - 1].kind == TokKind::Comment {
                        j -= 1;
                    }
                    let moved = cur.split_off(j);
                    flush(&mut cur, &mut out);
                    cur = moved;
                    continue;
                }
                _ => {}
            }
        }
        cur.push(t.clone());
    }
    flush(&mut cur, &mut out);
    out
}

struct Cursor<'a> {
    toks: &'a [Token],
    i: usize,
}

impl Cursor<'_> {
    fn peek(&self) -> Token {
        if self.i < self.toks.len() {
            return self.toks[self.i].clone();
        }
        let t = &self.toks[self.toks.len() - 1];
        Token { kind: TokKind::Punct, val: String::new(), line: t.line, start: t.end, end: t.end }
    }

    fn next(&mut self) -> Token {
        let t = self.peek();
        self.i += 1;
        t
    }

    /// Consumes the keyword sequence if it is next.
    fn accept(&mut self, kws: &[&str]) -> bool {
        for (j, kw) in kws.iter().enumerate() {
            if self.i + j >= self.toks.len() || !self.toks[self.i + j].is(kw) {
                return false;
            }
        }
        self.i += kws.len();
        true
    }

    fn punct(&mut self, v: &str) -> bool {
        if self.peek().is_punct(v) {
            self.i += 1;
            return true;
        }
        false
    }

    fn name(&mut self) -> Option<String> {
        let t = self.peek();
        if t.kind != TokKind::Ident && t.kind != TokKind::Quoted {
            return None;
        }
        self.i += 1;
        Some(t.val)
    }

    /// Reads [schema.]name.
    fn qualified(&mut self) -> Option<(String, String)> {
        let a = self.name()?;
        if self.punct(".") {
            let b = self.name()?;
            return Some((a, b));
        }
        Some((DEFAULT_SCHEMA.to_string(), a))
    }

    /// Tokens inside the parenthesis at the cursor, split on top-level commas.
    fn group(&mut self) -> Option<Vec<Vec<Token>>> {
        if !self.punct("(") {
            return None;
        }
        let mut out: Vec<Vec<Token>> = Vec::new();
        let mut cur: Vec<Token> = Vec::new();
        let mut depth = 1i32;
        while self.i < self.toks.len() {
            let t = self.next();
            if t.kind == TokKind::Punct {
                match t.val.as_str() {
                    "(" | "[" => depth += 1,
                    ")" | "]" => {
                        depth -= 1;
                        if depth == 0 {
                            if !cur.is_empty() || !out.is_empty() {
                                out.push(cur);
                            }
                            return Some(out);
                        }
                    }
                    "," if depth == 1 => {
                        out.push(std::mem::take(&mut cur));
                        continue;
                    }
                    _ => {}
                }
            }
            cur.push(t);
        }
        None
    }
}

static MULTI_WORD: [&str; 10] = [
    "double precision", "character varying", "char varying", "bit varying", "timestamp with", "timestamp without",
    "time with", "time without", "national character", "national char",
];

/// The normalised type of one argument, or "" for OUT arguments.
fn identity_arg(a: &[Token]) -> Option<String> {
    if a.is_empty() {
        return None;
    }
    let mut a = a;
    match a[0].val.as_str() {
        "out" => return Some(String::new()),
        "in" | "inout" | "variadic" => a = &a[1..],
        _ => {}
    }
    if let Some(i) = a.iter().position(|t| t.is("default") || t.is_punct("=")) {
        a = &a[..i];
    }
    if a.is_empty() {
        return None;
    }
    if a.len() > 1 {
        let next = &a[1];
        let named = (next.kind != TokKind::Punct || (next.val != "(" && next.val != "[" && next.val != "."))
            && !MULTI_WORD.contains(&format!("{} {}", a[0].val, next.val).as_str());
        if named {
            a = &a[1..];
        }
    }
    Some(norm_type(a))
}

static TYPE_ALIASES: LazyLock<HashMap<&'static str, &'static str>> = LazyLock::new(|| {
    HashMap::from([
        ("int", "integer"), ("int4", "integer"), ("int2", "smallint"), ("int8", "bigint"),
        ("float4", "real"), ("float8", "double precision"), ("float", "double precision"),
        ("bool", "boolean"), ("decimal", "numeric"),
        ("varchar", "character varying"), ("char varying", "character varying"),
        ("char", "character"), ("bpchar", "character"),
        ("timestamptz", "timestamp with time zone"), ("timestamp", "timestamp without time zone"),
        ("timetz", "time with time zone"), ("time", "time without time zone"),
    ])
});

/// Renders a type the way format_type/regprocedure print it.
fn norm_type(a: &[Token]) -> String {
    let mut words: Vec<String> = Vec::new();
    let mut array = String::new();
    let mut depth = 0i32;
    let mut dot = false;
    for t in a {
        if depth == 0 && t.is_punct(".") {
            dot = true;
        } else if dot && !words.is_empty() && (t.kind == TokKind::Ident || t.kind == TokKind::Quoted) {
            let l = words.len() - 1;
            words[l] = format!("{}.{}", words[l], t.val);
            dot = false;
        } else if t.is_punct("(") {
            depth += 1;
        } else if t.is_punct(")") {
            depth -= 1;
        } else if depth > 0 {
        } else if t.is_punct("[") {
            array += "[]";
        } else if t.kind == TokKind::Punct || t.kind == TokKind::Number {
        } else if t.is("array") {
            array += "[]";
        } else {
            words.push(t.val.clone());
        }
    }
    let w = words.join(" ");
    let w = w.strip_prefix("pg_catalog.").unwrap_or(&w);
    let w = w.strip_prefix("public.").unwrap_or(w);
    let w = TYPE_ALIASES.get(w).copied().unwrap_or(w);
    format!("{w}{array}")
}

fn join(ts: &[Token]) -> String {
    ts.iter().map(|t| t.val.as_str()).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn describe(s: &Schema) -> String {
        let mut b = String::new();
        for (id, n) in &s.nodes {
            b += &format!("{:<55} {}", id, n.pos);
            if !n.parent.is_empty() {
                b += &format!(" parent={}", n.parent);
            }
            if !n.feature.is_empty() {
                b += &format!(" feature={}", n.feature);
            }
            if n.online {
                b += " online";
            }
            if !n.uses.is_empty() {
                b += &format!(" uses={}", n.uses.join(","));
            }
            for r in &n.requires {
                b += &format!(" requires=[{} | {}]", r.sql, r.message);
            }
            b += "\n";
        }
        b
    }

    #[test]
    fn parse_acme_matches_go_golden() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let s = parse_dir(&fsys::DirFs::new(root.join("testdata/acme-db")), "schema").unwrap();
        let want = std::fs::read_to_string(root.join("testdata/golden/acme-nodes.txt")).unwrap();
        assert_eq!(describe(&s), want);
    }

    fn ids(src: &str) -> (Vec<String>, Errors) {
        let (stmts, errs) = parse_file("schema/x.sql", src);
        (stmts.iter().flat_map(|s| s.nodes.iter().map(|n| n.id.clone())).collect(), errs)
    }

    #[test]
    fn function_signatures() {
        let (got, errs) = ids("CREATE FUNCTION f(a int, OUT b text, VARIADIC c varchar[], d double precision DEFAULT 1) RETURNS int LANGUAGE sql AS $$ SELECT 1 $$;");
        assert!(errs.is_empty(), "{errs:?}");
        assert_eq!(got, vec!["function:public.f(integer,character varying[],double precision)"]);
    }

    #[test]
    fn forbidden_statements() {
        let (_, errs) = ids("ALTER TABLE x ADD COLUMN y int; INSERT INTO x VALUES (1);");
        let codes: Vec<_> = errs.iter().map(|e| e.code.as_str()).collect();
        assert_eq!(codes, vec!["FORBIDDEN_STATEMENT", "FORBIDDEN_STATEMENT"]);
    }

    #[test]
    fn table_elements() {
        let (got, errs) = ids("CREATE TABLE t (id int PRIMARY KEY, a int REFERENCES o(id), UNIQUE (a), CONSTRAINT c CHECK (a > 0));");
        assert!(errs.is_empty(), "{errs:?}");
        assert_eq!(got, vec!["table:public.t", "column:public.t.id", "column:public.t.a", "fk:public.t.t_a_fkey",
            "constraint:public.t.t_a_key", "constraint:public.t.c"]);
    }
}
