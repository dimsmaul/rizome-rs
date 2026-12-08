//! The rizome command line: a small cobra-compatible parser (same flags,
//! usage errors, help layout), text/JSON output and exit codes.

use crate::app::{self, Project};
use crate::model::{Errors, Pos};
use crate::postgres;
use crate::state;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write;

/// The rizome version, set at build time.
pub const VERSION: &str = "0.1.0-dev";

pub const EXIT_OK: i32 = 0;
pub const EXIT_BLOCKED: i32 = 1; // the command ran and found blocking problems
pub const EXIT_FAILED: i32 = 2; // the command could not run

// ---------------------------------------------------------------------------
// Output

#[derive(Serialize)]
struct Envelope<'a, T: Serialize> {
    command: &'a str,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<&'a T>,
    errors: &'a Errors,
    warnings: &'a Errors,
    #[serde(skip_serializing_if = "str::is_empty")]
    next: &'a str,
}

/// Renders one command's result as text or JSON (AG-6, AG-7).
struct Out {
    json: bool,
    strict: bool,
    command: String,
    warnings: Errors,
}

impl Out {
    /// Prints the result and returns the exit code. failed means the command
    /// could not run at all (errs explain why); otherwise errs block.
    fn done<T: Serialize>(&self, result: Option<&T>, errs: &Errors, failed: bool, text: impl FnOnce(&mut String), next: &str) -> i32 {
        let mut blocking = errs.len();
        if self.strict {
            blocking += self.warnings.len();
        }
        let next = errs.first().map(|e| e.fix.as_str()).unwrap_or(next);
        let mut w = String::new();
        if self.json {
            let e = Envelope { command: &self.command, ok: blocking == 0, result: if failed { None } else { result }, errors: errs, warnings: &self.warnings, next };
            w = state::go_json_indent(&e).expect("result serializes");
            w.push('\n');
        } else {
            if !failed {
                text(&mut w);
            }
            if !self.warnings.is_empty() {
                w += "\nwarnings:\n";
                for e in &self.warnings {
                    let _ = writeln!(w, "  {e}");
                }
            }
            if !errs.is_empty() {
                w += "\nerrors:\n";
                for e in errs {
                    let _ = writeln!(w, "  {e}");
                }
            }
            if !next.is_empty() {
                let _ = writeln!(w, "\nnext: {next}");
            }
        }
        print!("{w}");
        if failed {
            EXIT_FAILED
        } else if blocking > 0 {
            EXIT_BLOCKED
        } else {
            EXIT_OK
        }
    }

    fn fail(&self, errs: &Errors) -> i32 {
        self.done::<()>(None, errs, true, |_| {}, "")
    }
}

/// Prints aligned columns.
fn table(w: &mut String, rows: &[Vec<String>]) {
    let mut widths: HashMap<usize, usize> = HashMap::new();
    for r in rows {
        for (i, c) in r.iter().enumerate() {
            let n = c.chars().count();
            let e = widths.entry(i).or_default();
            *e = (*e).max(n);
        }
    }
    for r in rows {
        let mut b = String::new();
        for (i, c) in r.iter().enumerate() {
            if i == r.len() - 1 {
                b += c;
                break;
            }
            b += c;
            b += &" ".repeat(widths[&i] - c.chars().count() + 2);
        }
        let _ = writeln!(w, "  {}", b.trim_end_matches(' '));
    }
}

fn op_symbol(op: &str) -> &'static str {
    match op {
        "created" => "+",
        "changed" => "~",
        "recreated" => "*",
        "removed" => "-",
        _ => "",
    }
}

fn pos(p: &Pos) -> String {
    if p.file.is_empty() { String::new() } else { p.to_string() }
}

fn join_or(xs: &[String], empty: &str) -> String {
    if xs.is_empty() { empty.to_string() } else { xs.join(", ") }
}

fn or_none(s: &str) -> &str {
    if s.is_empty() { "(none)" } else { s }
}

// ---------------------------------------------------------------------------
// Commands and flags (cobra/pflag behaviour)

#[derive(Clone, Copy, PartialEq)]
enum FlagKind {
    Bool,
    Str,
    Int,
}

struct Flag {
    name: &'static str,
    short: Option<char>,
    kind: FlagKind,
    default: String,
    usage: &'static str,
    required: bool,
}

fn flag(name: &'static str, kind: FlagKind, default: &str, usage: &'static str) -> Flag {
    Flag { name, short: None, kind, default: default.into(), usage, required: false }
}

fn bool_flag(name: &'static str, usage: &'static str) -> Flag {
    flag(name, FlagKind::Bool, "false", usage)
}

fn str_flag(name: &'static str, usage: &'static str) -> Flag {
    flag(name, FlagKind::Str, "", usage)
}

fn required(mut f: Flag) -> Flag {
    f.required = true;
    f
}

fn short(mut f: Flag, c: char) -> Flag {
    f.short = Some(c);
    f
}

#[derive(Clone, Copy)]
enum Args {
    Any,
    Max(usize),
    Exact(usize),
}

struct Cmd {
    use_: &'static str,
    short: &'static str,
    flags: Vec<Flag>,
    args: Args,
    subs: Vec<Cmd>,
    runnable: bool,
}

impl Cmd {
    fn name(&self) -> &str {
        self.use_.split(' ').next().unwrap()
    }
}

fn cmd(use_: &'static str, short: &'static str, args: Args, flags: Vec<Flag>) -> Cmd {
    Cmd { use_, short, flags, args, subs: vec![], runnable: true }
}

fn group(use_: &'static str, short: &'static str, subs: Vec<Cmd>) -> Cmd {
    Cmd { use_, short, flags: vec![], args: Args::Any, subs, runnable: false }
}

fn ref_flags(upstream: bool) -> Vec<Flag> {
    let mut v = vec![str_flag("against", "target ref for base hashes (default: project.base, usually main)")];
    if upstream {
        v.push(bool_flag("upstream", "use the current branch's upstream as the target ref"));
    }
    v
}

