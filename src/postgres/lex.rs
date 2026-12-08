//! Lexer for Postgres SQL state files.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokKind {
    Ident,   // keyword or identifier; val is lower-cased unless quoted
    Quoted,  // "quoted identifier"; val is unescaped
    String,  // '...', E'...', $tag$...$tag$
    Number,  //
    Punct,   // ( ) , ; . [ ] and operators
    Comment, // -- line comment; val is the text after "--"
}

#[derive(Clone, Debug)]
pub struct Token {
    pub kind: TokKind,
    pub val: String,
    pub line: usize,
    pub start: usize, // byte offsets in source
    pub end: usize,
}

impl Token {
    pub fn is(&self, kw: &str) -> bool {
        self.kind == TokKind::Ident && self.val == kw
    }
    pub fn is_punct(&self, v: &str) -> bool {
        self.kind == TokKind::Punct && self.val == v
    }
}

#[derive(Debug)]
pub struct LexError {
    pub line: usize,
    pub msg: String,
}

/// Splits Postgres SQL into tokens. Block comments are dropped; line comments
/// are kept (annotations live in them).
pub fn lex(src: &str) -> Result<Vec<Token>, LexError> {
    let b = src.as_bytes();
    let n = b.len();
    let mut toks = Vec::new();
    let mut line = 1usize;
    let mut i = 0usize;
    macro_rules! emit {
        ($k:expr, $val:expr, $start:expr, $sl:expr) => {
            toks.push(Token { kind: $k, val: $val, line: $sl, start: $start, end: i })
        };
    }
    while i < n {
        let c = b[i];
        let (start, start_line) = (i, line);
        if c == b'\n' {
            line += 1;
            i += 1;
        } else if c == b' ' || c == b'\t' || c == b'\r' || c == 0x0c {
            i += 1;
        } else if c == b'-' && i + 1 < n && b[i + 1] == b'-' {
            let j = src[i..].find('\n').unwrap_or(n - i);
            i += j;
            emit!(TokKind::Comment, src[start + 2..i].trim_end_matches('\r').to_string(), start, start_line);
        } else if c == b'/' && i + 1 < n && b[i + 1] == b'*' {
            let mut depth = 0i32;
            while i < n {
                if src[i..].starts_with("/*") {
                    depth += 1;
                    i += 2;
                } else if src[i..].starts_with("*/") {
                    depth -= 1;
                    i += 2;
                } else {
                    if b[i] == b'\n' {
                        line += 1;
                    }
                    i += 1;
                }
                if depth == 0 {
                    break;
                }
            }
            if depth != 0 {
                return Err(LexError { line: start_line, msg: "unterminated /* comment".into() });
            }
        } else if c == b'\'' || ((c == b'E' || c == b'e') && i + 1 < n && b[i + 1] == b'\'') {
            if c != b'\'' {
                i += 1;
            }
            let backslash = c != b'\'';
            i += 1;
            let mut closed = false;
            while i < n {
                let ch = b[i];
                if ch == b'\n' {
                    line += 1;
                }
                if backslash && ch == b'\\' {
                    i += 2;
                    continue;
                }
                if ch == b'\'' {
                    if i + 1 < n && b[i + 1] == b'\'' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err(LexError { line: start_line, msg: "unterminated string".into() });
            }
            i = i.min(n);
            emit!(TokKind::String, src[start..i].to_string(), start, start_line);
        } else if c == b'"' {
            i += 1;
            let mut v = Vec::new();
            let mut closed = false;
            while i < n {
                if b[i] == b'"' {
                    if i + 1 < n && b[i + 1] == b'"' {
                        v.push(b'"');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    closed = true;
                    break;
                }
                if b[i] == b'\n' {
                    line += 1;
                }
                v.push(b[i]);
                i += 1;
            }
            if !closed {
                return Err(LexError { line: start_line, msg: "unterminated quoted identifier".into() });
            }
            emit!(TokKind::Quoted, String::from_utf8_lossy(&v).into_owned(), start, start_line);
        } else if c == b'$' && !dollar_tag(&src[i..]).is_empty() {
            let tag = dollar_tag(&src[i..]).to_string();
            let Some(end) = src[i + tag.len()..].find(&tag) else {
                return Err(LexError { line: start_line, msg: format!("unterminated {tag} string") });
            };
            let body = &src[i..i + tag.len() + end + tag.len()];
            line += body.matches('\n').count();
            i += body.len();
            emit!(TokKind::String, body.to_string(), start, start_line);
        } else if is_ident_start(c) {
            while i < n && is_ident_part(b[i]) {
                i += 1;
            }
            emit!(TokKind::Ident, src[start..i].to_lowercase(), start, start_line);
        } else if c.is_ascii_digit() {
            while i < n && (is_ident_part(b[i]) || b[i] == b'.') {
                i += 1;
            }
            emit!(TokKind::Number, src[start..i].to_string(), start, start_line);
        } else {
            i += 1;
            emit!(TokKind::Punct, src[start..i].to_string(), start, start_line);
        }
    }
    Ok(toks)
}

/// Returns "$tag$" if s starts with a dollar-quote opener, else "".
fn dollar_tag(s: &str) -> &str {
    let b = s.as_bytes();
    if b.len() < 2 || b[0] != b'$' {
        return "";
    }
    for j in 1..b.len() {
        let c = b[j];
        if c == b'$' {
            return &s[..j + 1];
        }
        if is_ident_part(c) && (j != 1 || !c.is_ascii_digit()) {
            continue;
        }
        return "";
    }
    ""
}

fn is_ident_start(c: u8) -> bool {
    c == b'_' || c.is_ascii_alphabetic() || c >= 0x80
}

fn is_ident_part(c: u8) -> bool {
    is_ident_start(c) || c.is_ascii_digit() || c == b'$'
}
