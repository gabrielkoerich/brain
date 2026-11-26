//! Query blocks: a `query` fence lists notes or tasks from the index, filtered, sorted and
//! grouped. Only the keys below exist, so a block never runs code

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::fs;
use std::ops::Range;
use std::time::UNIX_EPOCH;

use anyhow::Result;
use rusqlite::Connection;
use serde::Serialize;
use serde_json::{Map, Value};

use crate::config::Config;
use crate::store::acl::Access;
use crate::store::errors::BadQuery;
use crate::store::sqlite::open_granted;
use crate::text::operators::Parsed;
use crate::{clock, text::operators};

pub const LIMIT_DEFAULT: usize = 100;
pub const LIMIT_MAX: usize = 1000;
/// The most rows one database gives a block before `where` runs
const SCAN_MAX: usize = 20_000;

/// A parsed block
#[derive(Debug, Clone)]
pub struct Query {
    tasks: bool,
    from: Parsed,
    filter: Option<Expr>,
    sort: Vec<(String, bool)>,
    group: Option<String>,
    show: Vec<String>,
    limit: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Contains,
}

#[derive(Debug, Clone, PartialEq)]
enum Operand {
    Field(String),
    /// A field of the note the block is in
    This(String),
    Lit(Val),
    /// Today in UTC, moved by a number of days
    Today(i64),
}

#[derive(Debug, Clone, PartialEq)]
enum Expr {
    Or(Box<Expr>, Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
    Cmp(Operand, Op, Operand),
    Truthy(Operand),
}

#[derive(Debug, Clone, PartialEq)]
enum Val {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    List(Vec<Val>),
}

impl Val {
    fn of(value: &Value) -> Self {
        match value {
            Value::Null => Self::Null,
            Value::Bool(flag) => Self::Bool(*flag),
            Value::Number(n) => n.as_f64().map_or(Self::Null, Self::Num),
            Value::String(s) => Self::Str(s.clone()),
            Value::Array(items) => Self::List(items.iter().map(Self::of).collect()),
            Value::Object(_) => Self::Str(value.to_string()),
        }
    }

    fn json(&self) -> Value {
        match self {
            Self::Null => Value::Null,
            Self::Bool(flag) => Value::Bool(*flag),
            Self::Num(n) => {
                if n.fract() == 0.0 && n.abs() < 1e15 {
                    #[expect(
                        clippy::as_conversions,
                        clippy::cast_possible_truncation,
                        reason = "n is a whole number below 1e15, so it fits in an i64"
                    )]
                    Value::from(*n as i64)
                } else {
                    serde_json::Number::from_f64(*n).map_or(Value::Null, Value::Number)
                }
            }
            Self::Str(s) => Value::String(s.clone()),
            Self::List(items) => Value::Array(items.iter().map(Self::json).collect()),
        }
    }

    fn text(&self) -> String {
        match self {
            Self::Null => String::new(),
            Self::Bool(flag) => flag.to_string(),
            Self::Num(_) => self.json().to_string(),
            Self::Str(s) => s.clone(),
            Self::List(items) => items.iter().map(Self::text).collect::<Vec<_>>().join(", "),
        }
    }

    fn truthy(&self) -> bool {
        match self {
            Self::Null => false,
            Self::Bool(flag) => *flag,
            Self::Num(n) => *n != 0.0,
            Self::Str(s) => !s.is_empty(),
            Self::List(items) => !items.is_empty(),
        }
    }
}

/// Two strings as the block compares them: a date against a datetime compares the day only
fn day_aligned<'a>(a: &'a str, b: &'a str) -> (&'a str, &'a str) {
    let is_day = |s: &str| {
        let b = s.as_bytes();
        b.len() == 10
            && b.iter().enumerate().all(|(i, c)| {
                if i == 4 || i == 7 {
                    *c == b'-'
                } else {
                    c.is_ascii_digit()
                }
            })
    };
    match (is_day(a), is_day(b)) {
        (true, false) if b.len() > 10 && b.is_char_boundary(10) && is_day(&b[..10]) => {
            (a, &b[..10])
        }
        (false, true) if a.len() > 10 && a.is_char_boundary(10) && is_day(&a[..10]) => {
            (&a[..10], b)
        }
        _ => (a, b),
    }
}

fn compare(a: &Val, b: &Val) -> Option<Ordering> {
    match (a, b) {
        (Val::Num(x), Val::Num(y)) => x.partial_cmp(y),
        (Val::Num(x), Val::Str(s)) => x.partial_cmp(&s.trim().parse::<f64>().ok()?),
        (Val::Str(s), Val::Num(y)) => s.trim().parse::<f64>().ok()?.partial_cmp(y),
        (Val::Bool(x), Val::Bool(y)) => Some(x.cmp(y)),
        (Val::Bool(x), Val::Str(s)) | (Val::Str(s), Val::Bool(x)) => {
            let other = match s.trim().to_ascii_lowercase().as_str() {
                "true" => true,
                "false" => false,
                _ => return None,
            };
            let ord = x.cmp(&other);
            Some(if matches!(a, Val::Bool(_)) {
                ord
            } else {
                ord.reverse()
            })
        }
        (Val::Str(x), Val::Str(y)) => {
            let (x, y) = day_aligned(x.trim(), y.trim());
            Some(x.to_lowercase().cmp(&y.to_lowercase()))
        }
        _ => None,
    }
}