fn plan_flags(apply: bool) -> Vec<Flag> {
    let pubkey = std::env::var("RIZOME_SIGNING_PUBKEY").unwrap_or_default();
    let mut v = vec![
        required(str_flag("db", "target name from rizome.hcl, or a postgres:// URL (required)")),
        str_flag("to", "version (profile/x.y.z) or Git ref; default: the working tree"),
        str_flag("profile", "ship only this profile's nodes (default: the target's profile, else all)"),
        str_flag("bundle", "plan from a bundle directory (offline)"),
        flag("pubkey", FlagKind::Str, &pubkey, "public key that signed the bundle"),
        bool_flag("insecure-skip-signature", "do not verify the bundle signature"),
        str_flag("allow-hazards", "approve hazards: comma-separated types, or all"),
    ];
    if apply {
        v.push(str_flag("plan", "reviewed plan JSON (from rizome plan --out); apply refuses if the live plan differs"));
        v.push(bool_flag("approve", "approve an apply to a target with require_approval"));
    } else {
        v.push(str_flag("out", "also write the plan JSON here (for apply --plan)"));
    }
    v
}

fn root() -> Cmd {
    use Args::*;
    let mut check = ref_flags(true);
    check.push(bool_flag("strict", "treat warnings as errors (pre-push hook)"));
    check.push(bool_flag("no-plan", "skip the scratch-database plan"));
    let mut pr = ref_flags(false);
    pr.push(bool_flag("post", "post it on the current PR with gh"));
    Cmd {
        use_: "rizome",
        short: "Version control for database schemas, per node",
        flags: vec![],
        args: Any,
        runnable: false,
        subs: vec![
            cmd("check", "Dependents to fix, cost, hazards, gates, conflicts", Any, check),
            cmd("change \"<intent>\"", "Write or refresh this branch's changeset", Max(1), vec![
                str_flag("feature", "feature label of the change"),
                bool_flag("update", "regenerate this branch's changesets"),
                bool_flag("verify", "only check that every changeset matches schema/"),
                str_flag("against", "target ref for base hashes"),
            ]),
            cmd("verify", "CI: changesets match, bases match, plan validates, plpgsql_check, profiles resolve", Any, ref_flags(false)),
            cmd("show <node>", "Node card: definition, hashes, edges, history", Exact(1), vec![]),
            cmd("log <node>", "Per-node history from changesets", Exact(1), vec![]),
            cmd("blame <table>", "Which changeset and feature produced each part of a table", Exact(1), vec![]),
            cmd("plan", "Plan against the live database (read-only)", Any, plan_flags(false)),
            cmd("apply", "Guarded apply: lock, drift, base, requirements, gates, execute, record", Any, plan_flags(true)),
            cmd("status [<changeset>]", "Applied version, drift, pending nodes, where a changeset is applied", Max(1), vec![required(str_flag("db", "target"))]),
            cmd("pull", "Import a database into state files, or turn its drift into file edits", Any,
                vec![required(str_flag("db", "trusted target or URL")), bool_flag("dry-run", "list files without writing")]),
            cmd("force", "Reset a dev target to a ref, ignoring drift (allow_force targets only; may drop data)", Any, vec![
                required(str_flag("db", "target name (must have allow_force = true)")),
                str_flag("ref", "Git ref or version to reset to (default: the working tree)"),
                str_flag("profile", "profile to ship"),
            ]),
            cmd("hashes", "Migration hash per node on a target (for the data app)", Any, vec![required(str_flag("db", "target"))]),
            cmd("resolve [<profile>] | --all-profiles", "Shipped and left-out nodes with reasons", Max(1), vec![bool_flag("all-profiles", "resolve every profile")]),
            group("version", "Tag versions", vec![
                cmd("create <profile> <x.y.z>", "Pin a profile's nodes to their hashes (built and checked on scratch)", Exact(2), vec![]),
            ]),
            cmd("diff <profile>/<a>..<b>", "Nodes added, changed and removed between versions", Exact(1), vec![]),
            cmd("bundle <profile>/<x.y.z>", "Package a version for offline install (signed)", Exact(1), vec![
                str_flag("out", "output directory (default: dist/)"),
                str_flag("key", "ed25519 private key (default: $RIZOME_SIGNING_KEY)"),
            ]),
            cmd("keygen [<name>]", "Create an ed25519 key pair for signing bundles", Max(1), vec![]),
            cmd("init [<dir>]", "Create rizome.hcl, folders, .gitignore, CI, hook and agent skill", Max(1), vec![
                str_flag("name", "project name (default: the directory name)"),
                flag("ci", FlagKind::Str, "none", "CI template: github, gitlab or none"),
                flag("hooks", FlagKind::Str, "none", "pre-push hook: git, lefthook or none"),
                flag("agents", FlagKind::Str, "none", "agent rules: claude,cursor,codex or none"),
            ]),
            group("hooks", "Pre-push hook", vec![
                cmd("install", "(Re)install the pre-push hook after a clone", Any, vec![flag("kind", FlagKind::Str, "git", "git or lefthook")]),
            ]),
            group("ci", "CI templates", vec![cmd("init <github|gitlab>", "Add or regenerate the CI template", Exact(1), vec![])]),
            cmd("render --format sql|hcl|mermaid-erd|mermaid-graph", "Other views of the model", Any, vec![
                flag("format", FlagKind::Str, "sql", "sql, hcl, mermaid-erd or mermaid-graph"),
                str_flag("profile", "limit to a profile"),
                short(str_flag("out", "write to a file"), 'o'),
            ]),
            cmd("pr-comment", "Markdown summary of this branch's schema change for the PR", Any, pr),
            group("scratch", "Manage the local scratch Postgres container", vec![
                cmd("stop", "Remove the scratch container", Any, vec![flag("pg", FlagKind::Int, "18", "Postgres major")]),
            ]),
        ],
    }
}

fn persistent() -> Vec<Flag> {
    vec![
        bool_flag("json", "print the result as JSON (stable error codes)"),
        short(flag("project", FlagKind::Str, ".", "project directory (holds rizome.hcl)"), 'C'),
    ]
}

/// Parsed flags and arguments of one command.
struct Parsed {
    path: Vec<String>, // command names after "rizome"
    vals: HashMap<String, String>,
    set: Vec<String>,
    args: Vec<String>,
}

impl Parsed {
    fn str(&self, name: &str) -> String {
        self.vals.get(name).cloned().unwrap_or_default()
    }

    fn bool(&self, name: &str) -> bool {
        self.vals.get(name).is_some_and(|v| v == "true")
    }

    fn arg(&self, i: usize) -> String {
        self.args.get(i).cloned().unwrap_or_default()
    }
}

enum Parse {
    Run(Parsed),
    Help(Vec<String>),
    Version,
    Err(String),
}

