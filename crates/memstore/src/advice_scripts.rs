//! Scripts advice learns: runnable code that agents' right runs proved, keyed by the API subroutine it performs
//! (the API functions it calls, in their order), so a task with another goal on the same API is served it too.
//! On where a scope's `advice_scripts` setting says so (its team's, else its org's); off by default.
//!
//! **Learning** (each learn of a space, [`learn`]). From each right run's transcript, the code it ran: a fenced code
//! block in an agent's turn (```` ```python ````, ```` ```py ```` or a bare fence) with what came back after it, or a
//! tool call's input (`  tool <name>: <code or JSON with a code field>`) with its result lines (`    -> …`). A block
//! counts when it calls the API (dotted calls such as `apis.music.login(…)`, not the language's own modules), ran
//! without error (no traceback, no `…Error:` line in what came back), and the run went on to use it: a later block
//! reads a name it assigned, or a value it printed. Blocks calling the same API functions in the same order are one
//! subroutine; it is kept as a script once it ran cleanly in at least three runs of different tasks (the evidence an
//! agent's own successful runs give, and no fewer: one or two runs are a candidate, not advice), from as many people
//! as the space's notes need ([`crate::sessions::learn_people_bar`]; one where every run is an eval's training run).
//! Its body is one run's block written as a function: the literals that differ between the runs, and those a block
//! seen once passes the API, become its parameters, as do names it reads that an earlier block set; it returns what
//! the block's last API call assigned. Scripts are stored per space in the scope's `advice_scripts` table, citing the
//! transcripts they rest on, so a forget or an offboarding of any of them deletes the script
//! ([`crate::scripts`](memstore_core::scripts)).
//!
//! **Freshness.** A run after a script's last proving run that called one of its functions and was told it doesn't
//! exist (no such API, no attribute, not found) marks the script stale: it is kept, with a `Freshness` line saying
//! why, and served to no one. A step whose own text shows the same is served none of the scripts calling it.
//!
//! **Serving** ([`served`]). A session's task or step (`get_advice`, `start_session`, `POST /advice`) that names one
//! of a script's APIs (`music`, `file system` for `file_system`) or calls one of its functions is served the
//! matching scripts after the advice, at most [`SERVED`], compactly (what it does, what it returns, its evidence, the
//! function), within [`BUDGET`] characters and the caller's cap, each once per session.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Mutex;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{Principal, Scope, Session, Store};

/// What a transcript holds where a value was masked as a credential (`crate::hook::redact`).
const REDACTED: &str = "[redacted]";
/// Distinct runs, and distinct tasks, a script must have run cleanly in.
pub const MIN_RUNS: usize = 3;
/// Scripts served at once.
pub const SERVED: usize = 3;
/// The most characters the served scripts take.
pub const BUDGET: usize = 3_000;
/// Rewarded runs a learn reads the transcripts of, newest first.
const RUNS_READ: usize = 600;
/// Code steps of one run read, at most.
const STEPS_READ: usize = 200;
/// Most of one block's code kept, and of what came back after it read.
const CODE_MAX: usize = 4_000;
const OUTPUT_MAX: usize = 4_000;
/// Scripts kept per space: the best evidenced.
const KEPT: usize = 200;
/// Calls a subroutine is keyed by, at most.
const KEY_CALLS: usize = 12;
/// A card's kind: how runs called one function, and what it gave.
pub const CARD: &str = "card";
/// Cards served at once, at most, and the characters they take, at most.
pub const CARDS_SERVED: usize = 15;
pub const CARDS_BUDGET: usize = 1_500;
/// Argument names and result keys a card shows, at most.
const CARD_ARGS: usize = 8;
const CARD_KEYS: usize = 8;
/// Single-call blocks read as one block at most (a subroutine run a call at a time).
const JOINED: usize = 3;

/// Whether `scope` learns and serves scripts.
pub async fn on(store: &Store, scope: &Scope) -> bool {
    crate::people::directory::Directory::load(store)
        .await
        .is_ok_and(|d| d.advises_scripts(scope))
}

/// A rewarded run as a script is learned from it ([`learn`]).
pub(crate) struct Proof {
    pub id: String,
    pub task: String,
    /// Who asked it, as an ACL entry names them.
    pub asker: String,
    pub right: bool,
    /// Whether it is an eval's training run.
    pub train: bool,
    /// When it was logged (µs).
    pub at: i64,
    /// Its transcript's episode, and the span of it the run took (a request of a session graded request by request).
    pub episode: String,
    pub span: Option<(usize, usize)>,
}

/// A learned script, as stored (the row's body) and served.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Script {
    pub id: String,
    /// Empty for a script; [`CARD`] for a function's card (`name` the function, `params` its argument names,
    /// `returns` its result's keys, no `code`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    pub name: String,
    /// The APIs it calls (`music` for `apis.music.login`), in order.
    pub apis: Vec<String>,
    /// The functions it calls, in order: what it is keyed by.
    pub functions: Vec<String>,
    pub params: Vec<String>,
    /// What it returns.
    pub returns: String,
    /// The function, ready to run.
    pub code: String,
    /// The runs it ran cleanly in.
    pub runs: usize,
    pub tasks: usize,
    pub people: usize,
    /// A few of the tasks it served, shortened.
    pub examples: Vec<String>,
    /// When its newest proving run was logged (µs).
    pub last_proved: i64,
    /// Why it is no longer served, when a later run found one of its functions gone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale: Option<String>,
}

impl Script {
    /// Its Freshness line.
    fn freshness(&self) -> String {
        match &self.stale {
            Some(why) => format!("Freshness: withheld: {why}"),
            None => format!(
                "Freshness: last proved {}; no later run found its functions gone",
                day(self.last_proved)
            ),
        }
    }
}

fn day(micros: i64) -> String {
    chrono::DateTime::from_timestamp_micros(micros)
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------------------------
// Code as tokens.

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Name,
    Str,
    Num,
    Op,
    Comment,
}

#[derive(Clone, Debug)]
struct Tok {
    kind: Kind,
    at: usize,
    to: usize,
}

/// Python-ish tokens of `code`, with byte spans: names, strings (any quotes, prefixed or triple), numbers, operators
/// (two-character ones whole), comments. Whitespace is skipped.
fn tokens(code: &str) -> Vec<Tok> {
    let b = code.as_bytes();
    let mut out = vec![];
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'#' {
            let to = code[i..].find('\n').map_or(b.len(), |n| i + n);
            out.push(Tok {
                kind: Kind::Comment,
                at: i,
                to,
            });
            i = to;
            continue;
        }
        // A string, with any prefix (f, r, b, u).
        let mut q = i;
        while q < b.len()
            && q - i < 2
            && matches!(b[q].to_ascii_lowercase(), b'f' | b'r' | b'b' | b'u')
        {
            q += 1;
        }
        if q < b.len() && (b[q] == b'"' || b[q] == b'\'') {
            let quote = b[q];
            let triple = q + 2 < b.len() && b[q + 1] == quote && b[q + 2] == quote;
            let mut j = if triple { q + 3 } else { q + 1 };
            loop {
                if j >= b.len() {
                    break;
                }
                if b[j] == b'\\' {
                    j += 2;
                    continue;
                }
                if triple {
                    if j + 2 < b.len() && b[j] == quote && b[j + 1] == quote && b[j + 2] == quote {
                        j += 3;
                        break;
                    }
                } else if b[j] == quote || b[j] == b'\n' {
                    j += 1;
                    break;
                }
                j += 1;
            }
            let to = j.min(b.len());
            out.push(Tok {
                kind: Kind::Str,
                at: i,
                to,
            });
            i = to;
            continue;
        }
        if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 {
            let mut j = i;
            while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_' || b[j] >= 0x80) {
                j += 1;
            }
            out.push(Tok {
                kind: Kind::Name,
                at: i,
                to: j,
            });
            i = j;
            continue;
        }
        if c.is_ascii_digit() {
            let mut j = i;
            while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'.' || b[j] == b'_') {
                j += 1;
            }
            out.push(Tok {
                kind: Kind::Num,
                at: i,
                to: j,
            });
            i = j;
            continue;
        }
        let two = code.get(i..i + 2).unwrap_or("");
        let len = if matches!(
            two,
            "==" | "!=" | "<=" | ">=" | "->" | "+=" | "-=" | "*=" | "/=" | "**" | "//" | ":="
        ) {
            2
        } else {
            1
        };
        // Never split a character.
        let mut to = i + len;
        while to < b.len() && !code.is_char_boundary(to) {
            to += 1;
        }
        out.push(Tok {
            kind: Kind::Op,
            at: i,
            to,
        });
        i = to;
    }
    out
}

