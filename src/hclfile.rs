//! Reads and writes the HCL files rizome generates (changesets, profiles,
//! versions) and rizome.hcl, deterministically.

use hcl::eval::{Context, Evaluate, FuncArgs, FuncDef, ParamType};
use hcl::{Body, Value};
use std::collections::{BTreeMap, BTreeSet};

pub type Res<T> = Result<T, String>;

/// A decoded block body: attributes evaluated, sub-blocks kept, and every
/// name checked against the schema the caller reads (like gohcl).
pub struct Obj {
    pub file: String,
    pub labels: Vec<String>,
    attrs: BTreeMap<String, Value>,
    blocks: Vec<(String, Obj)>,
    used: std::cell::RefCell<BTreeSet<String>>,
}

fn env_func(args: FuncArgs) -> Result<Value, String> {
    let name = args[0].as_str().unwrap_or_default();
    Ok(Value::String(std::env::var(name).unwrap_or_default()))
}

/// Parses src. With env, the env("NAME") function is available (rizome.hcl).
pub fn parse(name: &str, src: &str, env: bool) -> Res<Obj> {
    let body = hcl::parse(src).map_err(|e| format!("{name}: {e}"))?;
    let mut ctx = Context::new();
    if env {
        ctx.declare_func("env", FuncDef::builder().param(ParamType::String).build(env_func));
    }
    decode(name, Vec::new(), &body, &ctx)
}

fn decode(file: &str, labels: Vec<String>, body: &Body, ctx: &Context) -> Res<Obj> {
    let mut attrs = BTreeMap::new();
    for a in body.attributes() {
        let v = a.expr().evaluate(ctx).map_err(|e| format!("{file}: {}: {e}", a.key()))?;
        if attrs.insert(a.key().to_string(), v).is_some() {
            return Err(format!("{file}: duplicate argument {:?}", a.key()));
        }
    }
    let mut blocks = Vec::new();
    for b in body.blocks() {
        let labels = b.labels().iter().map(|l| l.as_str().to_string()).collect();
        blocks.push((b.identifier().to_string(), decode(file, labels, b.body(), ctx)?));
    }
    Ok(Obj { file: file.to_string(), labels, attrs, blocks, used: Default::default() })
}

impl Obj {
    fn get(&self, name: &str) -> Option<&Value> {
        self.used.borrow_mut().insert(name.to_string());
        self.attrs.get(name)
    }

    fn type_err(&self, name: &str, want: &str) -> String {
        format!("{}: {name}: want {want}", self.file)
    }

    pub fn str(&self, name: &str) -> Res<String> {
        match self.get(name) {
            None | Some(Value::Null) => Ok(String::new()),
            Some(Value::String(s)) => Ok(s.clone()),
            Some(Value::Number(n)) => Ok(n.to_string()),
            Some(Value::Bool(b)) => Ok(b.to_string()),
            _ => Err(self.type_err(name, "a string")),
        }
    }

    pub fn required_str(&self, name: &str) -> Res<String> {
        if !self.attrs.contains_key(name) {
            return Err(format!("{}: missing required argument {name:?}", self.file));
        }
        self.str(name)
    }

    pub fn int(&self, name: &str) -> Res<i64> {
        match self.get(name) {
            None | Some(Value::Null) => Ok(0),
            Some(Value::Number(n)) => n.as_i64().ok_or_else(|| self.type_err(name, "a whole number")),
            Some(Value::String(s)) => s.parse().map_err(|_| self.type_err(name, "a whole number")),
            _ => Err(self.type_err(name, "a whole number")),
        }
    }

    pub fn bool(&self, name: &str) -> Res<bool> {
        match self.get(name) {
            None | Some(Value::Null) => Ok(false),
            Some(Value::Bool(b)) => Ok(*b),
            Some(Value::String(s)) if s == "true" || s == "false" => Ok(s == "true"),
            _ => Err(self.type_err(name, "a bool")),
        }
    }

