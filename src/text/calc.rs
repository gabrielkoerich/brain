//! Built into the server and, through `calc-wasm`, into the editor's wasm module, so it uses
//! nothing but `fend-core` outside the parts marked for the server

#[cfg(not(target_family = "wasm"))]
use std::collections::HashMap;
#[cfg(not(target_family = "wasm"))]
use std::path::Path;
use std::sync::Arc;
#[cfg(not(target_family = "wasm"))]
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
#[cfg(not(target_family = "wasm"))]
use std::time::Instant;
#[cfg(not(target_family = "wasm"))]
use std::{error, fs};

#[cfg(not(target_family = "wasm"))]
use anyhow::{Context as _, Result};
use fend_core::{Context, CustomUnitAttribute, Interrupt};
#[cfg(not(target_family = "wasm"))]
use fend_core::{ExchangeRateFnV2, ExchangeRateFnV2Options};
#[cfg(not(target_family = "wasm"))]
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

#[cfg(not(target_family = "wasm"))]
use crate::clock;

/// The time one line may take
pub const LINE_LIMIT: Duration = Duration::from_millis(50);

/// Rates older than this many days show a warning
#[cfg(not(target_family = "wasm"))]
pub const STALE_DAYS: i64 = 3;

/// What a currency line shows when no rates file loaded
pub const NO_RATES: &str = "rates not available";

/// The currencies of the ECB feed. Until rates load they are plain units, so `3,000 BRL` works and
/// a conversion between two of them fails
const CURRENCIES: &[&str] = &[
    "AUD", "BGN", "BRL", "CAD", "CHF", "CNY", "CZK", "DKK", "EUR", "GBP", "HKD", "HUF", "IDR",
    "ILS", "INR", "ISK", "JPY", "KRW", "MXN", "MYR", "NOK", "NZD", "PHP", "PLN", "RON", "SEK",
    "SGD", "THB", "TRY", "USD", "ZAR",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineKind {
    /// No content after comment stripping
    Blank,
    /// The whole line is a comment
    Comment,
    /// Not math, kept as written
    Text,
    /// A value, or an assignment that shows the assigned value
    Value,
    /// Looks like math and failed
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    /// The line as written
    pub source: String,
    pub kind: LineKind,
    /// The result for `Value`, the message for `Error`
    pub output: Option<String>,
    /// The date of the rates this result used, when it used any
    pub rate_date: Option<String>,
    /// The rates are more than `STALE_DAYS` old
    pub stale: bool,
}

/// The contents of `rates.json`, as the host timer writes it
#[cfg(not(target_family = "wasm"))]
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct Rates {
    /// `YYYY-MM-DD`
    pub date: String,
    /// The currency the rates are quoted against
    pub base: String,
    pub rates: HashMap<String, f64>,
}

#[cfg(not(target_family = "wasm"))]
impl Rates {
    /// A missing or invalid file is an error, and the caller then runs without rates
    pub fn load(path: &Path) -> Result<Self> {
        let text =
            fs::read_to_string(path).with_context(|| format!("read rates {}", path.display()))?;
        let rates: Self = serde_json::from_str(&text)
            .with_context(|| format!("parse rates {}", path.display()))?;
        rates.date_days().context("rates date must be YYYY-MM-DD")?;
        Ok(rates)
    }

    fn date_days(&self) -> Option<i64> {
        let mut parts = self.date.split('-');
        let year = parts.next()?.parse().ok()?;
        let month: u32 = parts.next()?.parse().ok()?;
        let day: u32 = parts.next()?.parse().ok()?;
        if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
            return None;
        }
        Some(clock::days_from_civil(year, month, day))
    }

    /// Whether the rates are more than `STALE_DAYS` days older than `now_secs`
    pub fn is_stale(&self, now_secs: u64) -> bool {
        let today = i64::try_from(now_secs / 86_400).unwrap_or(0);
        self.date_days()
            .is_none_or(|date| today - date > STALE_DAYS)
    }
}

#[cfg(not(target_family = "wasm"))]
struct RatesHandler {
    base: String,
    rates: HashMap<String, f64>,
    used: Arc<AtomicBool>,
}