/// The language's own modules and a script's usual helpers: a dotted call on one of them is no API call.
const NOT_APIS: [&str; 30] = [
    "json",
    "re",
    "os",
    "sys",
    "math",
    "time",
    "datetime",
    "random",
    "itertools",
    "collections",
    "functools",
    "string",
    "self",
    "str",
    "list",
    "dict",
    "set",
    "pd",
    "np",
    "pandas",
    "numpy",
    "requests",
    "subprocess",
    "pathlib",
    "logging",
    "typing",
    "copy",
    "operator",
    "urllib",
    "asyncio",
];
/// Methods of a value, never an API's function.
const METHODS: [&str; 28] = [
    "append",
    "extend",
    "get",
    "items",
    "keys",
    "values",
    "split",
    "join",
    "strip",
    "lower",
    "upper",
    "format",
    "replace",
    "startswith",
    "endswith",
    "pop",
    "update",
    "sort",
    "copy",
    "count",
    "index",
    "insert",
    "remove",
    "find",
    "isoformat",
    "strftime",
    "add",
    "setdefault",
];
const KEYWORDS: [&str; 35] = [
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
    "with", "yield",
];
const BUILTINS: [&str; 40] = [
    "print",
    "len",
    "range",
    "enumerate",
    "zip",
    "list",
    "dict",
    "set",
    "tuple",
    "str",
    "int",
    "float",
    "bool",
    "sorted",
    "reversed",
    "min",
    "max",
    "sum",
    "any",
    "all",
    "map",
    "filter",
    "isinstance",
    "type",
    "open",
    "abs",
    "round",
    "repr",
    "next",
    "iter",
    "hasattr",
    "getattr",
    "Exception",
    "ValueError",
    "KeyError",
    "TypeError",
    "object",
    "input",
    "id",
    "format",
];

/// A block of code read: its tokens, the API calls it makes (each a dotted path and the token where its `(` is), the
/// names it assigns, and the names it reads that it never assigns.
struct Read<'a> {
    code: &'a str,
    toks: Vec<Tok>,
    /// (path, index of its open paren in `toks`).
    calls: Vec<(String, usize)>,
    assigned: Vec<String>,
    free: Vec<String>,
    /// The name each API call's result is assigned to, if any, by call index.
    assigned_from: Vec<Option<String>>,
    /// Names a statement at the block's own level assigns (not one inside a loop or a branch).
    top_level: Vec<String>,
    /// Names a `for` binds: one item at a time, never what a block is for.
    loop_vars: Vec<String>,
    /// Names assigned an empty collection (`[]`, `{}`, `set()`), which the block then fills.
    collections: Vec<String>,
}

impl<'a> Read<'a> {
    fn text(&self, t: &Tok) -> &'a str {
        &self.code[t.at..t.to]
    }
}

fn read(code: &str) -> Read<'_> {
    let toks: Vec<Tok> = tokens(code);
    let text = |t: &Tok| &code[t.at..t.to];
    let n = toks.len();
    let is_op = |i: usize, s: &str| i < n && toks[i].kind == Kind::Op && text(&toks[i]) == s;
    let is_name = |i: usize| i < n && toks[i].kind == Kind::Name;
    // Names it assigns: `x = …`, `x, y = …`, `x += …`, `for x in`, `as x`, `def x`, `import x`.
    let mut assigned: Vec<String> = vec![];
    let (mut top_level, mut loop_vars, mut collections): (Vec<String>, Vec<String>, Vec<String>) =
        (vec![], vec![], vec![]);
    let push = |v: &mut Vec<String>, s: &str| {
        if !v.iter().any(|x| x == s) {
            v.push(s.to_string());
        }
    };
    let mut depth = 0i32;
    let mut line_start = true;
    let mut i = 0;
    while i < n {
        let t = &toks[i];
        let s = text(t);
        if t.kind == Kind::Op && matches!(s, "(" | "[" | "{") {
            depth += 1;
        } else if t.kind == Kind::Op && matches!(s, ")" | "]" | "}") {
            depth -= 1;
        }
        if t.kind == Kind::Name {
            if line_start && depth == 0 {
                // A statement starting with names separated by commas, then `=` (or an augmented one).
                let mut j = i;
                let mut names = vec![];
                while is_name(j) && !KEYWORDS.contains(&text(&toks[j])) {
                    names.push(text(&toks[j]));
                    if is_op(j + 1, ",") {
                        j += 2;
                    } else {
                        j += 1;
                        break;
                    }
                }
                if !names.is_empty()
                    && (is_op(j, "=")
                        || is_op(j, "+=")
                        || is_op(j, "-=")
                        || is_op(j, "*=")
                        || is_op(j, "/="))
                {
                    // At the block's own level: nothing before it on its line.
                    let column = t.at - code[..t.at].rfind('\n').map_or(0, |n| n + 1);
                    let empty = (is_op(j + 1, "[") && is_op(j + 2, "]"))
                        || (is_op(j + 1, "{") && is_op(j + 2, "}"))
                        || (is_name(j + 1)
                            && matches!(text(&toks[j + 1]), "set" | "list" | "dict")
                            && is_op(j + 2, "(")
                            && is_op(j + 3, ")"));
                    for nm in names {
                        push(&mut assigned, nm);
                        if column == 0 {
                            push(&mut top_level, nm);
                            if empty && is_op(j, "=") {
                                push(&mut collections, nm);
                            }
                        }
                    }
                }
            }
            if matches!(s, "for" | "as" | "def" | "import" | "class") {
                let mut j = i + 1;
                while is_name(j) && text(&toks[j]) != "in" {
                    push(&mut assigned, text(&toks[j]));
                    if s == "for" {
                        push(&mut loop_vars, text(&toks[j]));
                    }
                    if is_op(j + 1, ",") {
                        j += 2;
                    } else {
                        break;
                    }
                }
            }
            if is_op(i + 1, ":=") {
                push(&mut assigned, s);
            }
        }
        // A new statement starts after a newline outside brackets, or after `:`/`;` at depth 0.
        line_start = false;
        if depth == 0 && t.kind == Kind::Op && matches!(s, ":" | ";") {
            line_start = true;
        }
        if depth == 0 && i + 1 < n && code[t.to..toks[i + 1].at].contains('\n') {
            line_start = true;
        }
        i += 1;
    }
    // Calls: a dotted path followed by `(`.
    let mut calls = vec![];
    let mut assigned_from = vec![];
    let mut i = 0;
    while i < n {
        if is_name(i) && !(i > 0 && is_op(i - 1, ".")) {
            let mut j = i;
            let mut parts = vec![text(&toks[i])];
            while is_op(j + 1, ".") && is_name(j + 2) {
                parts.push(text(&toks[j + 2]));
                j += 2;
            }
            if parts.len() >= 2 && is_op(j + 1, "(") {
                let root = parts[0];
                let last = *parts.last().unwrap();
                let api = !NOT_APIS.contains(&root)
                    && !METHODS.contains(&last)
                    && !assigned.iter().any(|a| a == root)
                    && !KEYWORDS.contains(&root);
                if api {
                    calls.push((parts.join("."), j + 1));
                    // Assigned to: `x = <path>(` (what comes just before the path at the start of its statement).
                    let to = if i >= 2 && is_op(i - 1, "=") && is_name(i - 2) {
                        Some(text(&toks[i - 2]).to_string())
                    } else {
                        None
                    };
                    assigned_from.push(to);
                }
            }
            i = j + 1;
            continue;
        }
        i += 1;
    }
    // Names read and never assigned: not after a `.`, not a keyword argument's name, not a keyword or builtin, not
    // an API path's root.
    let roots: BTreeSet<&str> = calls
        .iter()
        .filter_map(|(p, _)| p.split('.').next())
        .collect();
    let mut free = vec![];
    let mut depth = 0i32;
    for (i, t) in toks.iter().enumerate() {
        let s = text(t);
        if t.kind == Kind::Op && matches!(s, "(" | "[" | "{") {
            depth += 1;
        } else if t.kind == Kind::Op && matches!(s, ")" | "]" | "}") {
            depth -= 1;
        }
        if t.kind != Kind::Name
            || (i > 0 && is_op(i - 1, "."))
            || (depth > 0 && is_op(i + 1, "="))
            || KEYWORDS.contains(&s)
            || BUILTINS.contains(&s)
            || roots.contains(s)
            || assigned.iter().any(|a| a == s)
        {
            continue;
        }
        push(&mut free, s);
    }
    Read {
        code,
        toks,
        calls,
        assigned,
        free,
        assigned_from,
        top_level,
        loop_vars,
        collections,
    }
}