/// Go's strconv.ParseBool.
fn parse_bool(s: &str) -> Option<bool> {
    match s {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

fn levenshtein(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            cur.push((prev[j] + usize::from(ca != *cb)).min(prev[j + 1] + 1).min(cur[j] + 1));
        }
        prev = cur;
    }
    prev[b.len()]
}

fn unknown_command(name: &str, path: &str, c: &Cmd) -> String {
    let mut msg = format!("unknown command {name:?} for {path:?}");
    let sugg: Vec<&str> = c.subs.iter().map(|s| s.name()).chain(["help"])
        .filter(|s| levenshtein(&name.to_lowercase(), s) <= 2 || s.starts_with(&name.to_lowercase())).collect();
    if !sugg.is_empty() {
        msg += "\n\nDid you mean this?\n";
        for s in sugg {
            let _ = writeln!(msg, "\t{s}");
        }
    }
    msg
}

fn parse(root: &Cmd, args: &[String]) -> Parse {
    let pers = persistent();
    // Find the command: words that name subcommands, skipping flag values.
    let mut c = root;
    let mut path: Vec<String> = Vec::new();
    let mut rest: Vec<String> = Vec::new();
    let mut i = 0;
    let mut descending = true;
    while i < args.len() {
        let a = &args[i];
        i += 1;
        if a == "--" {
            rest.push(a.clone());
            descending = false;
            continue;
        }
        if a.starts_with('-') && a.len() > 1 {
            rest.push(a.clone());
            let takes_value = |f: &Flag| f.kind != FlagKind::Bool;
            let needs_next = if let Some(n) = a.strip_prefix("--") {
                !n.contains('=') && pers.iter().chain(&c.flags).any(|f| f.name == n && takes_value(f))
            } else {
                a.len() == 2 && pers.iter().chain(&c.flags).any(|f| f.short == a.chars().nth(1) && takes_value(f))
            };
            if needs_next && i < args.len() {
                rest.push(args[i].clone());
                i += 1;
            }
            continue;
        }
        if descending && !c.subs.is_empty() {
            if a == "help" && path.is_empty() {
                let target: Vec<String> = args[i..].iter().filter(|x| !x.starts_with('-')).cloned().collect();
                return Parse::Help(target);
            }
            match c.subs.iter().find(|s| s.name() == a) {
                Some(s) => {
                    c = s;
                    path.push(a.clone());
                    continue;
                }
                None if path.is_empty() => return Parse::Err(unknown_command(a, "rizome", root)),
                None => {}
            }
        }
        descending = false; // the first argument ends the command path
        rest.push(a.clone());
    }

    let flags: Vec<&Flag> = c.flags.iter().chain(pers.iter()).collect();
    let mut p = Parsed { path, vals: HashMap::new(), set: vec![], args: vec![] };
    for f in &flags {
        p.vals.insert(f.name.into(), f.default.clone());
    }
    let mut help = false;
    let mut version = false;
    let mut i = 0;
    let set = |p: &mut Parsed, f: &Flag, v: &str, shown: &str| -> Result<(), String> {
        let v = match f.kind {
            FlagKind::Bool => parse_bool(v).map(|b| b.to_string())
                .ok_or_else(|| format!("invalid argument {v:?} for {shown:?} flag: strconv.ParseBool: parsing {v:?}: invalid syntax"))?,
            FlagKind::Int => v.parse::<i64>().map(|n| n.to_string())
                .map_err(|_| format!("invalid argument {v:?} for {shown:?} flag: strconv.ParseInt: parsing {v:?}: invalid syntax"))?,
            FlagKind::Str => v.to_string(),
        };
        p.vals.insert(f.name.into(), v);
        p.set.push(f.name.into());
        Ok(())
    };
    while i < rest.len() {
        let a = rest[i].clone();
        i += 1;
        if a == "--" {
            p.args.extend(rest[i..].iter().cloned());
            break;
        }
        if let Some(body) = a.strip_prefix("--") {
            let (name, val) = match body.split_once('=') {
                Some((n, v)) => (n, Some(v.to_string())),
                None => (body, None),
            };
            if name == "help" {
                help = true;
                continue;
            }
            if name == "version" && p.path.is_empty() {
                version = true;
                continue;
            }
            let Some(f) = flags.iter().find(|f| f.name == name) else { return Parse::Err(format!("unknown flag: --{name}")) };
            let v = match (val, f.kind) {
                (Some(v), _) => v,
                (None, FlagKind::Bool) => "true".into(),
                (None, _) if i < rest.len() => {
                    i += 1;
                    rest[i - 1].clone()
                }
                (None, _) => return Parse::Err(format!("flag needs an argument: --{name}")),
            };
            if let Err(e) = set(&mut p, f, &v, &format!("--{name}")) {
                return Parse::Err(e);
            }
            continue;
        }
        if a.starts_with('-') && a.len() > 1 {
            let chars: Vec<char> = a[1..].chars().collect();
            let mut j = 0;
            while j < chars.len() {
                let ch = chars[j];
                j += 1;
                if ch == 'h' {
                    help = true;
                    continue;
                }
                if ch == 'v' && p.path.is_empty() {
                    version = true;
                    continue;
                }
                let Some(f) = flags.iter().find(|f| f.short == Some(ch)) else {
                    return Parse::Err(format!("unknown shorthand flag: '{ch}' in {a}"));
                };
                let v = if f.kind == FlagKind::Bool {
                    if chars.get(j) == Some(&'=') {
                        let v: String = chars[j + 1..].iter().collect();
                        j = chars.len();
                        v
                    } else {
                        "true".into()
                    }
                } else if j < chars.len() {
                    let v: String = chars[j..].iter().collect();
                    j = chars.len();
                    v.strip_prefix('=').map(str::to_string).unwrap_or(v)
                } else if i < rest.len() {
                    i += 1;
                    rest[i - 1].clone()
                } else {
                    return Parse::Err(format!("flag needs an argument: '{ch}' in -{ch}"));
                };
                if let Err(e) = set(&mut p, f, &v, &format!("-{ch}, --{}", f.name)) {
                    return Parse::Err(e);
                }
            }
            continue;
        }
        p.args.push(a);
    }
    if help {
        return Parse::Help(p.path);
    }
    if version {
        return Parse::Version;
    }
    if !c.runnable {
        return Parse::Help(p.path);
    }
    match c.args {
        Args::Max(n) if p.args.len() > n => return Parse::Err(format!("accepts at most {n} arg(s), received {}", p.args.len())),
        Args::Exact(n) if p.args.len() != n => return Parse::Err(format!("accepts {n} arg(s), received {}", p.args.len())),
        _ => {}
    }
    let missing: Vec<String> = c.flags.iter().filter(|f| f.required && !p.set.iter().any(|s| s == f.name)).map(|f| format!("{:?}", f.name)).collect();
    if !missing.is_empty() {
        return Parse::Err(format!("required flag(s) {} not set", missing.join(", ")));
    }
    Parse::Run(p)
}

