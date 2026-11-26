use std::fmt::Write as _;

use axum::response::Html;

use super::{Page, Side, esc, layout};
use crate::eval::Outcome;
use crate::eval::history::Entry;

pub(crate) fn eval(outcome: Option<&Outcome>, history: &[Entry], side: &Side) -> Html<String> {
    let mut main = match outcome {
        None if history.is_empty() => {
            "<h1>Eval</h1><p class=\"empty\">No eval has been run yet.</p>".to_string()
        }
        None => "<h1>Eval</h1>".to_string(),
        Some(outcome) => eval_body(outcome),
    };
    main.push_str(&eval_history(history));
    let mut page = Page::new("Eval", main);
    page.class = "eval-page";
    layout(&page, side)
}

fn eval_body(outcome: &Outcome) -> String {
    let mut body = format!(
        "<h1>Eval</h1><p class=\"meta\">Last run {}</p>",
        esc(&outcome.ran_at)
    );
    if !outcome.failures.is_empty() {
        body.push_str("<p class=\"fail\">");
        body.push_str(&esc(&outcome.failures.join("; ")));
        body.push_str("</p>");
    }
    for report in &outcome.reports {
        let _ = write!(body, "<h2>{}</h2>", esc(&report.engine));
        body.push_str("<div class=\"metrics\">");
        for (label, value) in [
            ("queries", report.queries.to_string()),
            ("recall@10", format!("{:.3}", report.recall)),
            ("MRR", format!("{:.3}", report.mrr)),
            ("p50", format!("{:.1} ms", report.p50_ms)),
            ("p95", format!("{:.1} ms", report.p95_ms)),
        ] {
            let _ = write!(
                body,
                "<div><b>{}</b><span>{}</span></div>",
                esc(&value),
                esc(label)
            );
        }
        body.push_str("</div>");
        body.push_str("<div class=\"scroll\"><table><thead><tr><th>query</th><th>recall</th><th>ms</th><th>hits</th></tr></thead><tbody>");
        for case in &report.cases {
            let _ = write!(
                body,
                "<tr><td>{}</td><td>{:.2}</td><td>{:.1}</td><td>{}</td></tr>",
                esc(&case.query),
                case.recall,
                case.ms,
                esc(&case.hits.join(", "))
            );
        }
        body.push_str("</tbody></table></div>");
    }
    body
}

/// Each set in the order it first ran: its latest numbers, then every run oldest first
fn eval_history(history: &[Entry]) -> String {
    let mut sets: Vec<&str> = Vec::new();
    for entry in history {
        if !sets.contains(&entry.set.as_str()) {
            sets.push(&entry.set);
        }
    }
    let mut body = String::new();
    for set in sets {
        let runs: Vec<&Entry> = history.iter().filter(|entry| entry.set == set).collect();
        let mut names: Vec<&str> = Vec::new();
        for name in runs.iter().flat_map(|entry| entry.numbers.keys()) {
            if !names.contains(&name.as_str()) {
                names.push(name);
            }
        }
        let _ = write!(body, "<h2>{}</h2>", esc(set));
        if let Some(latest) = runs.last() {
            let _ = write!(
                body,
                "<p class=\"meta\">Latest run {}, {}{}</p><div class=\"metrics\">",
                esc(&latest.at),
                esc(&latest.commit),
                if latest.loaded { ", loaded" } else { "" }
            );
            for (name, value) in &latest.numbers {
                let _ = write!(
                    body,
                    "<div><b>{}</b><span>{}</span></div>",
                    esc(&history_number(name, value)),
                    esc(name)
                );
            }
            body.push_str("</div>");
        }
        body.push_str(
            "<div class=\"scroll\"><table><thead><tr><th>date</th><th>commit</th><th>set</th>",
        );
        for name in &names {
            let _ = write!(body, "<th>{}</th>", esc(name));
        }
        body.push_str("</tr></thead><tbody>");
        for run in &runs {
            let pool = run
                .pool
                .as_ref()
                .map_or(String::new(), |pool| format!(", pool {pool}"));
            let _ = write!(
                body,
                "<tr><td>{}</td><td>{}{}</td><td>{}{}</td>",
                esc(&run.at),
                esc(&run.commit),
                if run.loaded { ", loaded" } else { "" },
                esc(&run.hash),
                esc(&pool)
            );
            for name in &names {
                let value = run
                    .numbers
                    .get(*name)
                    .map_or(String::new(), |value| history_number(name, value));
                let _ = write!(body, "<td>{}</td>", esc(&value));
            }
            body.push_str("</tr>");
        }
        body.push_str("</tbody></table></div>");
    }
    body
}

/// Times as whole milliseconds, counts as whole numbers, shares to three digits
fn history_number(name: &str, value: &serde_json::Value) -> String {
    let Some(number) = value.as_f64() else {
        return value.to_string();
    };
    if name.ends_with("_ms") {
        format!("{number:.0} ms")
    } else if number.fract() == 0.0 && number.abs() > 1.0 {
        format!("{number:.0}")
    } else {
        format!("{number:.3}")
    }
}