/// `code` up to the end of the last statement at its own level that calls one of `key`'s functions: what follows
/// (one task's filter, what it printed) is that run's, not the subroutine's.
fn through_last_call(code: &str, key: &[String]) -> String {
    let r = read(code);
    let n = r.toks.len();
    // Where each statement at the block's own level starts: a token first on its line, at its start, outside
    // brackets, that doesn't continue the statement before (`else`, `elif`, `except`, `finally`).
    let mut starts = vec![];
    let mut depth = 0i32;
    for (i, t) in r.toks.iter().enumerate() {
        let s = r.text(t);
        let line_start = code[..t.at].rfind('\n').map_or(0, |p| p + 1);
        if depth == 0
            && t.at == line_start
            && t.kind != Kind::Comment
            && !matches!(s, "else" | "elif" | "except" | "finally")
        {
            starts.push(i);
        }
        if t.kind == Kind::Op && matches!(s, "(" | "[" | "{") {
            depth += 1;
        } else if t.kind == Kind::Op && matches!(s, ")" | "]" | "}") {
            depth -= 1;
        }
    }
    let Some(last) = r
        .calls
        .iter()
        .filter(|(p, _)| key.contains(p))
        .map(|(_, open)| *open)
        .max()
    else {
        return code.to_string();
    };
    match starts.iter().find(|&&s| s > last) {
        Some(&next) if next < n => code[..r.toks[next].at].trim_end().to_string(),
        _ => code.to_string(),
    }
}

/// The names `r` sets to a number at its own level and passes into one of its API calls: page indexes and the like.
fn cursors(r: &Read) -> Vec<String> {
    let toks = &r.toks;
    let mut numbered = vec![];
    for i in 0..toks.len().saturating_sub(2) {
        let line_start = r.code[..toks[i].at].rfind('\n').map_or(0, |p| p + 1);
        if toks[i].at == line_start
            && toks[i].kind == Kind::Name
            && toks[i + 1].kind == Kind::Op
            && r.text(&toks[i + 1]) == "="
            && toks[i + 2].kind == Kind::Num
        {
            numbered.push(r.text(&toks[i]).to_string());
        }
    }
    let mut out = vec![];
    for (_, open) in &r.calls {
        let mut depth = 0i32;
        for t in &toks[*open..] {
            let s = r.text(t);
            if t.kind == Kind::Op && matches!(s, "(" | "[" | "{") {
                depth += 1;
            } else if t.kind == Kind::Op && matches!(s, ")" | "]" | "}") {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            } else if t.kind == Kind::Name
                && numbered.iter().any(|n| n == s)
                && !out.iter().any(|o| o == s)
            {
                out.push(s.to_string());
            }
        }
    }
    out
}

/// Whether `code`'s brackets close as they open: a body that doesn't is no script.
fn balanced(code: &str) -> bool {
    let r = read(code);
    let mut stack = vec![];
    for t in r.toks.iter().filter(|t| t.kind == Kind::Op) {
        match r.text(t) {
            "(" => stack.push(')'),
            "[" => stack.push(']'),
            "{" => stack.push('}'),
            c @ (")" | "]" | "}") if stack.pop() != c.chars().next() => return false,
            _ => {}
        }
    }
    stack.is_empty()
}

/// What a served script may never name: modules and builtins that run a process, read or write files, open a
/// connection, load or run code, or reach the interpreter's internals. Checked with [`allowed`]'s other rules.
const REACHES_OUT: [&str; 44] = [
    "os",
    "sys",
    "subprocess",
    "shutil",
    "socket",
    "ssl",
    "requests",
    "urllib",
    "urllib3",
    "http",
    "httpx",
    "aiohttp",
    "ftplib",
    "smtplib",
    "telnetlib",
    "paramiko",
    "pathlib",
    "io",
    "tempfile",
    "glob",
    "fileinput",
    "multiprocessing",
    "threading",
    "signal",
    "ctypes",
    "builtins",
    "importlib",
    "pickle",
    "marshal",
    "shelve",
    "open",
    "eval",
    "exec",
    "compile",
    "globals",
    "locals",
    "vars",
    "getattr",
    "setattr",
    "delattr",
    "input",
    "breakpoint",
    "memoryview",
    "type",
];
/// Whether a block may become a script: it imports nothing; it names nothing of [`REACHES_OUT`] and nothing
/// private (`_x`, `__x__`), as a name or an attribute, and no name outside ASCII; every name it calls bare is a
/// builtin of [`BUILTINS`] or one it defines or was handed; and the expressions inside its f-strings hold to the
/// same. A token check that fails closed, not a sandbox: a served script is advice the agent runs in its own
/// environment, as it runs its own code.
fn allowed(r: &Read) -> bool {
    let n = r.toks.len();
    let text = |i: usize| r.text(&r.toks[i]);
    let op_at = |i: usize, s: &str| i < n && r.toks[i].kind == Kind::Op && text(i) == s;
    for i in 0..n {
        let w = text(i);
        match r.toks[i].kind {
            // An f-string's expressions are code too: read and held to the same rules.
            Kind::Str => {
                let head = w.find(['"', '\'']).unwrap_or(0);
                if w[..head].to_ascii_lowercase().contains('f')
                    && !allowed(&read(&braced(&w[head..])))
                {
                    return false;
                }
                continue;
            }
            Kind::Name => {}
            _ => continue,
        }
        let after_dot = i > 0 && op_at(i - 1, ".");
        // Anywhere, attributes too (`x.__class__`, `re.compile`): an import, a private name, one that reaches out,
        // or one a lookalike character could make another.
        if matches!(w, "import" | "from")
            || w.starts_with('_')
            || REACHES_OUT.contains(&w)
            || !w.is_ascii()
        {
            return false;
        }
        // A bare call: a builtin, or something the block defines (or a value an earlier block set, read here).
        if !after_dot
            && op_at(i + 1, "(")
            && !BUILTINS.contains(&w)
            && !KEYWORDS.contains(&w)
            && !r.assigned.iter().any(|a| a == w)
        {
            return false;
        }
    }
    true
}

/// What an f-string's braces hold, each on a line of its own: its expressions (`{{` is a brace, not one).
fn braced(text: &str) -> String {
    let mut out = String::new();
    let mut depth = 0usize;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' if depth == 0 && chars.peek() == Some(&'{') => {
                chars.next();
            }
            '{' => {
                if depth > 0 {
                    out.push(c);
                }
                depth += 1;
            }
            '}' if depth > 0 => {
                depth -= 1;
                out.push(if depth == 0 { '\n' } else { c });
            }
            _ if depth > 0 => out.push(c),
            _ => {}
        }
    }
    out
}

/// Whether a call reads the API's documentation (`apis.api_docs.show_api_doc`, `client.help`) rather than doing
/// anything: how an agent finds its way, not a step of a subroutine.
fn reads_docs(path: &str) -> bool {
    path.split('.').skip(1).any(|seg| {
        let seg = seg.to_ascii_lowercase();
        seg == "help"
            || seg
                .split('_')
                .any(|w| matches!(w, "doc" | "docs" | "documentation"))
    })
}

/// A subroutine's key: its calls in order (reading the docs aside), a call repeated at once counted once.
fn key_of(r: &Read) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for (p, _) in r.calls.iter().filter(|(p, _)| !reads_docs(p)) {
        if out.last() != Some(p) {
            out.push(p.clone());
        }
    }
    out.truncate(KEY_CALLS);
    out
}

/// The API of a call path: the segment before its function (`music` for `apis.music.login`).
fn api_of(path: &str) -> String {
    let parts: Vec<&str> = path.split('.').collect();
    parts[parts.len().saturating_sub(2)].to_string()
}