// ---------------------------------------------------------------------------
// Help (cobra's default templates)

fn flag_usages(flags: &[&Flag]) -> String {
    let mut sorted: Vec<&&Flag> = flags.iter().collect();
    sorted.sort_by_key(|f| f.name);
    let mut lines = Vec::new();
    let mut maxlen = 0;
    for f in sorted {
        let mut line = match f.short {
            Some(s) => format!("  -{s}, --{}", f.name),
            None => format!("      --{}", f.name),
        };
        match f.kind {
            FlagKind::Str => line += " string",
            FlagKind::Int => line += " int",
            FlagKind::Bool => {}
        }
        maxlen = maxlen.max(line.len());
        let mut usage = f.usage.to_string();
        let zero = match f.kind {
            FlagKind::Bool => f.default == "false",
            FlagKind::Int => f.default == "0",
            FlagKind::Str => f.default.is_empty(),
        };
        if !zero {
            usage += &if f.kind == FlagKind::Str { format!(" (default {:?})", f.default) } else { format!(" (default {})", f.default) };
        }
        lines.push((line, usage));
    }
    let mut out = String::new();
    for (l, u) in lines {
        let _ = writeln!(out, "{l} {} {u}", " ".repeat(maxlen + 1 - l.len()));
    }
    out.trim_end().to_string()
}

fn help_text(root: &Cmd, path: &[String]) -> String {
    let mut c = root;
    for p in path {
        match c.subs.iter().find(|s| s.name() == p) {
            Some(s) => c = s,
            None => return format!("Unknown help topic [`{}`]\n{}", path.join(" "), usage(root, &[])),
        }
    }
    format!("{}\n\n{}", c.short, usage(c, path))
}

fn usage(c: &Cmd, path: &[String]) -> String {
    let cmd_path = std::iter::once("rizome").chain(path.iter().map(String::as_str)).collect::<Vec<_>>().join(" ");
    let help_flag = Flag { name: "help", short: Some('h'), kind: FlagKind::Bool, default: "false".into(), usage: "", required: false };
    let help_usage = format!("help for {}", c.name());
    let help_flag = Flag { usage: Box::leak(help_usage.into_boxed_str()), ..help_flag };
    let version_flag = Flag { name: "version", short: Some('v'), kind: FlagKind::Bool, default: "false".into(), usage: "version for rizome", required: false };
    let pers = persistent();
    let mut s = String::from("Usage:");
    if c.runnable {
        let mut parts: Vec<&str> = c.use_.split(' ').collect();
        parts[0] = &cmd_path;
        let line = parts.join(" ");
        let _ = write!(s, "\n  {line}");
        if !line.contains("[flags]") {
            s += " [flags]";
        }
    }
    if !c.subs.is_empty() {
        let _ = write!(s, "\n  {cmd_path} [command]");
    }
    if !c.subs.is_empty() {
        s += "\n\nAvailable Commands:";
        let mut names: Vec<(&str, &str)> = c.subs.iter().map(|x| (x.name(), x.short)).collect();
        if path.is_empty() {
            names.push(("help", "Help about any command"));
        }
        names.sort();
        let pad = names.iter().map(|n| n.0.len()).max().unwrap_or(0).max(11);
        for (n, sh) in names {
            let _ = write!(s, "\n  {n:<pad$} {sh}");
        }
    }
    let mut local: Vec<&Flag> = c.flags.iter().collect();
    if path.is_empty() {
        local.extend(pers.iter());
        local.push(&version_flag);
    }
    local.push(&help_flag);
    let _ = write!(s, "\n\nFlags:\n{}", flag_usages(&local));
    if !path.is_empty() {
        let _ = write!(s, "\n\nGlobal Flags:\n{}", flag_usages(&pers.iter().collect::<Vec<_>>()));
    }
    if !c.subs.is_empty() {
        let _ = write!(s, "\n\nUse \"{cmd_path} [command] --help\" for more information about a command.");
    }
    s + "\n"
}

// ---------------------------------------------------------------------------
// Running

struct G {
    json: bool,
    project: String,
}

impl G {
    fn out(&self, command: &str) -> Out {
        Out { json: self.json, strict: false, command: command.into(), warnings: vec![] }
    }

    /// Loads the project or prints why it cannot.
    fn open(&self, o: &Out) -> Result<Project, i32> {
        app::open(std::path::Path::new(&self.project), !self.json).map_err(|errs| o.fail(&errs))
    }
}

/// Executes rizome with args and returns the exit code.
pub fn run(args: Vec<String>) -> i32 {
    let root = root();
    let json_flag = args.iter().any(|a| a == "--json" || a == "--json=true");
    match parse(&root, &args) {
        Parse::Help(path) => {
            print!("{}", help_text(&root, &path));
            EXIT_OK
        }
        Parse::Version => {
            println!("rizome version {VERSION}");
            EXIT_OK
        }
        Parse::Err(msg) => {
            // usage errors (unknown flag, missing argument)
            let o = Out { json: json_flag, strict: false, command: "rizome".into(), warnings: vec![] };
            o.fail(&app::fail(app::CODE_BAD_INPUT, msg, "rizome --help"))
        }
        Parse::Run(p) => {
            let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime");
            rt.block_on(dispatch(p))
        }
    }
}