#[cfg(not(target_family = "wasm"))]
impl ExchangeRateFnV2 for RatesHandler {
    fn relative_to_base_currency(
        &self,
        currency: &str,
        _options: &ExchangeRateFnV2Options,
    ) -> Result<f64, Box<dyn error::Error + Send + Sync + 'static>> {
        self.used.store(true, Ordering::Relaxed);
        if currency.eq_ignore_ascii_case(&self.base) {
            return Ok(1.0);
        }
        self.rates
            .get(&currency.to_ascii_uppercase())
            .copied()
            .ok_or_else(|| format!("no rate for {currency}").into())
    }
}

/// Milliseconds from a fixed start
#[cfg(not(target_family = "wasm"))]
fn now_ms() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64() * 1000.0
}

/// `Instant` panics in wasm, so the page passes `performance.now()` in
#[cfg(target_family = "wasm")]
fn now_ms() -> f64 {
    #[link(wasm_import_module = "env")]
    unsafe extern "C" {
        fn now() -> f64;
    }
    unsafe { now() }
}

struct Deadline(f64);

impl Interrupt for Deadline {
    fn should_interrupt(&self) -> bool {
        now_ms() >= self.0
    }
}

/// One evaluation context. Variables stay defined from one block to the next.
pub struct Calc {
    ctx: Context,
    results: u32,
    /// The rate date and staleness, when rates loaded
    rates: Option<(String, bool)>,
    rates_used: Arc<AtomicBool>,
}

impl Default for Calc {
    fn default() -> Self {
        Self::new()
    }
}

impl Calc {
    /// A context with no rates, where currencies are plain units
    pub fn new() -> Self {
        let mut ctx = Context::new();
        ctx.disable_rng();
        for code in CURRENCIES {
            ctx.define_custom_unit_v1(code, code, "!", &CustomUnitAttribute::None);
        }
        Self {
            ctx,
            results: 0,
            rates: None,
            rates_used: Arc::new(AtomicBool::new(false)),
        }
    }

    /// With rates, the currencies convert and a result shows the rate date. `now_secs` decides
    /// whether the rates are stale
    #[cfg(not(target_family = "wasm"))]
    pub fn with_rates(rates: Option<Rates>, now_secs: u64) -> Self {
        let Some(rates) = rates else {
            return Self::new();
        };
        let mut ctx = Context::new();
        ctx.disable_rng();
        let rates_used = Arc::new(AtomicBool::new(false));
        let info = (rates.date.clone(), rates.is_stale(now_secs));
        ctx.set_exchange_rate_handler_v2(RatesHandler {
            base: rates.base,
            rates: rates.rates,
            used: Arc::clone(&rates_used),
        });
        Self {
            ctx,
            results: 0,
            rates: Some(info),
            rates_used,
        }
    }

    /// Evaluates the lines of one block. A line that fails does not stop the next
    pub fn eval_block(&mut self, src: &str) -> Vec<Line> {
        // Hidden variables that hold the exact result of each line since the last `total`
        let mut pending: Vec<String> = Vec::new();
        let mut lines = Vec::new();
        for raw in src.lines() {
            let code = strip_comment(raw);
            if code.is_empty() {
                let kind = if raw.trim().is_empty() {
                    LineKind::Blank
                } else {
                    LineKind::Comment
                };
                lines.push(Line {
                    source: raw.to_string(),
                    kind,
                    output: None,
                    rate_date: None,
                    stale: false,
                });
                continue;
            }
            let is_total = code.eq_ignore_ascii_case("total");
            let expr = if is_total {
                if pending.is_empty() {
                    lines.push(error_line(raw, "nothing to total"));
                    continue;
                }
                pending.join(" + ")
            } else {
                code.to_string()
            };
            let is_result = !is_total && !is_assignment(code);
            let name = format!("calc_r{}", self.results + 1);
            let expr = if is_result {
                format!("{name} = {expr}")
            } else {
                expr
            };
            self.rates_used.store(false, Ordering::Relaxed);
            let outcome = self.eval(&expr);
            let used_rates = self.rates_used.load(Ordering::Relaxed);
            let line = match outcome {
                Ok(value) => {
                    if is_total {
                        pending.clear();
                    }
                    if is_result {
                        self.results += 1;
                        pending.push(name);
                    }
                    let rates = self.rates.as_ref().filter(|_| used_rates);
                    Line {
                        source: raw.to_string(),
                        kind: LineKind::Value,
                        output: Some(value),
                        rate_date: rates.map(|(date, _)| date.clone()),
                        stale: rates.is_some_and(|(_, stale)| *stale),
                    }
                }
                Err(_) if self.rates.is_none() && !is_total && mentions_currency(code) => {
                    error_line(raw, NO_RATES)
                }
                Err(_) if !is_total && !looks_like_math(code) => Line {
                    source: raw.to_string(),
                    kind: LineKind::Text,
                    output: None,
                    rate_date: None,
                    stale: false,
                },
                Err(message) => error_line(raw, &message),
            };
            lines.push(line);
        }
        lines
    }