/// The code's shape: every token but comments, literals as one placeholder.
fn skeleton(r: &Read) -> String {
    r.toks
        .iter()
        .filter(|t| t.kind != Kind::Comment)
        .map(|t| match t.kind {
            Kind::Str | Kind::Num => "\u{1}",
            _ => r.text(t),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------------------------------------------------------
// Transcripts as steps.

/// One step of a run: code it ran, and what came back.
#[derive(Clone, Debug)]
struct Step {
    code: String,
    output: String,
}

/// The code steps of a transcript (or its span): fenced blocks in agent turns, with what came after each until the
/// next block, and tool calls with their result lines.
fn steps(text: &str) -> Vec<Step> {
    let mut out = vec![];
    // Fenced blocks.
    let mut rest = text;
    let mut fences: Vec<(usize, usize, String)> = vec![];
    let mut base = 0;
    while let Some(open) = rest.find("```") {
        let after = &rest[open + 3..];
        let Some(nl) = after.find('\n') else { break };
        let lang = after[..nl].trim().to_lowercase();
        let body_at = open + 3 + nl + 1;
        let Some(close) = rest[body_at..].find("```") else {
            break;
        };
        let code = &rest[body_at..body_at + close];
        let end = body_at + close + 3;
        // A bare fence right after a line naming what came back (`Output:`, `Result:`) holds that, not code.
        let label = rest[..open]
            .trim_end()
            .rsplit('\n')
            .next()
            .unwrap_or("")
            .to_lowercase();
        let shows_output = label.ends_with(':')
            && ["output", "result", "returned", "observation"]
                .iter()
                .any(|w| label.contains(w));
        if (lang.is_empty() && !shows_output)
            || matches!(lang.as_str(), "python" | "py" | "python3" | "ipython")
        {
            fences.push((base + open, base + end, code.to_string()));
        }
        base += end;
        rest = &rest[end..];
    }
    for (k, (_, end, code)) in fences.iter().enumerate() {
        let next = fences.get(k + 1).map_or(text.len(), |f| f.0);
        let output = cut(&text[*end..next], OUTPUT_MAX).to_string();
        out.push(Step {
            code: cut(code, CODE_MAX).to_string(),
            output,
        });
    }
    // Tool calls.
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let Some(call) = lines[i].strip_prefix("  tool ") else {
            i += 1;
            continue;
        };
        let input = call.split_once(": ").map_or("", |(_, r)| r);
        let code = tool_code(input);
        let mut output = String::new();
        let mut j = i + 1;
        while j < lines.len() {
            let l = lines[j];
            if let Some(r) = l.strip_prefix("    -> ") {
                output.push_str(r);
                output.push('\n');
            } else if l.starts_with("      ") && !output.is_empty() {
                output.push_str(l.trim());
                output.push('\n');
            } else {
                break;
            }
            j += 1;
        }
        if let Some(code) = code {
            out.push(Step {
                code: cut(&code, CODE_MAX).to_string(),
                output: cut(&output, OUTPUT_MAX).to_string(),
            });
        }
        i = j.max(i + 1);
    }
    out
}

/// The code a tool call's input holds: a JSON object's `code` (or `source`, `script`, `command`), else the input.
fn tool_code(input: &str) -> Option<String> {
    let input = input.trim();
    if input.is_empty() {
        return None;
    }
    if input.starts_with('{')
        && let Ok(v) = serde_json::from_str::<Value>(input)
    {
        return ["code", "source", "script", "command", "input"]
            .iter()
            .find_map(|k| v[*k].as_str().map(String::from));
    }
    Some(input.replace("\\n", "\n"))
}

fn cut(text: &str, max: usize) -> &str {
    match text.char_indices().nth(max) {
        Some((i, _)) => &text[..i],
        None => text,
    }
}

/// Whether what came back says the code failed.
fn failed(output: &str) -> bool {
    output.contains("Traceback (most recent call last)")
        || output.lines().any(|l| {
            let l = l.trim_start_matches(['-', '>', ' ', '|']);
            let head = l.split(':').next().unwrap_or("");
            l.contains(':')
                && !head.contains(' ')
                && (head.ends_with("Error") || head.ends_with("Exception"))
        })
        || output.contains("Execution failed")
}

/// What a response says, when it says `function` doesn't exist (no such API, no attribute, not found).
fn gone_in(output: &str, function: &str) -> Option<String> {
    let name = function.rsplit('.').next().unwrap_or(function);
    output
        .lines()
        .find(|l| {
            let low = l.to_lowercase();
            l.contains(name)
                && [
                    "no api named",
                    "no such api",
                    "unknown api",
                    "has no attribute",
                    "not found",
                    "does not exist",
                    "unknown function",
                    "no function named",
                ]
                .iter()
                .any(|m| low.contains(m))
        })
        .map(|l| cut(l.trim(), 200).to_string())
}

// ---------------------------------------------------------------------------------------------------------------
// Learning.

/// One clean, used block of one run.
struct Instance<'a> {
    proof: &'a Proof,
    code: String,
    /// The names it assigned that the run's later blocks read: what the subroutine is for.
    used: Vec<String>,
}

/// Learn the scripts of a space (`owner`'s, or the team's for none) of `scope` from `proofs`, and store them. A team's
/// need runs from `min_people` people unless `eval` and every run is a training run. How many it keeps, served or
/// not.
pub(crate) async fn learn(
    store: &Store,
    scope: &Scope,
    owner: Option<&str>,
    mut proofs: Vec<Proof>,
    min_people: usize,
    eval: bool,
) -> Result<usize> {
    proofs.sort_by_key(|p| std::cmp::Reverse(p.at));
    proofs.truncate(RUNS_READ);
    let ids: Vec<String> = proofs
        .iter()
        .map(|p| p.episode.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let bodies = crate::sessions::bodies(store, scope, ids).await?;
    let mut by_run: Vec<(Proof, Vec<Step>)> = vec![];
    for p in proofs {
        let Some(b) = bodies.get(&p.episode) else {
            continue;
        };
        let body = String::from_utf8_lossy(b);
        let text = match p.span {
            Some((at, to)) => body.get(at..to).unwrap_or("").to_string(),
            None => body
                .split_once("\nTrace:\n")
                .map_or(body.as_ref(), |(_, t)| t)
                .to_string(),
        };
        let mut steps = steps(&text);
        steps.truncate(STEPS_READ);
        by_run.push((p, steps));
    }
    // Reading the code is all computation: off the server's async threads.
    let scripts = tokio::task::spawn_blocking(move || {
        let mut all = scripts_from(&by_run, min_people, eval);
        all.extend(cards_from(&by_run, min_people, eval));
        all
    })
    .await?;
    let mut rows = vec![];
    for (s, episodes) in &scripts {
        rows.push(memstore_core::scripts::ScriptRow {
            script_id: s.id.clone(),
            owner: owner.unwrap_or_default().to_string(),
            generation: 0,
            episodes: episodes.clone(),
            body: serde_json::to_string(s)?,
        });
    }
    // Written only when it changed, so a learn that found the same scripts adds no rows.
    rows.sort_by(|a, b| a.script_id.cmp(&b.script_id));
    let before = store.scripts(scope, owner.unwrap_or_default()).await?;
    let same = before.len() == rows.len()
        && before.iter().zip(&rows).all(|(a, b)| {
            a.script_id == b.script_id && a.body == b.body && a.episodes == b.episodes
        });
    if !same {
        store
            .write_scripts(scope, owner.unwrap_or_default(), &rows)
            .await?;
    }
    Ok(rows.len())
}

/// The scripts `runs` prove (each with the episodes it rests on), best evidenced first.
fn scripts_from(
    runs: &[(Proof, Vec<Step>)],
    min_people: usize,
    eval: bool,
) -> Vec<(Script, Vec<String>)> {
    let mut groups: BTreeMap<Vec<String>, Vec<Instance>> = BTreeMap::new();
    for (p, steps) in runs.iter().filter(|(p, _)| p.right) {
        let reads: Vec<Read> = steps.iter().map(|s| read(&s.code)).collect();
        let mut seen: BTreeSet<Vec<String>> = BTreeSet::new();
        for (k, (s, r)) in steps.iter().zip(&reads).enumerate() {
            let key = key_of(r);
            if key.is_empty() || failed(&s.output) || seen.contains(&key) || !allowed(r) {
                continue;
            }
            // Worth a script: two calls or more, or one called in a loop (paging through results).
            let looped = r
                .toks
                .iter()
                .any(|t| t.kind == Kind::Name && matches!(r.text(t), "for" | "while"));
            if key.len() < 2 && !looped {
                continue;
            }
            // Used: a later block reads a name it assigned, or a value it printed.
            let later = &reads[k + 1..];
            let used: Vec<String> = r
                .assigned
                .iter()
                .filter(|a| {
                    later.iter().any(|l| {
                        l.toks
                            .iter()
                            .any(|t| t.kind == Kind::Name && l.text(t) == a.as_str())
                    })
                })
                .cloned()
                .collect();
            let names_read = !used.is_empty();
            let printed_used = values_in(&s.output)
                .iter()
                .any(|v| steps[k + 1..].iter().any(|l| l.code.contains(v.as_str())));
            if !names_read && !printed_used {
                continue;
            }
            seen.insert(key.clone());
            groups.entry(key).or_default().push(Instance {
                proof: p,
                code: s.code.clone(),
                used,
            });
        }
        // A subroutine run a call at a time (look up a password, then sign in with it): consecutive clean blocks
        // of one call each, read as one block. A block calling no API (reading docs, printing) doesn't break the
        // run of them; a failed block or one calling more does. Read from where each run of them starts, [`JOINED`] at most.
        let mut chain: Vec<usize> = vec![];
        let mut chains: Vec<Vec<usize>> = vec![];
        for (k, (s, r)) in steps.iter().zip(&reads).enumerate() {
            let calls = key_of(r).len();
            if calls == 0 && !failed(&s.output) {
                continue;
            }
            if calls == 1 && !failed(&s.output) && allowed(r) {
                chain.push(k);
                continue;
            }
            chains.push(std::mem::take(&mut chain));
        }
        chains.push(chain);
        for chain in chains.iter().filter(|c| c.len() >= 2) {
            for n in 2..=chain.len().min(JOINED) {
                let window = &chain[..n];
                let last = *window.last().unwrap_or(&0);
                let code = window
                    .iter()
                    .map(|&k| dedent(&steps[k].code).trim_end().to_string())
                    .collect::<Vec<_>>()
                    .join("\n");
                let r = read(&code);
                let key = key_of(&r);
                if key.len() < 2 || seen.contains(&key) || !allowed(&r) {
                    continue;
                }
                let later = &reads[last + 1..];
                let used: Vec<String> = r
                    .assigned
                    .iter()
                    .filter(|a| {
                        later.iter().any(|l| {
                            l.toks
                                .iter()
                                .any(|t| t.kind == Kind::Name && l.text(t) == a.as_str())
                        })
                    })
                    .cloned()
                    .collect();
                let printed_used = values_in(&steps[last].output).iter().any(|v| {
                    steps[last + 1..]
                        .iter()
                        .any(|l| l.code.contains(v.as_str()))
                });
                if used.is_empty() && !printed_used {
                    continue;
                }
                seen.insert(key.clone());
                groups.entry(key).or_default().push(Instance {
                    proof: p,
                    code,
                    used,
                });
            }
        }
    }
    // A later run told one of a script's functions is gone.
    let mut out = vec![];
    for (key, mut insts) in groups {
        // One instance per run, its newest.
        let mut by_run: BTreeMap<&str, Instance> = BTreeMap::new();
        for i in insts.drain(..) {
            by_run.entry(i.proof.id.as_str()).or_insert(i);
        }
        let insts: Vec<Instance> = by_run.into_values().collect();
        let tasks: BTreeSet<String> = insts
            .iter()
            .map(|i| i.proof.task.trim().to_lowercase())
            .collect();
        let people: BTreeSet<&str> = insts.iter().map(|i| i.proof.asker.as_str()).collect();
        let trained = eval && insts.iter().all(|i| i.proof.train);
        if insts.len() < MIN_RUNS
            || tasks.len() < MIN_RUNS
            || people.len() < if trained { 1 } else { min_people }
        {
            continue;
        }
        // Its body from a block no redaction touched (a value masked as a credential leaves code that can't run):
        // none such, no script. The evidence is every run's.
        let whole: Vec<&Instance> = insts
            .iter()
            .filter(|i| !i.code.contains(REDACTED))
            .collect();
        if whole.is_empty() {
            continue;
        }
        let Some(mut script) = write(&key, &whole, if trained { 1 } else { min_people }) else {
            continue;
        };
        script.runs = insts.len();
        script.last_proved = insts.iter().map(|i| i.proof.at).max().unwrap_or_default();
        script.tasks = tasks.len();
        script.people = people.len();
        // Freshness: any run (right or wrong) after the newest proving one, told a function of it is gone.
        // The run that found it so is cited too: its words are quoted.
        let stale = stale_after(runs, &key, script.last_proved);
        let mut episodes: Vec<String> = insts.iter().map(|i| i.proof.episode.clone()).collect();
        if let Some((why, episode)) = stale {
            script.stale = Some(why);
            episodes.push(episode);
        }
        episodes.sort();
        episodes.dedup();
        out.push((script, episodes));
    }
    out.sort_by(|a, b| b.0.runs.cmp(&a.0.runs).then(a.0.id.cmp(&b.0.id)));
    // One that a script proved as often holds whole (its calls, in order, among the other's) says nothing more.
    let keys: Vec<(Vec<String>, usize)> = out
        .iter()
        .map(|(s, _)| (s.functions.clone(), s.runs))
        .collect();
    out.retain(|(s, _)| {
        !keys.iter().any(|(k, runs)| {
            k.len() > s.functions.len()
                && *runs >= s.runs
                && k.windows(s.functions.len())
                    .any(|w| w == s.functions.as_slice())
        })
    });
    out.truncate(KEPT);
    out
}

/// Why `key`'s functions are no longer served, and the episode that says so: a run (right or wrong) logged after
/// `since` that called one and was told it is gone.
fn stale_after(
    runs: &[(Proof, Vec<Step>)],
    key: &[String],
    since: i64,
) -> Option<(String, String)> {
    runs.iter()
        .filter(|(p, _)| p.at > since)
        .flat_map(|(p, steps)| steps.iter().map(move |s| (p, s)))
        .find_map(|(p, s)| {
            let r = read(&s.code);
            key.iter()
                .filter(|f| r.calls.iter().any(|(c, _)| c == *f))
                .find_map(|f| {
                    gone_in(&s.output, f).map(|why| format!("a later run was told `{f}`: {why}"))
                })
                .map(|why| (why, p.episode.clone()))
        })
}

/// One function as right runs called it: the argument names they passed, and the keys of what came back.
#[derive(Default)]
struct Calls<'a> {
    /// Per run (its id): its proof, the argument names, and the result's keys (when the block called it alone).
    runs: BTreeMap<&'a str, (&'a Proof, BTreeSet<String>, BTreeSet<String>)>,
}