async fn dispatch(p: Parsed) -> i32 {
    let g = G { json: p.bool("json"), project: p.str("project") };
    match p.path.join(" ").as_str() {
        "check" => check(&g, &p).await,
        "change" => change(&g, &p).await,
        "verify" => verify(&g, &p).await,
        "show" => show(&g, &p).await,
        "log" => log(&g, &p).await,
        "blame" => blame(&g, &p).await,
        "plan" => plan(g, &p).await,
        "apply" => apply(g, &p, "apply").await,
        "force" => apply(g, &p, "force").await,
        "status" => status(&g, &p).await,
        "pull" => pull(&g, &p).await,
        "hashes" => hashes(&g, &p).await,
        "resolve" => resolve(&g, &p).await,
        "version create" => version_create(&g, &p).await,
        "diff" => diff(&g, &p).await,
        "bundle" => bundle(&g, &p).await,
        "keygen" => keygen(&g, &p),
        "init" => init(&g, &p),
        "hooks install" => hooks_install(&g, &p),
        "ci init" => ci_init(&g, &p),
        "render" => render(&g, &p).await,
        "pr-comment" => pr_comment(&g, &p).await,
        "scratch stop" => scratch_stop(&g, &p).await,
        other => unreachable!("command {other}"),
    }
}

macro_rules! open {
    ($g:expr, $o:expr) => {
        match $g.open(&$o) {
            Ok(p) => p,
            Err(code) => return code,
        }
    };
}

macro_rules! try_app {
    ($o:expr, $e:expr) => {
        match $e {
            Ok(v) => v,
            Err(errs) => return $o.fail(&errs),
        }
    };
}

fn pick_ref(p: &Project, r: String, upstream: bool) -> String {
    if upstream {
        if let Some(u) = p.repo.as_ref().map(|r| r.upstream()).filter(|u| !u.is_empty()) {
            return u;
        }
    }
    r
}

async fn check(g: &G, a: &Parsed) -> i32 {
    let mut o = g.out("check");
    o.strict = a.bool("strict");
    let p = open!(g, o);
    let opts = app::CheckOptions { reference: pick_ref(&p, a.str("against"), a.bool("upstream")), no_plan: a.bool("no-plan") };
    let r = try_app!(o, p.check(&opts).await);
    o.warnings = r.warnings.clone();
    let next = if r.changes.is_empty() { "" } else { "rizome apply --db local" };
    o.done(Some(&r), &r.errors, false, |w| print_check(w, &r), next)
}

fn print_check(w: &mut String, r: &app::CheckResult) {
    let _ = writeln!(w, "check against {} ({})", r.reference, r.base);
    if r.changes.is_empty() {
        *w += "no node changes\n";
        return;
    }
    let _ = writeln!(w, "\nchanges ({}):", r.changes.len());
    table(w, &r.changes.iter().map(|ch| vec![op_symbol(&ch.op).into(), ch.id.clone(), format!("{} -> {}", ch.base, ch.new), ch.change.clone()]).collect::<Vec<_>>());
    if !r.dependents.is_empty() {
        *w += "\ndependents recreated with the change:\n";
        table(w, &r.dependents.iter().map(|d| vec![d.node.clone(), pos(&d.pos), d.change.clone()]).collect::<Vec<_>>());
    }
    if let Some(plan) = &r.plan {
        let _ = writeln!(w, "\ncost: {}", plan.cost);
        if !plan.hazards.is_empty() {
            *w += "hazards (need --allow-hazards on apply):\n";
            for h in &plan.hazards {
                let _ = writeln!(w, "  ! {}: {}", h.typ, h.message);
            }
        }
        *w += "gates: none\n";
    }
    if !r.profiles.is_empty() {
        *w += "\nprofiles:\n";
        for pi in &r.profiles {
            if pi.nodes.is_empty() {
                let _ = writeln!(w, "  {}: unaffected", pi.profile);
            } else {
                let _ = writeln!(w, "  {}: ships {} of {} changed nodes -> next version gets them", pi.profile, pi.nodes.len(), pi.total);
            }
        }
    }
}

async fn change(g: &G, a: &Parsed) -> i32 {
    let o = g.out("change");
    let p = open!(g, o);
    let opts = app::ChangeOptions {
        intent: a.arg(0), feature: a.str("feature"), update: a.bool("update"), verify: a.bool("verify"), reference: a.str("against"),
    };
    let r = try_app!(o, p.change(&opts).await);
    let next = if opts.verify { String::new() } else { format!("git add {} && git commit", join_or(&r.written, "changes/")) };
    o.done(Some(&r), &r.errors, false, |w| {
        if opts.verify && r.errors.is_empty() {
            *w += "every changeset matches schema/\n";
        }
        for f in &r.written {
            let _ = writeln!(w, "wrote {f}");
        }
    }, &next)
}

async fn verify(g: &G, a: &Parsed) -> i32 {
    let mut o = g.out("verify");
    let p = open!(g, o);
    let r = try_app!(o, p.verify(&a.str("against")).await);
    o.warnings = r.check.warnings.clone();
    o.done(Some(&r), &r.errors, false, |w| {
        print_check(w, &r.check);
        let _ = writeln!(w, "\nplpgsql_check: {} issue(s)", r.functions.len());
        for is in &r.functions {
            let _ = writeln!(w, "  {} {} line {}: {}", is.level, is.node, is.line, is.message);
        }
        for pr in &r.profiles {
            let _ = writeln!(w, "profile {}: {} shipped, {} left out", pr.profile, pr.shipped.len(), pr.left_out.len());
        }
        if r.errors.is_empty() {
            *w += "\nverify: OK\n";
        }
    }, "")
}

async fn show(g: &G, a: &Parsed) -> i32 {
    let o = g.out("show");
    let p = open!(g, o);
    let c = try_app!(o, p.show(&a.arg(0)).await);
    o.done(Some(&c), &vec![], false, |w| {
        let _ = writeln!(w, "{}  ({})", c.id, pos(&c.pos));
        let _ = writeln!(w, "  hash       {}   interface {}", c.hash, c.iface);
        let feature: Vec<String> = if c.feature.is_empty() { vec![] } else { vec![c.feature.clone()] };
        let _ = writeln!(w, "  feature    {}", join_or(&feature, "-"));
        let _ = writeln!(w, "  uses       {}", join_or(&c.uses, "-"));
        let _ = writeln!(w, "  used by    {}", join_or(&c.used_by, "-"));
        if !c.declared.is_empty() {
            let _ = writeln!(w, "  declared   {}", join_or(&c.declared, "-"));
        }
        let _ = writeln!(w, "  changeset  {}", c.current);
        for h in &c.history {
            let _ = writeln!(w, "    {} -> {}  {}  ({})", h.base, h.new, h.change, h.changeset);
        }
        let _ = writeln!(w, "\n{}", c.sql);
    }, "")
}