fn equal(a: &Val, b: &Val) -> bool {
    match (a, b) {
        (Val::Null, Val::Null) => true,
        (Val::Null, _) | (_, Val::Null) => false,
        (Val::List(items), other) | (other, Val::List(items)) if !matches!(other, Val::List(_)) => {
            items.iter().any(|item| equal(item, other))
        }
        (Val::List(x), Val::List(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(a, b)| equal(a, b))
        }
        _ => compare(a, b) == Some(Ordering::Equal),
    }
}

fn holds(a: &Val, op: Op, b: &Val) -> bool {
    match op {
        Op::Eq => equal(a, b),
        Op::Ne => !equal(a, b),
        Op::Contains => match a {
            Val::List(items) => items.iter().any(|item| equal(item, b)),
            Val::Str(s) => s.to_lowercase().contains(&b.text().to_lowercase()),
            _ => false,
        },
        Op::Lt | Op::Le | Op::Gt | Op::Ge => match compare(a, b) {
            Some(ord) => match op {
                Op::Lt => ord.is_lt(),
                Op::Le => ord.is_le(),
                Op::Gt => ord.is_gt(),
                _ => ord.is_ge(),
            },
            None => false,
        },
    }
}

/// The order of a sort key: values first in their own order, empty ones last
fn order(a: &Val, b: &Val) -> Ordering {
    match (a, b) {
        (Val::Null, Val::Null) => Ordering::Equal,
        (Val::Null, _) => Ordering::Greater,
        (_, Val::Null) => Ordering::Less,
        _ => compare(a, b).unwrap_or_else(|| a.text().to_lowercase().cmp(&b.text().to_lowercase())),
    }
}

fn bad(message: impl Into<String>) -> anyhow::Error {
    BadQuery(message.into()).into()
}

pub fn parse(text: &str) -> Result<Query> {
    let mut query = Query {
        tasks: false,
        from: Parsed::default(),
        filter: None,
        sort: Vec::new(),
        group: None,
        show: Vec::new(),
        limit: LIMIT_DEFAULT,
    };
    let mut seen = BTreeSet::new();
    for (at, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        let n = at + 1;
        let Some((key, value)) = line.split_once(':') else {
            return Err(bad(format!("line {n}: expected key: value")));
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        if !seen.insert(key.clone()) {
            return Err(bad(format!("line {n}: {key} is given twice")));
        }

        match key.as_str() {
            "from" => from(&mut query, value).map_err(|err| bad(format!("line {n}: {err}")))?,
            "where" => {
                let expr = parse_expr(value).map_err(|err| bad(format!("line {n}: {err}")))?;
                query.filter = Some(expr);
            }
            "sort" => {
                for part in list(value) {
                    let mut words = part.split_whitespace();
                    let field = field(words.next().unwrap_or_default())
                        .map_err(|err| bad(format!("line {n}: {err}")))?;
                    let desc = match words.next().map(str::to_ascii_lowercase).as_deref() {
                        None | Some("asc") => false,
                        Some("desc") => true,
                        Some(other) => {
                            return Err(bad(format!(
                                "line {n}: sort takes asc or desc, not {other}"
                            )));
                        }
                    };
                    query.sort.push((field, desc));
                }
            }
            "group" => {
                query.group = Some(field(value).map_err(|err| bad(format!("line {n}: {err}")))?);
            }
            "show" => {
                for part in list(value) {
                    query
                        .show
                        .push(field(part).map_err(|err| bad(format!("line {n}: {err}")))?);
                }
            }
            "limit" => {
                query.limit = value
                    .parse::<usize>()
                    .ok()
                    .filter(|limit| (1..=LIMIT_MAX).contains(limit))
                    .ok_or_else(|| {
                        bad(format!("line {n}: limit is a number from 1 to {LIMIT_MAX}"))
                    })?;
            }
            _ => {
                return Err(bad(format!(
                    "line {n}: unknown key {key}, use from, where, sort, group, show or limit"
                )));
            }
        }
    }
    if query.show.is_empty() {
        query.show = if query.tasks {
            vec!["task".into(), "due".into(), "file".into()]
        } else {
            vec!["file".into()]
        };
    }
    Ok(query)
}

fn list(value: &str) -> impl Iterator<Item = &str> {
    value
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
}

fn field(name: &str) -> Result<String, String> {
    let name = name.trim();
    let ok = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'));
    if !ok {
        return Err(format!("{name:?} is not a field name"));
    }

    Ok(name.to_lowercase())
}

fn from(query: &mut Query, value: &str) -> Result<(), String> {
    let lower = value.to_ascii_lowercase();
    let starts = |word: &str| lower == word || lower.starts_with(&format!("{word} "));
    let rest = if starts("tasks") {
        query.tasks = true;
        &value[5..]
    } else if starts("notes") {
        &value[5..]
    } else {
        value
    };
    let parsed = operators::parse(rest);
    if !parsed.plain().is_empty() || parsed.checks_chunks() {
        return Err(
            "from takes notes or tasks, then path:, file:, tag: and [property] operators".into(),
        );
    }

    query.from = parsed;
    Ok(())
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Word(String),
    Quoted(String),
    Op(Op),
    Open,
    Close,
}

fn lex(text: &str) -> Result<Vec<Tok>, String> {
    let mut out = Vec::new();
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        match c {
            c if c.is_whitespace() => {}
            '(' => out.push(Tok::Open),
            ')' => out.push(Tok::Close),
            '"' | '\'' => {
                let start = at + 1;
                let end = text[start..]
                    .find(c)
                    .ok_or_else(|| format!("a {c} is not closed"))?;
                out.push(Tok::Quoted(text[start..start + end].to_string()));
                while chars.peek().is_some_and(|(i, _)| *i <= start + end) {
                    chars.next();
                }
            }
            '=' | '!' | '<' | '>' => {
                let eq = chars.peek().is_some_and(|(_, next)| *next == '=');
                if eq {
                    chars.next();
                }
                let op = match (c, eq) {
                    ('=', _) => Op::Eq,
                    ('!', true) => Op::Ne,
                    ('<', false) => Op::Lt,
                    ('<', true) => Op::Le,
                    ('>', false) => Op::Gt,
                    ('>', true) => Op::Ge,
                    _ => return Err("! needs =, write not for a negation".into()),
                };
                out.push(Tok::Op(op));
            }
            _ => {
                let mut end = text.len();
                while let Some((i, next)) = chars.peek() {
                    if next.is_whitespace() || "()\"'=!<>".contains(*next) {
                        end = *i;
                        break;
                    }
                    chars.next();
                }
                let word = &text[at..end];
                if word.eq_ignore_ascii_case("contains") {
                    out.push(Tok::Op(Op::Contains));
                } else {
                    out.push(Tok::Word(word.to_string()));
                }
            }
        }
    }
    Ok(out)
}