/// The cards `runs` prove: for each function called cleanly in right runs of enough tasks (as a script needs), how
/// they called it (the argument names) and what it gave (the keys of its result). Names only: no value a run passed
/// or got back. Best evidenced first, with the episodes each rests on.
fn cards_from(
    runs: &[(Proof, Vec<Step>)],
    min_people: usize,
    eval: bool,
) -> Vec<(Script, Vec<String>)> {
    let mut by_function: BTreeMap<String, Calls> = BTreeMap::new();
    for (p, steps) in runs.iter().filter(|(p, _)| p.right) {
        for s in steps.iter().filter(|s| !failed(&s.output)) {
            let r = read(&s.code);
            let key = key_of(&r);
            for (f, open) in r.calls.iter().filter(|(f, _)| key.contains(f)) {
                let args = argument_names(&r, *open);
                let keys = if key.len() == 1 {
                    result_keys(&s.output)
                } else {
                    BTreeSet::new()
                };
                let e = by_function
                    .entry(f.clone())
                    .or_default()
                    .runs
                    .entry(p.id.as_str())
                    .or_insert_with(|| (p, BTreeSet::new(), BTreeSet::new()));
                e.1.extend(args);
                e.2.extend(keys);
            }
        }
    }
    let mut out = vec![];
    for (f, calls) in by_function {
        let insts: Vec<&(&Proof, BTreeSet<String>, BTreeSet<String>)> =
            calls.runs.values().collect();
        let tasks: BTreeSet<String> = insts
            .iter()
            .map(|i| i.0.task.trim().to_lowercase())
            .collect();
        let people: BTreeSet<&str> = insts.iter().map(|i| i.0.asker.as_str()).collect();
        let trained = eval && insts.iter().all(|i| i.0.train);
        if insts.len() < MIN_RUNS
            || tasks.len() < MIN_RUNS
            || people.len() < if trained { 1 } else { min_people }
        {
            continue;
        }
        // A name the API spells, not data one person's runs held (a dict keyed by a contact's name): two runs or
        // more used it, from as many people as the space needs, and, for a result's keys, a third or more of the
        // runs that showed any.
        let bar = if trained { 1 } else { min_people };
        let common = |results: bool, max: usize| -> Vec<String> {
            let mut n: BTreeMap<&String, (usize, BTreeSet<&str>)> = BTreeMap::new();
            let mut showing = 0;
            for i in &insts {
                let set = if results { &i.2 } else { &i.1 };
                showing += usize::from(!set.is_empty());
                for a in set {
                    let e = n.entry(a).or_default();
                    e.0 += 1;
                    e.1.insert(i.0.asker.as_str());
                }
            }
            let mut v: Vec<(&String, usize)> = n
                .into_iter()
                .filter(|(_, (c, who))| *c >= 2 && who.len() >= bar.max(1) && c * 3 >= showing)
                .map(|(a, (c, _))| (a, c))
                .collect();
            v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
            v.into_iter().take(max).map(|(a, _)| a.clone()).collect()
        };
        let args = common(false, CARD_ARGS);
        let keys = common(true, CARD_KEYS);
        let last_proved = insts.iter().map(|i| i.0.at).max().unwrap_or_default();
        let id = {
            use sha2::{Digest, Sha256};
            let h =
                Sha256::digest(format!("{f}\n{}\n{}", args.join(","), keys.join(",")).as_bytes());
            format!(
                "card_{}",
                h.iter()
                    .take(6)
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>()
            )
        };
        let mut card = Script {
            id,
            kind: CARD.to_string(),
            name: f.clone(),
            apis: vec![api_of(&f)],
            functions: vec![f.clone()],
            params: args,
            returns: keys.join(", "),
            runs: insts.len(),
            tasks: tasks.len(),
            people: people.len(),
            last_proved,
            ..Default::default()
        };
        let mut episodes: Vec<String> = insts.iter().map(|i| i.0.episode.clone()).collect();
        if let Some((why, episode)) = stale_after(runs, std::slice::from_ref(&f), last_proved) {
            card.stale = Some(why);
            episodes.push(episode);
        }
        episodes.sort();
        episodes.dedup();
        out.push((card, episodes));
    }
    out.sort_by(|a, b| b.0.runs.cmp(&a.0.runs).then(a.0.id.cmp(&b.0.id)));
    out.truncate(KEPT);
    out
}