async fn log(g: &G, a: &Parsed) -> i32 {
    let o = g.out("log");
    let p = open!(g, o);
    let r = try_app!(o, p.log(&a.arg(0)).await);
    o.done(Some(&r), &vec![], false, |w| {
        let _ = writeln!(w, "{} @ {} ({})", r.node, r.hash, r.current);
        table(w, &r.history.iter().map(|h| vec![h.changeset.clone(), format!("{} -> {}", h.base, h.new), h.change.clone(), h.feature.clone()]).collect::<Vec<_>>());
    }, "")
}

async fn blame(g: &G, a: &Parsed) -> i32 {
    let o = g.out("blame");
    let p = open!(g, o);
    let rows = try_app!(o, p.blame(&a.arg(0)).await);
    o.done(Some(&rows), &vec![], false, |w| {
        table(w, &rows.iter().map(|r| vec![r.node.clone(), r.hash.clone(), r.changeset.clone(), r.feature.clone()]).collect::<Vec<_>>());
    }, "")
}

fn plan_options(a: &Parsed) -> app::PlanOptions {
    let hz = a.str("allow-hazards");
    app::PlanOptions {
        desired: app::DesiredOptions { to: a.str("to"), profile: a.str("profile"), bundle: a.str("bundle"), pub_key: a.str("pubkey") },
        db: a.str("db"),
        allow_hazards: if hz.is_empty() { vec![] } else { hz.split(',').map(str::to_string).collect() },
        reviewed: a.str("plan"),
        force: false,
        approve: a.bool("approve"),
    }
}

/// Bundle handling shared by plan and apply: a bundle is a project of its own.
fn prepare(g: &mut G, o: &Out, a: &Parsed, opts: &mut app::PlanOptions) -> Result<(), i32> {
    if !opts.desired.bundle.is_empty() {
        g.project = opts.desired.bundle.clone();
        let insecure = a.bool("insecure-skip-signature");
        if opts.desired.pub_key.is_empty() && !insecure {
            return Err(o.fail(&app::fail(app::CODE_NO_KEY, "a bundle needs --pubkey to verify its signature", "pass --pubkey <vendor>.pub")));
        }
        if insecure {
            opts.desired.pub_key.clear();
        }
    }
    Ok(())
}

/// os.UserCacheDir
fn user_cache_dir() -> std::path::PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    if cfg!(target_os = "macos") && !home.is_empty() {
        return std::path::Path::new(&home).join("Library/Caches");
    }
    match std::env::var("XDG_CACHE_HOME") {
        Ok(d) if !d.is_empty() => d.into(),
        _ if !home.is_empty() => std::path::Path::new(&home).join(".cache"),
        _ => std::env::temp_dir(),
    }
}

fn bundle_cache(p: &mut Project, opts: &app::PlanOptions) {
    if !opts.desired.bundle.is_empty() {
        p.use_cache(&user_cache_dir().join("rizome").join("bundles"));
    }
}

fn print_plan(w: &mut String, r: &app::PlanResult) {
    let _ = writeln!(w, "target    {} (Postgres {})", r.target, r.major);
    let _ = writeln!(w, "current   {} snapshot {}", or_none(&r.current.version), or_none(&r.current.snapshot));
    let _ = writeln!(w, "desired   {} snapshot {}", r.desired.name, r.desired.snapshot);
    if r.drift.is_empty() {
        *w += "drift     none\n";
    } else {
        let _ = writeln!(w, "drift     {} node(s)", r.drift.len());
    }
    let ok = r.requirements.iter().filter(|q| q.ok).count();
    let _ = writeln!(w, "requires  {ok}/{} met", r.requirements.len());
    if let Some(d) = r.differs_from_reviewed {
        let _ = writeln!(w, "differs from reviewed plan? {d}");
    }
    if !r.changes.is_empty() {
        let _ = writeln!(w, "\nchanges ({}):", r.changes.len());
        table(w, &r.changes.iter().map(|ch| vec![ch.id.clone(), format!("{} -> {}", ch.base, ch.new), ch.op.clone()]).collect::<Vec<_>>());
    }
    if let Some(plan) = &r.plan {
        let _ = writeln!(w, "\ncost: {}", plan.cost);
        for h in &plan.hazards {
            let _ = writeln!(w, "  ! {}: {}", h.typ, h.message);
        }
        if plan.empty() {
            *w += "\nnothing to do\n";
        } else {
            let _ = write!(w, "\n{}", r.sql);
        }
    }
}

async fn plan(mut g: G, a: &Parsed) -> i32 {
    let o = g.out("plan");
    let mut opts = plan_options(a);
    if let Err(code) = prepare(&mut g, &o, a, &mut opts) {
        return code;
    }
    let mut p = open!(g, o);
    bundle_cache(&mut p, &opts);
    let r = try_app!(o, p.plan(opts.clone()).await);
    let out = a.str("out");
    if !out.is_empty() {
        let b = state::go_json_indent(&r).expect("plan serializes");
        if let Err(e) = std::fs::write(&out, b) {
            return o.fail(&app::fail(app::CODE_FILES, e.to_string(), ""));
        }
    }
    let mut next = format!("rizome apply --db {}", opts.db);
    if !out.is_empty() {
        next += &format!(" --plan {out}");
    }
    o.done(Some(&r), &r.errors, false, |w| print_plan(w, &r), &next)
}

async fn apply(mut g: G, a: &Parsed, name: &str) -> i32 {
    let o = g.out(name);
    let mut opts = plan_options(a);
    if name == "force" {
        opts = app::PlanOptions {
            desired: app::DesiredOptions { to: a.str("ref"), profile: a.str("profile"), ..Default::default() },
            db: a.str("db"), force: true, ..Default::default()
        };
    }
    if let Err(code) = prepare(&mut g, &o, a, &mut opts) {
        return code;
    }
    let mut p = open!(g, o);
    bundle_cache(&mut p, &opts);
    let command = format!("rizome {}", std::env::args().skip(1).collect::<Vec<_>>().join(" "));
    let db = opts.db.clone();
    let r = try_app!(o, p.apply(opts, &command).await);
    o.done(Some(&r), &r.plan.errors, false, |w| {
        print_plan(w, &r.plan);
        if r.applied {
            let _ = writeln!(w, "\napplied; {db} now records snapshot {}", r.plan.desired.snapshot);
        } else {
            *w += "\nnothing was changed\n";
        }
    }, "")
}