fn parse_expr(text: &str) -> Result<Expr, String> {
    let toks = lex(text)?;
    if toks.is_empty() {
        return Err("where is empty".into());
    }

    let mut at = 0;
    let expr = or_expr(&toks, &mut at)?;
    if at < toks.len() {
        return Err(format!("unexpected {} in where", shown(&toks[at])));
    }

    Ok(expr)
}

fn shown(tok: &Tok) -> String {
    match tok {
        Tok::Word(word) => word.clone(),
        Tok::Quoted(text) => format!("\"{text}\""),
        Tok::Op(_) => "operator".into(),
        Tok::Open => "(".into(),
        Tok::Close => ")".into(),
    }
}

fn keyword(toks: &[Tok], at: usize, word: &str) -> bool {
    matches!(toks.get(at), Some(Tok::Word(w)) if w.eq_ignore_ascii_case(word))
}

fn or_expr(toks: &[Tok], at: &mut usize) -> Result<Expr, String> {
    let mut left = and_expr(toks, at)?;
    while keyword(toks, *at, "or") {
        *at += 1;
        left = Expr::Or(Box::new(left), Box::new(and_expr(toks, at)?));
    }
    Ok(left)
}

fn and_expr(toks: &[Tok], at: &mut usize) -> Result<Expr, String> {
    let mut left = unary(toks, at)?;
    while keyword(toks, *at, "and") {
        *at += 1;
        left = Expr::And(Box::new(left), Box::new(unary(toks, at)?));
    }
    Ok(left)
}

fn unary(toks: &[Tok], at: &mut usize) -> Result<Expr, String> {
    if keyword(toks, *at, "not") {
        *at += 1;
        return Ok(Expr::Not(Box::new(unary(toks, at)?)));
    }

    if toks.get(*at) == Some(&Tok::Open) {
        *at += 1;
        let inner = or_expr(toks, at)?;
        if toks.get(*at) != Some(&Tok::Close) {
            return Err("a ( is not closed".into());
        }
        *at += 1;
        return Ok(inner);
    }

    let left = operand(toks, at, Place::Left)?;
    let Some(Tok::Op(op)) = toks.get(*at) else {
        return Ok(Expr::Truthy(left));
    };
    *at += 1;
    let right = operand(toks, at, Place::Right)?;
    Ok(Expr::Cmp(left, *op, right))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    Left,
    Right,
}