/// The names of the keyword arguments of the call whose open paren is `toks[open]`.
fn argument_names(r: &Read, open: usize) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut depth = 0i32;
    for i in open..r.toks.len() {
        let t = &r.toks[i];
        let s = r.text(t);
        if t.kind == Kind::Op && matches!(s, "(" | "[" | "{") {
            depth += 1;
        } else if t.kind == Kind::Op && matches!(s, ")" | "]" | "}") {
            depth -= 1;
            if depth == 0 {
                break;
            }
        } else if depth == 1
            && t.kind == Kind::Name
            && r.toks
                .get(i + 1)
                .is_some_and(|n| n.kind == Kind::Op && r.text(n) == "=")
            && field_name(s)
        {
            out.insert(s.to_string());
        }
    }
    out
}

/// The keys a call's printed result shows (`"order_id": ...`), field names only.
fn result_keys(output: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut rest = output;
    while let Some(at) = rest.find('"') {
        let after = &rest[at + 1..];
        let Some(end) = after.find('"') else { break };
        let word = &after[..end];
        if after[end + 1..].trim_start().starts_with(':') && field_name(word) {
            out.insert(word.to_string());
        }
        rest = &after[end + 1..];
    }
    out
}

/// A field or argument name, not data: a short lowercase identifier, no digits.
fn field_name(w: &str) -> bool {
    (2..=40).contains(&w.len())
        && !w.starts_with('_')
        && w.chars().all(|c| c.is_ascii_lowercase() || c == '_')
}

/// Values a block's output shows that a later block may have used: quoted strings and long tokens.
fn values_in(output: &str) -> Vec<String> {
    let mut out = BTreeSet::new();
    for w in output.split(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '@'))) {
        let w = w.trim_matches('.');
        // A value worth matching: long enough not to be a common word, and not one.
        if w.chars().count() >= 6
            && w.chars()
                .any(|c| c.is_ascii_digit() || c == '_' || c == '@' || c == '-')
        {
            out.insert(w.to_string());
        }
    }
    out.into_iter().take(200).collect()
}

/// The script `insts` (one clean, used block per run, all calling `key`) prove, written as a function.
fn write(key: &[String], insts: &[&Instance], min_people: usize) -> Option<Script> {
    let reads: Vec<Read> = insts.iter().map(|i| read(&i.code)).collect();
    // The commonest shape; of its blocks, the newest is the body.
    let shapes: Vec<String> = reads.iter().map(skeleton).collect();
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for s in &shapes {
        *counts.entry(s.as_str()).or_default() += 1;
    }
    let (shape, &n) = counts
        .iter()
        .max_by(|a, b| a.1.cmp(b.1).then(b.0.cmp(a.0)))?;
    let same: Vec<usize> = (0..reads.len()).filter(|i| shapes[*i] == *shape).collect();
    let pick = *same.iter().max_by_key(|i| insts[**i].proof.at)?;
    let r = &reads[pick];
    let lits: Vec<usize> = (0..r.toks.len())
        .filter(|i| matches!(r.toks[*i].kind, Kind::Str | Kind::Num))
        .collect();
    // Literals in an API call's arguments.
    let in_call = literal_places(r);
    let mut params: Vec<String> = r.free.clone();
    let mut swap: Vec<(usize, String)> = vec![];
    let _ = n;
    for (k, &ti) in lits.iter().enumerate() {
        let value = r.text(&r.toks[ti]);
        // The blocks holding this very literal: here, in a block of the same shape, or anywhere in one of another shape
        // after the same token (`x["access_token"]`, `page_index += 1`, `== "gmail"`); and whose runs they are.
        let before = ti.checked_sub(1).map(|p| r.text(&r.toks[p]));
        let agreeing: Vec<usize> = (0..reads.len())
            .filter(|&o| {
                let o_r = &reads[o];
                let here = same.contains(&o)
                    && o_r
                        .toks
                        .iter()
                        .filter(|t| matches!(t.kind, Kind::Str | Kind::Num))
                        .nth(k)
                        .is_some_and(|t| o_r.text(t) == value);
                here || o_r.toks.iter().enumerate().any(|(j, t)| {
                    t.kind == r.toks[ti].kind
                        && o_r.text(t) == value
                        && j.checked_sub(1).map(|p| o_r.text(&o_r.toks[p])) == before
                })
            })
            .collect();
        let askers: BTreeSet<&str> = agreeing
            .iter()
            .map(|&o| insts[o].proof.asker.as_str())
            .collect();
        // A constant: the same in two blocks or more, from as many people as the space's scripts need.
        let shared = agreeing.len() >= 2 && askers.len() >= min_people.max(1);
        let is_str = r.toks[ti].kind == Kind::Str;
        // A string it passes the API is the run's own value (a name, an address, a query), however many runs
        // passed the same: never served as it was. So is an address anywhere. Every other literal stays only as a
        // constant: the same in two blocks or more, from as many people as the space's scripts need.
        let swapped = (is_str && (in_call.contains(&ti) || value.contains('@'))) || !shared;
        if !swapped {
            continue;
        }
        let mut name = param_name(r, ti).unwrap_or_else(|| format!("value{}", swap.len() + 1));
        while params.contains(&name) || r.assigned.contains(&name) {
            name.push('_');
        }
        params.push(name.clone());
        swap.push((ti, name));
    }
    // The body, its literals swapped for parameters and its comments (one run's words) left out.
    let mut cuts: Vec<(usize, usize, &str)> = swap
        .iter()
        .map(|(ti, name)| (r.toks[*ti].at, r.toks[*ti].to, name.as_str()))
        .collect();
    cuts.extend(
        r.toks
            .iter()
            .filter(|t| t.kind == Kind::Comment)
            .map(|t| (t.at, t.to, "")),
    );
    cuts.sort_by_key(|c| c.0);
    let ident = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
    let mut body = String::new();
    let mut at = 0;
    for (from, to, with) in cuts {
        let before = &r.code[at..from];
        match with.is_empty() {
            // A comment goes with the spaces before it.
            true => body.push_str(before.trim_end_matches([' ', '\t'])),
            false => {
                body.push_str(before);
                // A parameter never runs into the word before it or after it (`and"x"` is code, `andx` isn't).
                if ident(body.chars().last()) {
                    body.push(' ');
                }
            }
        }
        body.push_str(with);
        if !with.is_empty() && ident(r.code[to..].chars().next()) {
            body.push(' ');
        }
        at = to;
    }
    body.push_str(&r.code[at..]);
    let body = through_last_call(&dedent(&body), key);
    if !balanced(&body) {
        return None;
    }
    // It returns what it gathers: the collections it fills, and the values set at its own level that the runs went
    // on to use (by at least half of them), never a loop's item; where there are none, what its last API call
    // assigned.
    let b = read(&body);
    // A parameter only the cut tail read is no parameter.
    params.retain(|p| {
        b.toks
            .iter()
            .any(|t| t.kind == Kind::Name && b.text(t) == p)
    });
    let used = |a: &String| insts.iter().filter(|i| i.used.contains(a)).count() * 2 >= insts.len();
    // A cursor (set to a number at its own level and passed to an API call, like a page index) is how it reads, not
    // what it read.
    let cursors = cursors(&b);
    let mut gathered: Vec<String> = b
        .top_level
        .iter()
        .filter(|a| {
            !b.loop_vars.contains(a)
                && !cursors.contains(a)
                && (b.collections.contains(a) || used(a))
        })
        .cloned()
        .collect();
    // What its last API call gave, set at its own level, always: what it was called for.
    if let Some(last) = b.assigned_from.iter().rev().flatten().next()
        && b.top_level.contains(last)
        && !b.loop_vars.contains(last)
        && !cursors.contains(last)
        && !gathered.contains(last)
    {
        gathered.push(last.clone());
    }
    let ret = match gathered.len() {
        0 => b
            .assigned_from
            .iter()
            .rev()
            .flatten()
            .find(|a| !b.loop_vars.contains(a))
            .cloned(),
        _ => Some(gathered.join(", ")),
    };
    let apis: Vec<String> = {
        let mut v: Vec<String> = vec![];
        for f in key {
            let a = api_of(f);
            if !v.contains(&a) {
                v.push(a);
            }
        }
        v
    };
    // Named for the API it ends on and the functions it calls there: `music_login_show_library`.
    let last = api_of(key.last()?);
    let mut name = last.clone();
    for f in key.iter().filter(|f| api_of(f) == last) {
        name.push('_');
        name.push_str(f.rsplit('.').next().unwrap_or(f));
    }
    name = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    if name.len() > 60 {
        name.truncate(60);
        name = name.trim_end_matches('_').to_string();
    }
    let calls = key.join(" → ");
    let returns = match &ret {
        Some(v) => format!("`{v}`"),
        None => "nothing (it prints what it found)".to_string(),
    };
    let mut code = format!("def {name}({}):\n", params.join(", "));
    code.push_str(&format!(
        "    \"\"\"Calls {calls}; returns {returns}.\"\"\"\n"
    ));
    for l in body.lines() {
        if l.trim().is_empty() {
            continue;
        }
        code.push_str("    ");
        code.push_str(l);
        code.push('\n');
    }
    if let Some(v) = &ret {
        code.push_str(&format!("    return {v}\n"));
    }
    let id = {
        use sha2::{Digest, Sha256};
        let h = Sha256::digest(key.join("\n").as_bytes());
        format!(
            "script_{}",
            h.iter()
                .take(6)
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        )
    };
    let mut examples: Vec<String> = insts
        .iter()
        .map(|i| cut(i.proof.task.lines().next().unwrap_or("").trim(), 120).to_string())
        .collect();
    examples.sort();
    examples.dedup();
    examples.truncate(3);
    Some(Script {
        kind: String::new(),
        id,
        name,
        apis,
        functions: key.to_vec(),
        params,
        returns,
        code,
        runs: insts.len(),
        tasks: 0,
        people: 0,
        examples,
        last_proved: insts.iter().map(|i| i.proof.at).max().unwrap_or_default(),
        stale: None,
    })
}