async fn status(g: &G, a: &Parsed) -> i32 {
    let o = g.out("status");
    let p = open!(g, o);
    let r = try_app!(o, p.status(&a.str("db"), &a.arg(0)).await);
    o.done(Some(&r), &vec![], false, |w| {
        let _ = writeln!(w, "target  {}\nversion {}  snapshot {}\nnodes   {} recorded", r.target, or_none(&r.current.version), or_none(&r.current.snapshot), r.nodes);
        let _ = writeln!(w, "drift   {} node(s)", r.drift.len());
        for d in &r.drift {
            if d.stored == "-" {
                let _ = writeln!(w, "  {} added by hand to a managed table", d.node);
                continue;
            }
            let _ = writeln!(w, "  {} stored {} live {}", d.node, d.stored, d.live);
        }
        let _ = writeln!(w, "pending {} node(s) (working tree vs target)", r.pending.len());
        for ch in &r.pending {
            let _ = writeln!(w, "  {} {} -> {}", ch.id, ch.base, ch.new);
        }
        if let Some(cs) = &r.changeset {
            let _ = writeln!(w, "changeset {} applied: {}", cs.slug, cs.applied);
            for (id, v) in &cs.nodes {
                let _ = writeln!(w, "  {id}: {v}");
            }
        }
    }, "")
}

async fn pull(g: &G, a: &Parsed) -> i32 {
    let mut o = g.out("pull");
    let p = open!(g, o);
    let (db, dry) = (a.str("db"), a.bool("dry-run"));
    let r = try_app!(o, p.pull(&db, dry).await);
    o.warnings = r.warnings.clone();
    let mut next = if r.baseline.is_empty() { r#"rizome check, then rizome change "<intent>""#.to_string() } else { "git add . && git commit -m 'Adopt schema'".to_string() };
    let mut verb = "wrote";
    if dry {
        verb = "would write";
        next = format!("rizome pull --db {db}");
    }
    o.done(Some(&r), &vec![], false, |w| {
        for f in &r.written {
            let _ = writeln!(w, "{verb} {f}");
        }
        if !r.baseline.is_empty() {
            let _ = writeln!(w, "{verb} {}", r.baseline);
        }
        let _ = writeln!(w, "{} node(s) differ from schema/", r.changed.len());
    }, &next)
}

async fn hashes(g: &G, a: &Parsed) -> i32 {
    let o = g.out("hashes");
    let p = open!(g, o);
    let rows = try_app!(o, p.hashes(&a.str("db")).await);
    o.done(Some(&rows), &vec![], false, |w| {
        table(w, &rows.iter().map(|r| vec![format!("{}@{}", r.node, r.hash), r.version.clone()]).collect::<Vec<_>>());
    }, "")
}

async fn resolve(g: &G, a: &Parsed) -> i32 {
    let mut o = g.out("resolve");
    if !a.bool("all-profiles") && a.args.is_empty() {
        return o.fail(&app::fail(app::CODE_BAD_INPUT, "name a profile or pass --all-profiles", "rizome resolve clinic-basic"));
    }
    let p = open!(g, o);
    let (rs, problems) = try_app!(o, p.resolve(&a.args).await);
    for r in &rs {
        for b in &r.behavioural {
            o.warnings.push(crate::model::Error::new("BEHAVIOURAL_LEFT_OUT", &b.node, Pos::default(),
                format!("profile {} leaves out a trigger: {}", r.profile, b.reason), "select it, or confirm the behaviour is not needed"));
        }
    }
    o.done(Some(&rs), &problems, false, |w| {
        for r in &rs {
            let _ = writeln!(w, "profile {} (revision {}): {} shipped, {} left out", r.profile, r.revision, r.shipped.len(), r.left_out.len());
            for id in &r.shipped {
                let _ = writeln!(w, "  + {id}");
            }
            for lo in &r.left_out {
                let _ = writeln!(w, "  - {}  ({})", lo.node, lo.reason);
            }
        }
    }, "")
}

async fn version_create(g: &G, a: &Parsed) -> i32 {
    let o = g.out("version create");
    let p = open!(g, o);
    let v = try_app!(o, p.create_version(&a.arg(0), &a.arg(1)).await);
    o.done(Some(&v), &vec![], false, |w| {
        let _ = writeln!(w, "wrote {}: {} nodes, snapshot {} ({})", v.file, v.nodes.len(), v.snapshot, v.verified);
    }, &format!("git add {} && git commit", v.file))
}

async fn diff(g: &G, a: &Parsed) -> i32 {
    let o = g.out("diff");
    let p = open!(g, o);
    let d = try_app!(o, p.diff_versions(&a.arg(0)).await);
    o.done(Some(&d), &vec![], false, |w| {
        let _ = writeln!(w, "{} .. {}", d.from, d.to);
        for (sym, ids) in [("+", &d.added), ("~", &d.changed), ("-", &d.removed)] {
            for id in ids {
                let _ = writeln!(w, "  {sym} {id}");
            }
        }
    }, "")
}

async fn bundle(g: &G, a: &Parsed) -> i32 {
    let o = g.out("bundle");
    let p = open!(g, o);
    let opts = app::BundleOptions { version: a.arg(0), out: a.str("out"), key: a.str("key"), rizome_version: VERSION.into() };
    let dir = try_app!(o, p.bundle(&opts).await).to_string_lossy().into_owned();
    let res = BTreeMap::from([("bundle", dir.as_str())]);
    o.done(Some(&res), &vec![], false, |w| {
        let _ = writeln!(w, "wrote {dir}");
    }, &format!("rizome plan --bundle {dir} --pubkey <key>.pub --db <customer>"))
}

fn keygen(g: &G, a: &Parsed) -> i32 {
    let o = g.out("keygen");
    let name = if a.args.is_empty() { "rizome-signing".to_string() } else { a.arg(0) };
    let (k, pubk) = try_app!(o, app::keygen(&name));
    let res = BTreeMap::from([("private", k.as_str()), ("public", pubk.as_str())]);
    o.done(Some(&res), &vec![], false, |w| {
        let _ = writeln!(w, "wrote {k} (keep secret, never commit) and {pubk} (give to customers)");
    }, "")
}

fn init(g: &G, a: &Parsed) -> i32 {
    let o = g.out("init");
    let agents = a.str("agents");
    let opts = app::InitOptions {
        dir: if a.args.is_empty() { g.project.clone() } else { a.arg(0) },
        name: a.str("name"), ci: a.str("ci"), hooks: a.str("hooks"),
        agents: if agents.is_empty() { vec![] } else { agents.split(',').map(str::to_string).collect() },
    };
    let r = try_app!(o, app::init(&opts));
    o.done(Some(&r), &vec![], false, |w| {
        for f in &r.written {
            let _ = writeln!(w, "wrote {f}");
        }
        for f in &r.skipped {
            let _ = writeln!(w, "kept  {f} (exists)");
        }
    }, "add CREATE statements under schema/, then rizome check")
}

fn hooks_install(g: &G, a: &Parsed) -> i32 {
    let o = g.out("hooks install");
    let p = open!(g, o);
    let files = try_app!(o, p.install_hooks(&a.str("kind")));
    o.done(Some(&files), &vec![], false, |w| {
        for f in &files {
            let _ = writeln!(w, "wrote {f}");
        }
    }, "")
}

fn ci_init(g: &G, a: &Parsed) -> i32 {
    let o = g.out("ci init");
    let p = open!(g, o);
    let path = try_app!(o, p.install_ci(&a.arg(0)));
    let res = BTreeMap::from([("file", path.as_str())]);
    o.done(Some(&res), &vec![], false, |w| {
        let _ = writeln!(w, "wrote {path}");
    }, "")
}

async fn render(g: &G, a: &Parsed) -> i32 {
    let o = g.out("render");
    let p = open!(g, o);
    let (format, file) = (a.str("format"), a.str("out"));
    let text = try_app!(o, p.render(&format, &a.str("profile")).await);
    if !file.is_empty() {
        if let Err(e) = std::fs::write(&file, &text) {
            return o.fail(&app::fail(app::CODE_FILES, e.to_string(), ""));
        }
    }
    let res = BTreeMap::from([("format", format.as_str()), ("text", text.as_str())]);
    o.done(Some(&res), &vec![], false, |w| {
        if file.is_empty() {
            *w += &text;
        } else {
            let _ = writeln!(w, "wrote {file}");
        }
    }, "")
}

async fn pr_comment(g: &G, a: &Parsed) -> i32 {
    let o = g.out("pr-comment");
    let p = open!(g, o);
    let md = try_app!(o, p.pr_comment(&a.str("against")).await);
    let file = p.store.write_file("pr-comment.md", md.as_bytes()).map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
    if a.bool("post") {
        let status = std::process::Command::new("gh")
            .args(["pr", "comment", "--edit-last", "--create-if-none", "--body-file", &file])
            .stdout(std::process::Stdio::from(std::io::stderr())).stderr(std::process::Stdio::inherit()).status();
        match status {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return o.fail(&app::fail(app::CODE_BAD_INPUT, "--post needs the GitHub CLI (gh)", "install gh, or post .rizome/pr-comment.md yourself"));
            }
            Err(e) => return o.fail(&app::fail(app::CODE_BAD_INPUT, format!("gh pr comment: {e}"), "")),
            Ok(s) if !s.success() => return o.fail(&app::fail(app::CODE_BAD_INPUT, format!("gh pr comment: {s}"), "")),
            Ok(_) => {}
        }
    }
    let res = BTreeMap::from([("file", file.as_str()), ("markdown", md.as_str())]);
    o.done(Some(&res), &vec![], false, |w| *w += &md, "")
}

