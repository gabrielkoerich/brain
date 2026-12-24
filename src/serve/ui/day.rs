use std::fmt::Write as _;

use axum::response::Html;

use super::{Page, Side, esc, layout};
use crate::vault::daily::{Day, Month, Nav};

pub(super) fn day_links(nav: &Nav) -> String {
    let link = |day: &Option<Day>, rel: &str, arrow: &str| match day {
        Some(day) => format!(
            "<a rel=\"{rel}\" href=\"/ui/docs/{}\">{}</a>",
            esc(&day.id),
            esc(&if rel == "prev" {
                format!("{arrow} {}", day.date)
            } else {
                format!("{} {arrow}", day.date)
            })
        ),
        None => "<span></span>".to_string(),
    };
    format!(
        "<nav class=\"days\" aria-label=\"Daily notes\">{}{}</nav>",
        link(&nav.prev, "prev", "←"),
        link(&nav.next, "next", "→")
    )
}

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// The note's month, Monday first. A day with a note links to it and has a dot
pub(super) fn month_grid(month: &Month, date: &str) -> String {
    let name = MONTHS[usize::try_from(month.month)
        .expect("a u32 fits in a usize")
        .saturating_sub(1)
        % 12];
    let mut out = format!(
        "<div class=\"month\"><h2>{name} {}</h2><table><thead><tr>",
        month.year
    );
    for day in ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"] {
        let _ = write!(out, "<th>{day}</th>");
    }
    out.push_str("</tr></thead><tbody><tr>");
    let current: u32 = date[8..].parse().unwrap_or(0);
    for _ in 0..month.lead {
        out.push_str("<td></td>");
    }
    for day in 1..=month.len {
        if day > 1 && (month.lead + day - 1).is_multiple_of(7) {
            out.push_str("</tr><tr>");
        }
        let here = if day == current {
            " aria-current=\"date\""
        } else {
            ""
        };
        match month.notes.iter().find(|(n, _)| *n == day) {
            Some((_, id)) => {
                _ = write!(
                    out,
                    "<td class=\"has\"><a href=\"/ui/docs/{}\"{here}>{day}</a></td>",
                    esc(id)
                );
            }
            None => _ = write!(out, "<td><span{here}>{day}</span></td>"),
        }
    }
    out.push_str("</tr></tbody></table></div>");
    out
}

/// The notes of the open day, empty when the open note is the only one
pub(super) fn day_notes(nav: &Nav, open: &str) -> String {
    if nav.same_day.len() < 2 {
        return String::new();
    }

    let mut out = format!("<div class=\"day-notes\"><h2>{}</h2><ul>", esc(&nav.date));
    for day in &nav.same_day {
        let here = if day.id == open {
            " aria-current=\"page\""
        } else {
            ""
        };
        // A blank link has nothing to click, so an untitled note shows its path
        let title = if day.title.trim().is_empty() {
            &day.path
        } else {
            &day.title
        };
        let _ = write!(
            out,
            "<li><a href=\"/ui/docs/{}\"{here}>{}</a><span class=\"meta\">{}</span></li>",
            esc(&day.id),
            esc(title),
            esc(&day.path).replace('/', "/<wbr>")
        );
    }
    out.push_str("</ul></div>");
    out
}

/// Today has no journal note yet. The button creates it with a POST, a GET never writes
pub(crate) fn today_missing(date: &str, side: &Side) -> Html<String> {
    layout(
        &Page::new(
            "Today",
            format!(
                "<h1>Today</h1><p class=\"empty\">No note for {} yet.</p>\
<p><button type=\"button\" data-today>Create today's note</button></p>",
                esc(date)
            ),
        ),
        side,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_note_with_a_blank_title_has_a_link_to_click_in_the_day_list() {
        let day = |id: &str, path: &str, title: &str| Day {
            date: "2026-10-07".into(),
            id: id.into(),
            path: path.into(),
            title: title.into(),
        };
        let nav = Nav {
            date: "2026-10-07".into(),
            prev: None,
            next: None,
            same_day: vec![
                day("index:1", "vault/journal/2026-10-07-daily.md", "Own <day>"),
                day("index:2", "notes/journal/2026-10-07-a&b.md", " "),
            ],
            month: Month {
                year: 2026,
                month: 10,
                lead: 3,
                len: 31,
                notes: Vec::new(),
            },
        };
        let html = day_notes(&nav, "index:1");
        for want in [
            "<a href=\"/ui/docs/index:1\" aria-current=\"page\">Own &lt;day&gt;</a>",
            "<a href=\"/ui/docs/index:2\">notes/journal/2026-10-07-a&amp;b.md</a>",
        ] {
            assert!(html.contains(want), "{want}: {html}");
        }
    }
}
