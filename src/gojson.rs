//! JSON written byte-for-byte the way Go's encoding/json marshals maps,
//! slices, strings and bools. Canonical definitions are hashed, so this must
//! match Go exactly: sorted keys, and <, >, & escaped as <, >, &.

use std::collections::BTreeMap;

#[derive(Clone, Debug)]
pub enum J {
    Null,
    Bool(bool),
    Str(String),
    Arr(Vec<J>),
    Obj(BTreeMap<String, J>),
}

impl J {
    pub fn obj<const N: usize>(pairs: [(&str, J); N]) -> J {
        J::Obj(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }

    pub fn s(v: &str) -> J {
        J::Str(v.to_string())
    }

    /// A Go [][2]string: nil marshals as null.
    pub fn pairs(v: Option<&[[String; 2]]>) -> J {
        match v {
            None => J::Null,
            Some(v) => J::Arr(v.iter().map(|p| J::Arr(vec![J::s(&p[0]), J::s(&p[1])])).collect()),
        }
    }

    pub fn encode(&self) -> String {
        let mut out = String::new();
        self.write(&mut out);
        out
    }

    fn write(&self, out: &mut String) {
        match self {
            J::Null => out.push_str("null"),
            J::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            J::Str(s) => write_str(out, s),
            J::Arr(a) => {
                out.push('[');
                for (i, v) in a.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    v.write(out);
                }
                out.push(']');
            }
            J::Obj(m) => {
                out.push('{');
                for (i, (k, v)) in m.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_str(out, k);
                    out.push(':');
                    v.write(out);
                }
                out.push('}');
            }
        }
    }
}

fn write_str(out: &mut String, s: &str) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '<' | '>' | '&' | '\u{0}'..='\u{1f}' => {
                let b = c as u8;
                out.push_str("\\u00");
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0xf) as usize] as char);
            }
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_go() {
        let j = J::obj([("b", J::s("a<b>&\"\\\n\u{8}")), ("a", J::Bool(true)), ("c", J::pairs(None)), ("d", J::pairs(Some(&[])))]);
        let want = concat!(r#"{"a":true,"b":"a"#, "\\u003cb\\u003e\\u0026", r#"\"\\\n\u0008","c":null,"d":[]}"#);
        assert_eq!(j.encode(), want);
    }
}