    fn eval(&mut self, expr: &str) -> Result<String, String> {
        let deadline = Deadline(now_ms() + LINE_LIMIT.as_secs_f64() * 1000.0);
        let result = fend_core::evaluate_with_interrupt(expr, &mut self.ctx, &deadline)?;
        let value = result.get_main_result().to_string();
        if value.is_empty() {
            return Err("no result".to_string());
        }
        Ok(value)
    }
}

/// Evaluates every `calc` fenced block of a note body in one context, in order
#[cfg(not(target_family = "wasm"))]
pub fn eval_note(body: &str) -> Vec<Vec<Line>> {
    eval_note_with(body, Calc::new())
}

/// Like `eval_note`, with a context the caller built, for example with rates
#[cfg(not(target_family = "wasm"))]
pub fn eval_note_with(body: &str, mut calc: Calc) -> Vec<Vec<Line>> {
    calc_blocks(body)
        .iter()
        .map(|block| calc.eval_block(block))
        .collect()
}

/// The text of every fenced block whose info string starts with `calc`
#[cfg(not(target_family = "wasm"))]
pub fn calc_blocks(body: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut current: Option<String> = None;
    for event in Parser::new_ext(body, Options::empty()) {
        match event {
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info)))
                if info.split_whitespace().next() == Some("calc") =>
            {
                current = Some(String::new());
            }
            Event::Text(text) => {
                if let Some(block) = current.as_mut() {
                    block.push_str(&text);
                }
            }
            Event::End(TagEnd::CodeBlock) => {
                if let Some(block) = current.take() {
                    blocks.push(block);
                }
            }
            _ => {}
        }
    }
    blocks
}

fn error_line(raw: &str, message: &str) -> Line {
    Line {
        source: raw.to_string(),
        kind: LineKind::Error,
        output: Some(message.to_string()),
        rate_date: None,
        stale: false,
    }
}

/// A line with an amount and a currency code or a `$`, which cannot convert without rates
fn mentions_currency(code: &str) -> bool {
    code.contains(|c: char| c.is_ascii_digit())
        && (code.contains('$')
            || code
                .split(|c: char| !c.is_ascii_alphabetic())
                .any(|word| CURRENCIES.contains(&word)))
}

/// `name = value`, where the name is letters, digits, `_` and spaces and does not start with a digit
fn is_assignment(code: &str) -> bool {
    let Some((name, value)) = code.split_once('=') else {
        return false;
    };
    name.starts_with(|c: char| c.is_alphabetic() || c == '_')
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == ' ')
        && !value.is_empty()
        && !value.starts_with('=')
}

/// Removes `//` comments and whole-line `#` comments
fn strip_comment(raw: &str) -> &str {
    let line = raw.trim();
    if line.starts_with('#') {
        return "";
    }
    match line.find("//") {
        Some(at) => line[..at].trim_end(),
        None => line,
    }
}