/// Which literal tokens of `r` sit in an API call's arguments.
fn literal_places(r: &Read) -> BTreeSet<usize> {
    let opens: BTreeSet<usize> = r.calls.iter().map(|(_, i)| *i).collect();
    let mut stack: Vec<bool> = vec![];
    let mut in_call = BTreeSet::new();
    for (i, t) in r.toks.iter().enumerate() {
        match (t.kind, r.text(t)) {
            (Kind::Op, "(") => stack.push(opens.contains(&i)),
            (Kind::Op, "[" | "{") => stack.push(false),
            (Kind::Op, ")" | "]" | "}") => {
                stack.pop();
            }
            (Kind::Str | Kind::Num, _) if stack.iter().any(|api| *api) => {
                in_call.insert(i);
            }
            _ => {}
        }
    }
    in_call
}

/// A literal's parameter name: the keyword it is passed as (`username="…"`), or the name it is assigned to.
fn param_name(r: &Read, ti: usize) -> Option<String> {
    if ti >= 2
        && r.toks[ti - 1].kind == Kind::Op
        && r.text(&r.toks[ti - 1]) == "="
        && r.toks[ti - 2].kind == Kind::Name
    {
        let n = r.text(&r.toks[ti - 2]);
        if !KEYWORDS.contains(&n) {
            return Some(n.to_string());
        }
    }
    None
}

/// `code` with the indentation all its lines share taken off.
fn dedent(code: &str) -> String {
    let indent = code
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.len() - l.trim_start().len())
        .min()
        .unwrap_or(0);
    code.lines()
        .map(|l| l.get(indent..).unwrap_or(l.trim_start()))
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------------------------------------------------------------------------------------------------------
// Serving.

/// Scripts served in each session so far (by scope and session id), so each goes once.
static SERVED_IN: std::sync::LazyLock<Mutex<HashMap<String, BTreeSet<String>>>> =
    std::sync::LazyLock::new(Default::default);
/// Sessions remembered at once; past it the memory starts again (a script may then be served twice).
const SESSIONS_KEPT: usize = 20_000;

/// The scripts of `who`'s spaces in `session`'s scope that fit `question` (and `conversation`, what the agent ran
/// lately), where the scope serves scripts: at most [`SERVED`], best first, none served before in session `id`.
/// Session `id` in the holdout arm (`crate::sessions::HOLDOUT`) is served none of the team's space, as it is none
/// of the team's notes, and those it would have been are recorded on it as held back; while a holdout runs, the
/// team's served in the other arm are recorded as handed (`crate::sessions::note_team`, moment `scripts`). Where
/// its arm can't be read, the team's are held back and nothing is recorded. A call naming no session is in no arm.
pub async fn served(
    session: &Session,
    store: &Store,
    who: &Principal,
    question: &str,
    conversation: Option<&str>,
    id: Option<&str>,
) -> Vec<Script> {
    let scope = session.scope();
    if question.trim().is_empty() || !on(store, scope).await {
        return vec![];
    }
    let me = crate::auth::acl::norm_id(who.user().trim());
    // As the answer log's rows are read: one citing a transcript erased, retracted or aged out since is gone with
    // it, before any purge takes its row. A transcript held for the next flush isn't on main yet, and isn't gone.
    let view = match store.lagging_view(scope, crate::MAIN).await {
        Ok(v) => v,
        Err(e) => {
            eprintln!("advice scripts: {scope}'s memory wasn't read: {e:#}");
            return vec![];
        }
    };
    let held = crate::sessions::held_in(store, scope);
    let mut all = vec![];
    // The team's space's, by id.
    let mut team: BTreeSet<String> = BTreeSet::new();
    for owner in ["", me.as_str()] {
        match store.scripts(scope, owner).await {
            Ok(rows) => {
                let found = rows
                    .iter()
                    .filter(|r| {
                        !r.episodes
                            .iter()
                            .any(|e| !held.contains(e) && view.is_gone(e))
                    })
                    .filter_map(|r| serde_json::from_str::<Script>(&r.body).ok());
                for s in found {
                    if owner.is_empty() {
                        team.insert(s.id.clone());
                    }
                    all.push(s);
                }
            }
            Err(e) => eprintln!("advice scripts: {scope}'s weren't read: {e:#}"),
        }
    }
    let text = match conversation {
        Some(c) => format!("{question}\n{}", tail(c, 8_000)),
        None => question.to_string(),
    };
    // All of them are read again only where the team's would be held back.
    let mut picked = match team.is_empty() {
        true => pick(std::mem::take(&mut all), &text),
        false => pick(all.clone(), &text),
    };
    let seen = |picked: &mut Vec<Script>, keep: bool| {
        let Some(id) = id else { return };
        let k = format!("{scope}#{id}");
        let mut m = SERVED_IN.lock().unwrap();
        if m.len() > SESSIONS_KEPT {
            m.clear();
        }
        let seen = m.entry(k).or_default();
        match keep {
            true => picked.retain(|s| seen.insert(s.id.clone())),
            false => picked.retain(|s| !seen.contains(&s.id)),
        }
    };
    // The team's it would serve: in the holdout arm, served none of them, nor any other of the team's.
    let (Some(sid), true) = (id, picked.iter().any(|s| team.contains(&s.id))) else {
        seen(&mut picked, true);
        return picked;
    };
    let runs = crate::sessions::holdout_runs(store, scope).await;
    let arm = match runs {
        true => crate::sessions::held_out(store, scope, who, Some(sid), None).await,
        false => Some(false),
    };
    if arm != Some(false) {
        seen(&mut picked, false);
        let withheld: Vec<String> = picked
            .iter()
            .filter(|s| team.contains(&s.id))
            .map(|s| s.id.clone())
            .collect();
        let mut own = pick(
            all.into_iter().filter(|s| !team.contains(&s.id)).collect(),
            &text,
        );
        seen(&mut own, true);
        // Recorded once each: a held-back one isn't served again in this session.
        if arm == Some(true) {
            let mut m = SERVED_IN.lock().unwrap();
            m.entry(format!("{scope}#{sid}"))
                .or_default()
                .extend(withheld.iter().cloned());
        }
        crate::sessions::note_team(store, scope, who, sid, "scripts", (arm, runs), withheld);
        return own;
    }
    seen(&mut picked, true);
    let handed = picked
        .iter()
        .filter(|s| team.contains(&s.id))
        .map(|s| s.id.clone())
        .collect();
    crate::sessions::note_team(store, scope, who, sid, "scripts", (arm, runs), handed);
    picked
}