/// A bare word on the left is a field, on the right a value, so `status != done` reads as text
fn operand(toks: &[Tok], at: &mut usize, place: Place) -> Result<Operand, String> {
    let tok = toks.get(*at).ok_or("where ends too early")?;
    *at += 1;
    let word = match tok {
        Tok::Quoted(text) => return Ok(Operand::Lit(Val::Str(text.clone()))),
        Tok::Word(word) => word,
        other => return Err(format!("unexpected {} in where", shown(other))),
    };
    let lower = word.to_lowercase();
    if let Some(name) = lower.strip_prefix("this.") {
        return Ok(Operand::This(field(name)?));
    }

    if let Some(days) = today(&lower) {
        return Ok(Operand::Today(days?));
    }

    match lower.as_str() {
        "true" => return Ok(Operand::Lit(Val::Bool(true))),
        "false" => return Ok(Operand::Lit(Val::Bool(false))),
        "null" | "empty" => return Ok(Operand::Lit(Val::Null)),
        _ => {}
    }
    if let Ok(n) = word.parse::<f64>() {
        return Ok(Operand::Lit(Val::Num(n)));
    }

    if place == Place::Left || lower.starts_with("file.") {
        return Ok(Operand::Field(field(word)?));
    }

    Ok(Operand::Lit(Val::Str(word.clone())))
}

/// `today`, `today+7d` or `today-30d`
fn today(word: &str) -> Option<Result<i64, String>> {
    let rest = word.strip_prefix("today")?;
    if rest.is_empty() {
        return Some(Ok(0));
    }

    let parsed = rest
        .strip_suffix('d')
        .and_then(|n| n.strip_prefix('+').unwrap_or(n).parse::<i64>().ok())
        .filter(|_| rest.starts_with(['+', '-']));
    Some(parsed.ok_or_else(|| format!("{word} is not today+Nd or today-Nd")))
}

/// A task row's own fields, beside the note's
#[derive(Debug, Clone)]
struct TaskRow {
    line: i64,
    hash: String,
    heading: Option<String>,
    text: String,
    done: bool,
    due: Option<String>,
    tags: Vec<String>,
}

#[derive(Debug, Clone)]
struct Row {
    id: String,
    path: String,
    title: String,
    props: Map<String, Value>,
    tags: Vec<String>,
    mtime: Option<String>,
    task: Option<TaskRow>,
}

impl Row {
    fn get(&self, name: &str) -> Val {
        let text = |s: &str| Val::Str(s.to_string());
        let opt = |s: &Option<String>| s.as_deref().map_or(Val::Null, text);
        match name {
            "file" | "file.title" | "file.link" => return text(self.shown_title()),
            "file.path" => return text(&self.path),
            "file.name" => {
                let file = self.path.rsplit('/').next().unwrap_or_default();
                return text(file.strip_suffix(".md").unwrap_or(file));
            }
            "file.folder" => {
                return text(self.path.rsplit_once('/').map_or("", |(dir, _)| dir));
            }
            "file.mtime" => return opt(&self.mtime),
            "file.tags" => return Val::List(self.tags.iter().map(|tag| text(tag)).collect()),
            _ => {}
        }
        if let Some(task) = &self.task {
            match name {
                "task" | "text" => return text(&task.text),
                "done" | "completed" => return Val::Bool(task.done),
                "due" => return opt(&task.due),
                "tags" => return Val::List(task.tags.iter().map(|tag| text(tag)).collect()),
                "heading" | "section" => return opt(&task.heading),
                #[expect(
                    clippy::as_conversions,
                    clippy::cast_precision_loss,
                    reason = "a line number is far below 2^52"
                )]
                "line" => return Val::Num(task.line as f64),
                _ => {}
            }
        }
        let value = self.props.get(name).or_else(|| {
            self.props
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value)
        });
        value.map_or(Val::Null, Val::of)
    }

    fn shown_title(&self) -> &str {
        if self.title.trim().is_empty() {
            &self.path
        } else {
            &self.title
        }
    }
}

struct Scope<'a> {
    host: Option<&'a Row>,
    today: &'a str,
}

impl Scope<'_> {
    fn value(&self, row: &Row, operand: &Operand) -> Val {
        match operand {
            Operand::Field(name) => row.get(name),
            Operand::This(name) => self.host.map_or(Val::Null, |host| host.get(name)),
            Operand::Lit(val) => val.clone(),
            Operand::Today(days) => Val::Str(shift(self.today, *days)),
        }
    }

    fn test(&self, row: &Row, expr: &Expr) -> bool {
        match expr {
            Expr::Or(a, b) => self.test(row, a) || self.test(row, b),
            Expr::And(a, b) => self.test(row, a) && self.test(row, b),
            Expr::Not(inner) => !self.test(row, inner),
            Expr::Truthy(operand) => self.value(row, operand).truthy(),
            Expr::Cmp(a, op, b) => holds(&self.value(row, a), *op, &self.value(row, b)),
        }
    }
}