/// A failed line that starts with a digit or a paren, or has an operator, is a math error. Anything
/// else is prose
fn looks_like_math(code: &str) -> bool {
    code.starts_with(|c: char| c.is_ascii_digit() || c == '(')
        || code.chars().any(|c| "=+*/^%".contains(c))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::time::Instant;

    use super::*;

    fn outputs(lines: &[Line]) -> Vec<(LineKind, Option<&str>)> {
        lines
            .iter()
            .map(|l| (l.kind.clone(), l.output.as_deref()))
            .collect()
    }

    #[test]
    fn fixture_note_gives_expected_results() {
        let note = "# Budget\n\n```calc\nhosting = 300 EUR\nhosting * 12 // a year\n// a comment\nMonthly costs for the site\n1 / 0\n50 EUR\ntotal\n```\n";
        let blocks = eval_note(note);
        assert_eq!(blocks.len(), 1);
        let got = outputs(&blocks[0]);
        assert_eq!(got[0], (LineKind::Value, Some("300 EUR")));
        assert_eq!(got[1], (LineKind::Value, Some("3600 EUR")));
        assert_eq!(got[2], (LineKind::Comment, None));
        assert_eq!(got[3], (LineKind::Text, None));
        assert_eq!(got[4].0, LineKind::Error);
        assert_eq!(got[5], (LineKind::Value, Some("50 EUR")));
        assert_eq!(got[6], (LineKind::Value, Some("3650 EUR")));
    }

    #[test]
    fn total_keeps_exact_values() {
        let mut calc = Calc::new();
        let lines = calc.eval_block("1/3\n1/3\n1/3\ntotal");
        assert_eq!(lines[3].output.as_deref(), Some("1"));
    }

    #[test]
    fn prose_with_a_digit_stays_text() {
        let mut calc = Calc::new();
        let lines = calc.eval_block("Paid on the 5th");
        assert_eq!(lines[0].kind, LineKind::Text);
    }

    #[test]
    fn total_sums_results_since_the_last_total() {
        let mut calc = Calc::new();
        let lines = calc.eval_block("10\n20\ntotal\n5\ntotal");
        assert_eq!(lines[2].output.as_deref(), Some("30"));
        assert_eq!(lines[4].output.as_deref(), Some("5"));
    }

    #[test]
    fn variables_carry_across_blocks() {
        let note = "```calc\nprice = 10\n```\n\ntext\n\n```calc\nprice * 3\n```\n\n```rust\nprice * 4\n```\n";
        let blocks = eval_note(note);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[1][0].output.as_deref(), Some("30"));
    }

    #[test]
    fn a_failed_line_does_not_stop_the_next() {
        let mut calc = Calc::new();
        let lines = calc.eval_block("1 +\n2 + 2");
        assert_eq!(lines[0].kind, LineKind::Error);
        assert_eq!(lines[1].output.as_deref(), Some("4"));
    }

    #[test]
    fn assignments_are_not_results() {
        assert!(is_assignment("hosting = 300 EUR"));
        assert!(is_assignment("monthly cost=1"));
        assert!(!is_assignment("cost == 1"));
        assert!(!is_assignment("2x = 1"));
        assert!(!is_assignment("a + b = c"));
        assert!(!is_assignment("cost ="));
    }

    #[test]
    fn a_slow_line_is_interrupted() {
        let mut calc = Calc::new();
        let start = Instant::now();
        let lines = calc.eval_block("10^10^10^10\n1 + 1");
        assert_eq!(lines[0].kind, LineKind::Error);
        assert_eq!(lines[1].output.as_deref(), Some("2"));
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    const NOW: u64 = 1_793_232_061; // 2026-10-29

    fn rates_file(dir: &Path, date: &str) -> PathBuf {
        let path = dir.join("rates.json");
        let body =
            format!(r#"{{"date": "{date}", "base": "USD", "rates": {{"BRL": 5.0, "EUR": 0.9}}}}"#);
        fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn rates_convert_and_show_the_date() {
        let dir = tempfile::tempdir().unwrap();
        let rates = Rates::load(&rates_file(dir.path(), "2026-10-29")).unwrap();
        let mut calc = Calc::with_rates(Some(rates), NOW);
        let lines = calc.eval_block("$120 to BRL\n2 + 2");
        assert_eq!(lines[0].kind, LineKind::Value);
        assert!(
            lines[0].output.as_deref().unwrap().starts_with("600"),
            "{:?}",
            lines[0]
        );
        assert_eq!(lines[0].rate_date.as_deref(), Some("2026-10-29"));
        assert!(!lines[0].stale);
        assert_eq!(lines[1].rate_date, None);
    }

    #[test]
    fn rates_older_than_three_days_warn() {
        let dir = tempfile::tempdir().unwrap();
        let rates = Rates::load(&rates_file(dir.path(), "2026-10-25")).unwrap();
        let mut calc = Calc::with_rates(Some(rates), NOW);
        let lines = calc.eval_block("$120 to BRL");
        assert!(lines[0].stale);
        let rates = Rates::load(&rates_file(dir.path(), "2026-10-26")).unwrap();
        assert!(!rates.is_stale(NOW));
    }

    #[test]
    fn no_rates_file_says_rates_not_available() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Rates::load(&dir.path().join("rates.json")).is_err());
        let mut calc = Calc::new();
        let lines = calc.eval_block("$120 to BRL\n3,000 BRL");
        assert_eq!(lines[0].kind, LineKind::Error);
        assert_eq!(lines[0].output.as_deref(), Some(NO_RATES));
        assert_eq!(lines[1].output.as_deref(), Some("3000 BRL"));
    }
}