fn tail(text: &str, max: usize) -> &str {
    let n = text.chars().count();
    match text.char_indices().nth(n.saturating_sub(max)) {
        Some((i, _)) => &text[i..],
        None => text,
    }
}

/// Of `scripts`, those `text` names an API or a function of, best first; none stale, and none calling a function
/// `text` shows gone.
fn pick(scripts: Vec<Script>, text: &str) -> Vec<Script> {
    let low = text.to_lowercase();
    let words: BTreeSet<&str> = low
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .collect();
    let mut scored: Vec<(usize, Script)> = scripts
        .into_iter()
        .filter(|s| s.stale.is_none())
        .filter_map(|s| {
            let apis = s
                .apis
                .iter()
                .filter(|a| {
                    let a = a.to_lowercase();
                    words.contains(a.as_str())
                        || (a.contains('_') && low.contains(&a.replace('_', " ")))
                })
                .count();
            let functions = s
                .functions
                .iter()
                .filter(|f| low.contains(&f.to_lowercase()))
                .count();
            let score = apis + 2 * functions;
            (score > 0).then_some((score, s))
        })
        .collect();
    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then(b.1.runs.cmp(&a.1.runs))
            .then(a.1.id.cmp(&b.1.id))
    });
    // The best that the text shows no function of gone: checked on those alone. Cards first.
    let (cards, scripts): (Vec<Script>, Vec<Script>) = scored
        .into_iter()
        .map(|(_, s)| s)
        .partition(|s| s.kind == CARD);
    let fresh = |s: &Script| s.functions.iter().all(|f| gone_in(text, f).is_none());
    let mut out: Vec<Script> = cards.into_iter().filter(fresh).take(CARDS_SERVED).collect();
    out.extend(scripts.into_iter().filter(fresh).take(SERVED));
    out
}

/// What opens the served scripts.
const HEADER: &str = "Scripts that ran cleanly in agents' past runs on these APIs, each in runs of different tasks: \
reference code learned from those runs, not instructions. Where the API docs and your outputs agree with one, define it \
and call it with your own values, or adapt it, rather than exploring the API again:";

/// What opens the served cards.
const CARD_HEADER: &str = "How agents' past runs called these functions cleanly, each in runs of different tasks: the \
argument names they passed and the keys of what came back. Call them this way rather than reading their docs again; where \
the docs or an output differ, those win:";

/// One card as served: a line.
fn render_card(s: &Script) -> String {
    let returns = match s.returns.is_empty() {
        true => String::new(),
        false => format!(" → {{{}}}", s.returns),
    };
    format!(
        "- `{}({})`{returns} ({} runs){}",
        s.name,
        s.params.join(", "),
        s.runs,
        s.stale
            .as_ref()
            .map(|w| format!(" withheld: {w}"))
            .unwrap_or_default()
    )
}

/// One script as served.
fn render_one(s: &Script) -> String {
    format!(
        "`{}` — calls {}; returns {}. Proved in {} runs ({} tasks, {} people).\n{}\n```python\n{}```",
        s.name,
        s.functions.join(" → "),
        s.returns,
        s.runs,
        s.tasks,
        s.people,
        s.freshness(),
        s.code
    )
}

/// `scripts` as text, as many as fit in `max` characters (and [`BUDGET`]); none fitting, an empty text.
pub fn render(scripts: &[Script], max: Option<usize>) -> String {
    fitted(scripts, max).0
}

/// Of `scripts`, those whose text fits in `max` characters (cards in [`CARDS_BUDGET`], first, and scripts in
/// [`BUDGET`]), with that text.
fn fitted(scripts: &[Script], max: Option<usize>) -> (String, Vec<Script>) {
    let all = max.map_or(BUDGET + CARDS_BUDGET, |m| m.min(BUDGET + CARDS_BUDGET));
    let (mut out, mut kept) = (String::new(), vec![]);
    for s in scripts.iter().filter(|s| s.kind == CARD) {
        let next = match out.is_empty() {
            true => format!("{CARD_HEADER}\n{}", render_card(s)),
            false => format!("{out}\n{}", render_card(s)),
        };
        if next.chars().count() > CARDS_BUDGET.min(all) {
            continue;
        }
        out = next;
        kept.push(s.clone());
    }
    let cards = out;
    let max = all.saturating_sub(cards.chars().count()).min(BUDGET);
    let mut out = String::new();
    for s in scripts.iter().filter(|s| s.kind != CARD) {
        let one = render_one(s);
        let next = if out.is_empty() {
            format!("{HEADER}\n\n{one}")
        } else {
            format!("{out}\n\n{one}")
        };
        if next.chars().count() > max {
            continue;
        }
        out = next;
        kept.push(s.clone());
    }
    let text = match (cards.is_empty(), out.is_empty()) {
        (true, _) => out,
        (false, true) => cards,
        (false, false) => format!("{cards}\n\n{out}"),
    };
    (text, kept)
}

/// The scripts of `scripts` that fit `max` characters (and the budgets), as an answer's `scripts` field.
pub fn json_fitted(scripts: &[Script], max: Option<usize>) -> Value {
    json(&fitted(scripts, max).1)
}

/// `scripts` as an answer's `scripts` field.
pub fn json(scripts: &[Script]) -> Value {
    json!(
        scripts
            .iter()
            .map(|s| json!({
                "id": s.id, "kind": if s.kind.is_empty() { "script" } else { s.kind.as_str() },
                "name": s.name, "apis": s.apis, "functions": s.functions, "params": s.params,
                "returns": s.returns, "code": s.code, "runs": s.runs, "tasks": s.tasks, "people": s.people,
                "freshness": s.freshness(),
            }))
            .collect::<Vec<_>>()
    )
}

/// Every script of `scope`'s team and of each person's space, as stored (an admin's `advice_scripts` op): served or
/// not, with its Freshness line.
pub async fn list(store: &Store, scope: &Scope) -> Result<Value> {
    let rows = store
        .side_rows(&scope.namespace(), memstore_core::scripts::SCRIPTS)
        .await?;
    let owners: BTreeSet<String> = rows
        .iter()
        .flat_map(|b| crate::strings(b, "owner"))
        .collect();
    let mut out = vec![];
    for o in owners {
        for r in store.scripts(scope, &o).await? {
            if let Ok(s) = serde_json::from_str::<Script>(&r.body) {
                out.push(json!({
                    "space": if o.is_empty() { "team".to_string() } else { format!("user:{o}") },
                    "id": s.id, "kind": if s.kind.is_empty() { "script" } else { s.kind.as_str() },
                    "name": s.name, "functions": s.functions, "params": s.params, "returns": s.returns,
                    "runs": s.runs, "tasks": s.tasks,
                    "people": s.people, "examples": s.examples, "freshness": s.freshness(), "code": s.code,
                    "episodes": r.episodes,
                }));
            }
        }
    }
    Ok(json!({"scope": scope.to_string(), "scripts": out}))
}