/// `YYYY-MM-DD` moved by `days`
fn shift(day: &str, days: i64) -> String {
    let parse = |range: Range<usize>| day.get(range).and_then(|s| s.parse::<i64>().ok());
    let (Some(y), Some(m), Some(d)) = (parse(0..4), parse(5..7), parse(8..10)) else {
        return day.to_string();
    };
    // Howard Hinnant's days_from_civil
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let epoch_days = era * 146_097 + doe - 719_468 + days;
    let (y, m, d) = clock::civil_from_days(epoch_days);
    format!("{y:04}-{m:02}-{d:02}")
}

/// What a block returns: the columns, then the rows in groups
#[derive(Debug, Clone, Serialize)]
pub struct Output {
    /// `notes` or `tasks`
    pub from: &'static str,
    pub columns: Vec<String>,
    /// One group with no key when the block has no `group`
    pub groups: Vec<Group>,
    /// Rows that matched, before `limit`
    pub total: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct Group {
    pub key: Option<Value>,
    pub rows: Vec<OutRow>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OutRow {
    pub id: String,
    pub path: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub done: Option<bool>,
    /// One value per column
    pub values: Vec<Value>,
}

impl Query {
    fn filter_fields(&self) -> BTreeSet<String> {
        fn walk(expr: &Expr, out: &mut BTreeSet<String>) {
            let mut add = |operand: &Operand| match operand {
                Operand::Field(name) | Operand::This(name) => {
                    out.insert(name.clone());
                }
                _ => {}
            };
            match expr {
                Expr::Or(a, b) | Expr::And(a, b) => {
                    walk(a, out);
                    walk(b, out);
                }
                Expr::Not(inner) => walk(inner, out),
                Expr::Truthy(operand) => add(operand),
                Expr::Cmp(a, _, b) => {
                    add(a);
                    add(b);
                }
            }
        }
        let mut out = BTreeSet::new();
        if let Some(expr) = &self.filter {
            walk(expr, &mut out);
        }
        out
    }

    fn fields(&self) -> BTreeSet<String> {
        let mut out = self.filter_fields();
        out.extend(self.show.iter().cloned());
        out.extend(self.sort.iter().map(|(name, _)| name.clone()));
        out.extend(self.group.iter().cloned());
        out
    }

    fn uses_this(&self) -> bool {
        fn walk(expr: &Expr) -> bool {
            match expr {
                Expr::Or(a, b) | Expr::And(a, b) => walk(a) || walk(b),
                Expr::Not(inner) => walk(inner),
                Expr::Truthy(operand) => matches!(operand, Operand::This(_)),
                Expr::Cmp(a, _, b) => {
                    matches!(a, Operand::This(_)) || matches!(b, Operand::This(_))
                }
            }
        }
        self.filter.as_ref().is_some_and(walk)
    }
}

/// Runs a block under the viewer's grants. `host` is the path of the note the block is in, the
/// `this` of `where`
pub fn run(config: &Config, access: &Access, text: &str, host: Option<&str>) -> Result<Output> {
    let query = parse(text)?;
    if query.uses_this() && host.is_none() {
        return Err(bad("this. needs the path of the note the block is in"));
    }

    let mtime = query.fields().contains("file.mtime");
    let conns = open_granted(config, access)?;
    let mut rows = Vec::new();
    let mut host_row = None;
    for (db, conn) in &conns {
        rows.extend(load(conn, db.as_str(), access, &query)?);
        if let Some(path) = host
            && host_row.is_none()
        {
            host_row = load_host(conn, db.as_str(), access, path)?;
        }
    }
    if mtime {
        for row in rows.iter_mut().chain(host_row.iter_mut()) {
            row.mtime = file_mtime(config, &row.path);
        }
    }

    let today = clock::today_date();
    let scope = Scope {
        host: host_row.as_ref(),
        today: &today,
    };
    let mut rows: Vec<Row> = match &query.filter {
        Some(expr) => rows
            .into_iter()
            .filter(|row| scope.test(row, expr))
            .collect(),
        None => rows,
    };
    rows.sort_by(|a, b| {
        for (name, desc) in &query.sort {
            let ord = order(&a.get(name), &b.get(name));
            let ord = if *desc { ord.reverse() } else { ord };
            if ord != Ordering::Equal {
                return ord;
            }
        }
        let line = |row: &Row| row.task.as_ref().map_or(0, |task| task.line);
        a.path.cmp(&b.path).then(line(a).cmp(&line(b)))
    });
    let total = rows.len();
    rows.truncate(query.limit);

    let out_row = |row: &Row| OutRow {
        id: row.id.clone(),
        path: row.path.clone(),
        title: row.shown_title().to_string(),
        line: row.task.as_ref().map(|task| task.line),
        hash: row.task.as_ref().map(|task| task.hash.clone()),
        done: row.task.as_ref().map(|task| task.done),
        values: query.show.iter().map(|name| row.get(name).json()).collect(),
    };
    let groups = match &query.group {
        None => vec![Group {
            key: None,
            rows: rows.iter().map(out_row).collect(),
        }],
        Some(name) => {
            let mut keyed: Vec<(Val, Vec<OutRow>)> = Vec::new();
            for row in &rows {
                let key = row.get(name);
                match keyed.iter_mut().find(|(seen, _)| *seen == key) {
                    Some((_, list)) => list.push(out_row(row)),
                    None => keyed.push((key, vec![out_row(row)])),
                }
            }
            keyed.sort_by(|a, b| order(&a.0, &b.0));
            keyed
                .into_iter()
                .map(|(key, rows)| Group {
                    key: Some(key.json()),
                    rows,
                })
                .collect()
        }
    };
    Ok(Output {
        from: if query.tasks { "tasks" } else { "notes" },
        columns: query.show.clone(),
        groups,
        total,
    })
}

fn object(json: &str) -> Map<String, Value> {
    match serde_json::from_str(json) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

fn load(conn: &Connection, db: &str, access: &Access, query: &Query) -> Result<Vec<Row>> {
    let filter = query.from.doc_filter();
    let (grant, grant_args) = access.sql();
    let mut args = filter.args.clone();
    args.extend(grant_args);
    let clauses = &filter.clauses;
    let sql = if query.tasks {
        // A block lists open tasks unless its where names done
        let named = query.filter_fields();
        let open = if named.contains("done") || named.contains("completed") {
            ""
        } else {
            " AND t.done = 0"
        };
        format!(
            "SELECT d.id, d.path, d.title, d.props, t.note_tags, t.line, t.hash, t.heading, t.text, t.done, t.due, t.tags
             FROM tasks t JOIN docs d ON d.id = t.doc_id
             WHERE d.status IN ('active', 'stale') AND d.type != 'session'{open}{clauses}{grant}
             LIMIT {}",
            SCAN_MAX + 1
        )
    } else {
        format!(
            "SELECT d.id, d.path, d.title, d.props,
                    (SELECT group_concat(g.tag, ' ') FROM doc_tags g WHERE g.doc_id = d.id)
             FROM docs d
             WHERE d.status IN ('active', 'stale') AND d.type != 'session'{clauses}{grant}
             LIMIT {}",
            SCAN_MAX + 1
        )
    };
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(&args), |row| {
        let tags: Option<String> = row.get(4)?;
        let task = if query.tasks {
            let tags: String = row.get(11)?;
            Some(TaskRow {
                line: row.get(5)?,
                hash: row.get(6)?,
                heading: row.get(7)?,
                text: row.get(8)?,
                done: row.get(9)?,
                due: row.get(10)?,
                tags: tags.split_whitespace().map(str::to_string).collect(),
            })
        } else {
            None
        };
        Ok(Row {
            id: format!("{db}:{}", row.get::<_, i64>(0)?),
            path: row.get(1)?,
            title: row.get(2)?,
            props: object(&row.get::<_, String>(3)?),
            tags: tags
                .unwrap_or_default()
                .split_whitespace()
                .map(str::to_string)
                .collect(),
            mtime: None,
            task,
        })
    })?;
    let rows = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    if rows.len() > SCAN_MAX {
        return Err(bad(format!(
            "from matches more than {SCAN_MAX} rows, narrow it with path: or tag:"
        )));
    }

    Ok(rows)
}

fn load_host(conn: &Connection, db: &str, access: &Access, path: &str) -> Result<Option<Row>> {
    let (grant, mut args) = access.sql();
    args.insert(0, path.to_string());
    let sql = format!(
        "SELECT d.id, d.path, d.title, d.props,
                (SELECT group_concat(g.tag, ' ') FROM doc_tags g WHERE g.doc_id = d.id)
         FROM docs d WHERE d.path = ?{grant}"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query_map(rusqlite::params_from_iter(&args), |row| {
        let tags: Option<String> = row.get(4)?;
        Ok(Row {
            id: format!("{db}:{}", row.get::<_, i64>(0)?),
            path: row.get(1)?,
            title: row.get(2)?,
            props: object(&row.get::<_, String>(3)?),
            tags: tags
                .unwrap_or_default()
                .split_whitespace()
                .map(str::to_string)
                .collect(),
            mtime: None,
            task: None,
        })
    })?;
    Ok(rows.next().transpose()?)
}

fn file_mtime(config: &Config, path: &str) -> Option<String> {
    let (name, rel) = path.split_once('/')?;
    let file = config.source_named(name)?.path.join(rel);
    let modified = fs::metadata(file).ok()?.modified().ok()?;
    let secs = modified.duration_since(UNIX_EPOCH).ok()?.as_secs();
    let stamp = clock::format_utc(secs);
    Some(stamp.trim_end_matches('Z').to_string())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::*;
    use crate::store::db::Writer;
    use crate::{config, serve::render, store::acl, upkeep::ingest};

    #[test]
    fn a_block_parses_every_key() {
        let query = parse(
            "from: tag:project path:work/\nwhere: status != done and (due <= today or not archived)\nsort: due asc, file.name desc\ngroup: status\nshow: file, status, due\nlimit: 50\n",
        )
        .unwrap();
        assert!(!query.tasks);
        assert_eq!(
            query.sort,
            [("due".into(), false), ("file.name".into(), true)]
        );
        assert_eq!(query.group.as_deref(), Some("status"));
        assert_eq!(query.show, ["file", "status", "due"]);
        assert_eq!(query.limit, 50);
        assert!(parse("from: tasks tag:work").unwrap().tasks);
    }

    #[test]
    fn a_bad_block_says_which_line_and_why() {
        let err = |text: &str| parse(text).unwrap_err().to_string();
        assert_eq!(
            err("from: notes\nfrom: tasks"),
            "line 2: from is given twice"
        );
        assert!(err("select: *").contains("unknown key select"));
        assert!(err("where: (a = b").contains("not closed"));
        assert!(err("where: a = ").contains("ends too early"));
        assert!(err("limit: 0").contains("limit is a number"));
        assert!(err("from: deploy").contains("from takes"));
        assert!(err("sort: due sideways").contains("asc or desc"));
        assert!(err("just text").contains("expected key: value"));
    }

    #[test]
    fn comparisons_read_dates_numbers_lists_and_empty_values() {
        let s = |text: &str| Val::Str(text.into());
        assert!(holds(&s("2026-10-31T09:00"), Op::Le, &s("2026-10-31")));
        assert!(holds(&s("2026-10-30"), Op::Lt, &s("2026-10-31")));
        assert!(holds(&Val::Num(10.0), Op::Gt, &s("9")));
        assert!(holds(&s("Done"), Op::Eq, &s("done")));
        assert!(holds(&Val::Null, Op::Ne, &s("done")));
        assert!(!holds(&Val::Null, Op::Lt, &s("2026-10-31")));
        let tags = Val::List(vec![s("a"), s("b")]);
        assert!(holds(&tags, Op::Contains, &s("b")));
        assert!(holds(&tags, Op::Eq, &s("a")));
        assert!(!holds(&tags, Op::Ne, &s("a")));
        assert_eq!(shift("2026-10-31", 1), "2026-11-01");
        assert_eq!(shift("2024-03-01", -1), "2024-02-29");
    }

    struct Tree {
        config: Config,
        _writer: Writer,
        _dir: tempfile::TempDir,
    }

    const ACL: &str = r#"
        [client.agent]
        grants = [
          { scope = "global", perm = "read" },
          { scope = "project", project = "shop", perm = "read" },
        ]
    "#;

    fn write(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    impl Tree {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let vault = dir.path().join("vault");
            let data = dir.path().join("data");
            fs::create_dir_all(&data).unwrap();
            let notes = [
                (
                    "work/alpha.md",
                    "---\ntitle: Alpha\ntags: [project]\nstatus: active\ndue: 2026-11-10\n---\n\n- [ ] alpha step due:2000-01-02\n- [x] alpha done\n",
                ),
                (
                    "work/beta.md",
                    "---\ntitle: Beta\ntags: [project]\nstatus: paused\ndue: 2026-11-01\n---\n\nBeta.\n",
                ),
                (
                    "work/gamma.md",
                    "---\ntitle: Gamma\ntags: [project]\nstatus: done\ndue: 2026-10-01\n---\n\nGamma.\n",
                ),
                (
                    "work/delta.md",
                    "---\ntitle: Delta\ntags: [project]\nstatus: active\ndue: 2026-10-20\n---\n\nDelta.\n",
                ),
                (
                    "other/epsilon.md",
                    "---\ntitle: Epsilon\ntags: [project]\nstatus: active\n---\n\n- [ ] epsilon step\n",
                ),
                (
                    "personal/diary.md",
                    "---\ntitle: Diary\nscope: personal\ntags: [project]\nstatus: active\n---\n\n- [ ] call the bank due:2000-01-01\n",
                ),
                (
                    "work/board.md",
                    "---\ntitle: Board\nstatus: active\n---\n\n```query\nfrom: tag:project\nwhere: status = this.status\n```\n",
                ),
            ];
            for (rel, text) in notes {
                write(&vault.join(rel), text);
            }
            let config = config::parse(&format!(
                r#"
                vault = "{vault}"
                data_dir = "{data}"
                [[sources]]
                name = "vault"
                path = "{vault}"
                glob = "**/*.md"
                scope = "global"
                read_only = false
                "#,
                vault = vault.display(),
                data = data.display(),
            ))
            .unwrap();
            let writer = Writer::spawn_configured(&config, None, None, None).unwrap();
            ingest::ingest(&config, &writer).unwrap();
            Self {
                config,
                _writer: writer,
                _dir: dir,
            }
        }
    }

    fn agent() -> Access {
        acl::parse(ACL).unwrap().access_for("agent")
    }

    fn titles(out: &Output) -> Vec<Vec<String>> {
        out.groups
            .iter()
            .map(|group| group.rows.iter().map(|row| row.title.clone()).collect())
            .collect()
    }

    const BLOCK: &str = "from: tag:project path:work/\nwhere: status != done and due <= 2026-11-05\nsort: due asc\ngroup: status\nshow: file, status, due\nlimit: 50\n";

    #[test]
    fn a_block_sorts_groups_and_renders_the_fixture_rows() {
        let tree = Tree::new();
        let out = run(&tree.config, &Access::all(), BLOCK, None).unwrap();
        assert_eq!(out.columns, ["file", "status", "due"]);
        assert_eq!(out.total, 2);
        let keys: Vec<_> = out.groups.iter().map(|group| group.key.clone()).collect();
        assert_eq!(
            keys,
            [Some(Value::from("active")), Some(Value::from("paused"))]
        );
        assert_eq!(titles(&out), [vec!["Delta"], vec!["Beta"]]);
        assert_eq!(
            out.groups[0].rows[0].values,
            [
                Value::from("Delta"),
                Value::from("active"),
                Value::from("2026-10-20")
            ]
        );

        let note = format!("# Board\n\n```query\n{BLOCK}```\n");
        let all = Access::all();
        let links =
            crate::serve::render::DocLinks::new(&tree.config, &all, "vault/work/board.md").unwrap();
        let html = render::markdown(&note, &links);
        assert!(html.contains("<table class=\"query\">"), "{html}");
        assert!(html.contains("<h4 class=\"query-group\">active"), "{html}");
        let delta = html.find(">Delta</a>").unwrap();
        let beta = html.find(">Beta</a>").unwrap();
        assert!(delta < beta, "{html}");
        assert!(!html.contains("Gamma") && !html.contains("Alpha"), "{html}");
    }

    #[test]
    fn from_tasks_lists_open_tasks_from_the_task_index() {
        let tree = Tree::new();
        let out = run(
            &tree.config,
            &Access::all(),
            "from: tasks\nsort: due asc",
            None,
        )
        .unwrap();
        assert_eq!(out.from, "tasks");
        assert_eq!(out.columns, ["task", "due", "file"]);
        let texts: Vec<&Value> = out.groups[0]
            .rows
            .iter()
            .map(|row| &row.values[0])
            .collect();
        assert_eq!(
            texts,
            [
                "call the bank due:2000-01-01",
                "alpha step due:2000-01-02",
                "epsilon step"
            ]
        );
        assert!(out.groups[0].rows.iter().all(|row| row.done == Some(false)));

        let all = run(
            &tree.config,
            &Access::all(),
            "from: tasks path:work/\nwhere: done = true",
            None,
        )
        .unwrap();
        assert_eq!(titles(&all), [vec!["Alpha"]]);
        assert_eq!(all.groups[0].rows[0].values[0], Value::from("alpha done"));
    }

    #[test]
    fn a_viewer_without_personal_access_sees_no_personal_rows() {
        let tree = Tree::new();
        let owner = run(&tree.config, &Access::all(), "from: tag:project", None).unwrap();
        assert!(titles(&owner)[0].contains(&"Diary".to_string()));
        for block in [
            "from: tag:project",
            "from: tasks",
            "where: status = active",
            "group: status",
        ] {
            let out = run(&tree.config, &agent(), block, None).unwrap();
            for group in &out.groups {
                for row in &group.rows {
                    assert!(!row.id.starts_with("personal:"), "{block}: {row:?}");
                    assert_ne!(row.title, "Diary", "{block}");
                }
            }
            assert!(out.total > 0, "{block}");
        }
    }

    #[test]
    fn this_reads_the_host_note() {
        let tree = Tree::new();
        let block = "from: tag:project path:work/\nwhere: status = this.status";
        let out = run(
            &tree.config,
            &Access::all(),
            block,
            Some("vault/work/board.md"),
        )
        .unwrap();
        assert_eq!(titles(&out), [vec!["Alpha", "Delta"]]);
        let err = run(&tree.config, &Access::all(), block, None).unwrap_err();
        assert!(err.to_string().contains("this."), "{err}");
    }

    #[test]
    fn a_syntax_error_renders_its_message_in_place_of_the_table() {
        let tree = Tree::new();
        let all = Access::all();
        let links =
            crate::serve::render::DocLinks::new(&tree.config, &all, "vault/work/board.md").unwrap();
        let note = "Before\n\n```query\nwhere: (status = <done>\n```\n\nAfter\n";
        let html = render::markdown(note, &links);
        assert!(
            html.contains(
                "<div class=\"query-error\" role=\"alert\"><strong>query:</strong> line 1:"
            ),
            "{html}"
        );
        assert!(html.contains("&lt;done&gt;"), "{html}");
        assert!(!html.contains("<done>"), "{html}");
        assert!(html.contains("<p>After</p>"), "{html}");
    }
}