    /// A list of strings; None when the attribute is absent (Go nil).
    pub fn list(&self, name: &str) -> Res<Option<Vec<String>>> {
        match self.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Array(a)) => a.iter().map(|v| match v {
                Value::String(s) => Ok(s.clone()),
                _ => Err(self.type_err(name, "a list of strings")),
            }).collect::<Res<Vec<_>>>().map(Some),
            _ => Err(self.type_err(name, "a list of strings")),
        }
    }

    pub fn map(&self, name: &str) -> Res<BTreeMap<String, String>> {
        match self.get(name) {
            None | Some(Value::Null) => Ok(BTreeMap::new()),
            Some(Value::Object(m)) => m.iter().map(|(k, v)| match v {
                Value::String(s) => Ok((k.clone(), s.clone())),
                _ => Err(self.type_err(name, "a map of strings")),
            }).collect(),
            _ => Err(self.type_err(name, "a map of strings")),
        }
    }

    /// The sub-blocks of one type, in file order.
    pub fn blocks(&self, kind: &str) -> Vec<&Obj> {
        self.used.borrow_mut().insert(format!("block:{kind}"));
        self.blocks.iter().filter(|(k, _)| k == kind).map(|(_, b)| b).collect()
    }

    /// The single label of a block.
    pub fn label(&self) -> String {
        self.labels.first().cloned().unwrap_or_default()
    }

    /// Fails on attributes or blocks the caller did not read (gohcl: "Unsupported argument").
    pub fn done(&self) -> Res<()> {
        let used = self.used.borrow();
        if let Some(k) = self.attrs.keys().find(|k| !used.contains(*k)) {
            return Err(format!("{}: unsupported argument {k:?}", self.file));
        }
        if let Some((k, _)) = self.blocks.iter().find(|(k, _)| !used.contains(&format!("block:{k}"))) {
            return Err(format!("{}: unsupported block type {k:?}", self.file));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Writing

fn escape(s: &str) -> String {
    s.replace("${", "$${").replace("%{", "%%{")
}

/// An HCL string literal.
pub fn quote(s: &str) -> String {
    let mut r = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '\\' => r.push_str("\\\\"),
            '"' => r.push_str("\\\""),
            '\n' => r.push_str("\\n"),
            '\r' => r.push_str("\\r"),
            '\t' => r.push_str("\\t"),
            c => r.push(c),
        }
    }
    format!("\"{}\"", escape(&r))
}

/// A list of strings.
pub fn list(xs: &[String]) -> String {
    format!("[{}]", xs.iter().map(|x| quote(x)).collect::<Vec<_>>().join(", "))
}

/// Multi-line text with the given marker.
pub fn heredoc(marker: &str, text: &str) -> String {
    format!("<<{marker}\n{}\n{marker}", escape(text.trim_end_matches('\n')))
}

/// Builds HCL text with aligned attributes.
#[derive(Default)]
pub struct Writer {
    b: String,
    indent: String,
}

impl Writer {
    /// Writes "name = value" lines aligned on "=". Empty values are skipped.
    pub fn attrs(&mut self, kv: &[(&str, String)]) {
        let width = kv.iter().filter(|p| !p.1.is_empty()).map(|p| p.0.len()).max().unwrap_or(0);
        for (k, v) in kv {
            if v.is_empty() {
                continue;
            }
            self.b += &format!("{}{:<width$} = {}\n", self.indent, k, v);
        }
    }

    /// A raw line at the current indent ("" writes a blank line).
    pub fn line(&mut self, s: &str) {
        if s.is_empty() {
            self.b.push('\n');
            return;
        }
        self.b += &format!("{}{s}\n", self.indent);
    }

    pub fn open(&mut self, header: &str) {
        self.line(&format!("{header} {{"));
        self.indent += "  ";
    }

    pub fn close(&mut self) {
        self.indent.truncate(self.indent.len() - 2);
        self.line("}");
    }

    /// A map attribute with sorted keys.
    pub fn map(&mut self, name: &str, m: &BTreeMap<String, String>) {
        let width = m.keys().map(|k| k.len() + 2).max().unwrap_or(0);
        self.line(&format!("{name} = {{"));
        for (k, v) in m {
            self.b += &format!("{}  {:<width$} = {}\n", self.indent, quote(k), quote(v));
        }
        self.line("}");
    }

    pub fn finish(self) -> String {
        self.b
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let o = parse("x.hcl", "thing \"a\" {\n  name = \"n ${x}\"\n  n = 3\n  xs = [\"a\", \"b\"]\n  doc = <<SQL\nSELECT $${1}\nSQL\n}\n", false);
        assert!(o.is_err(), "unescaped interpolation needs a variable");
        let o = parse("x.hcl", "thing \"a\" {\n  name = \"n $${x}\"\n  n = 3\n  xs = [\"a\", \"b\"]\n  doc = <<SQL\nSELECT $${1}\nSQL\n}\n", false).unwrap();
        let t = &o.blocks("thing")[0];
        assert_eq!(t.label(), "a");
        assert_eq!(t.str("name").unwrap(), "n ${x}");
        assert_eq!(t.int("n").unwrap(), 3);
        assert_eq!(t.list("xs").unwrap().unwrap(), vec!["a", "b"]);
        assert_eq!(t.str("doc").unwrap(), "SELECT ${1}\n");
        assert!(t.done().is_ok());
        assert_eq!(quote("a${b}\"\n"), r#""a$${b}\"\n""#);
    }

    #[test]
    fn env_function() {
        std::env::set_var("RIZOME_HCL_TEST", "postgres://x");
        let o = parse("r.hcl", "target \"t\" {\n  url = env(\"RIZOME_HCL_TEST\")\n}\n", true).unwrap();
        assert_eq!(o.blocks("target")[0].str("url").unwrap(), "postgres://x");
    }
}