async fn scratch_stop(g: &G, a: &Parsed) -> i32 {
    let o = g.out("scratch stop");
    let major: i32 = a.str("pg").parse().unwrap_or(18);
    if let Err(e) = postgres::stop_scratch(major).await {
        return o.fail(&app::fail(postgres::CODE_SCRATCH, e.to_string(), ""));
    }
    o.done::<()>(None, &vec![], false, |w| {
        let _ = writeln!(w, "removed rizome-scratch-{major}");
    }, "")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_string).collect()
    }

    fn err(s: &str) -> String {
        match parse(&root(), &args(s)) {
            Parse::Err(e) => e,
            _ => panic!("{s}: no error"),
        }
    }

    #[test]
    fn cobra_parsing() {
        let Parse::Run(p) = parse(&root(), &args("--json -C db plan --db=local --allow-hazards all")) else { panic!() };
        assert_eq!(p.path, vec!["plan"]);
        assert!(p.bool("json"));
        assert_eq!((p.str("project"), p.str("db"), p.str("allow-hazards")), ("db".into(), "local".into(), "all".into()));
        let Parse::Run(p) = parse(&root(), &args("version create clinic 1.0.0 -Cdb")) else { panic!() };
        assert_eq!((p.path.join(" "), p.args.clone(), p.str("project")), ("version create".into(), args("clinic 1.0.0"), "db".into()));
        assert_eq!(err("plan"), r#"required flag(s) "db" not set"#);
        assert_eq!(err("show"), "accepts 1 arg(s), received 0");
        assert_eq!(err("status a b --db x"), "accepts at most 1 arg(s), received 2");
        assert_eq!(err("check --nope"), "unknown flag: --nope");
        assert_eq!(err("check -x"), "unknown shorthand flag: 'x' in -x");
        assert_eq!(err("plan --db"), "flag needs an argument: --db");
        assert_eq!(err("scratch stop --pg x"), r#"invalid argument "x" for "--pg" flag: strconv.ParseInt: parsing "x": invalid syntax"#);
        assert!(err("chek").starts_with("unknown command \"chek\" for \"rizome\"\n\nDid you mean this?\n\tcheck\n"));
        assert!(matches!(parse(&root(), &args("")), Parse::Help(_)));
        assert!(matches!(parse(&root(), &args("--version")), Parse::Version));
        assert!(matches!(parse(&root(), &args("check -h")), Parse::Help(_)));
    }

    #[test]
    fn help_layout() {
        let h = help_text(&root(), &["render".to_string()]);
        assert!(h.starts_with("Other views of the model\n\nUsage:\n  rizome render --format sql|hcl|mermaid-erd|mermaid-graph [flags]\n\nFlags:\n"), "{h}");
        assert!(h.contains("      --format string    sql, hcl, mermaid-erd or mermaid-graph (default \"sql\")\n"), "{h}");
        assert!(h.contains("  -o, --out string       write to a file\n"), "{h}");
        assert!(h.contains("\n\nGlobal Flags:\n      --json             print the result as JSON (stable error codes)\n"), "{h}");
    }
}
