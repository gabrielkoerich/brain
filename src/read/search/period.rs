use crate::clock;
use crate::config::SESSIONS;
use crate::store::filters::Filters;

/// The first and last day, as days since 1970, that a query's time words name, and the query
/// without them, in English and Portuguese. Days count in UTC, so each span reaches one day
/// further back for a zone behind UTC
pub(super) fn period(query: &str, today: i64) -> Option<(i64, i64, String)> {
    let lower = query.to_lowercase();
    let monday = today - (today + 3).rem_euclid(7);
    let day_of_month: i64 = clock::format_day(today).get(8..10)?.parse().ok()?;
    let month_start = today - (day_of_month - 1);
    let spans: [(&[&str], i64, i64); 6] = [
        (
            &["this week", "esta semana", "essa semana"],
            monday - 1,
            today,
        ),
        (&["last week", "semana passada"], monday - 8, monday - 1),
        (
            &["this month", "este mês", "este mes", "esse mês"],
            month_start - 1,
            today,
        ),
        (&["yesterday", "ontem"], today - 2, today - 1),
        (&["today", "hoje"], today - 1, today),
        (
            &[
                "recent", "recentes", "recente", "latest", "últimos", "ultimos",
            ],
            today - 14,
            today,
        ),
    ];
    for (words, first, last) in spans {
        for word in words {
            if let Some(at) = find_word(&lower, word) {
                let rest = format!("{}{}", &lower[..at], &lower[at + word.len()..]);
                return Some((first, last, rest));
            }
        }
    }
    None
}

/// The period a query names, except in a search of sessions alone, where "last week" may mean a
/// week in the conversation, not the calendar's
pub(super) fn named_period(query: &str, filters: &Filters) -> Option<(i64, i64, String)> {
    if filters.source.as_deref() == Some(SESSIONS) {
        return None;
    }
    period(query, clock::today())
}

/// Where `word` starts in `text` with no letter or digit right before or after it
fn find_word(text: &str, word: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(found) = text[from..].find(word) {
        let at = from + found;
        let end = at + word.len();
        let before = text[..at].chars().next_back();
        let after = text[end..].chars().next();
        if !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric) {
            return Some(at);
        }
        from = end;
    }
    None
}

/// The ISO week of a day, as `2026-W45`
pub(super) fn iso_week(day: i64) -> Option<String> {
    let thursday = day - (day + 3).rem_euclid(7) + 3;
    let year = clock::format_day(thursday).get(0..4)?.to_string();
    let jan_first = clock::parse_day(&format!("{year}-01-01"))?;
    Some(format!("{year}-W{:02}", (thursday - jan_first) / 7 + 1))
}

/// The days a file name covers: its first `YYYY-MM-DD`, or the Monday to Sunday of a `YYYY-Www`
pub(super) fn named_span(file: &str) -> Option<(i64, i64)> {
    let bytes = file.as_bytes();
    for at in 0..bytes.len().saturating_sub(7) {
        // `at` walks bytes, and inside a letter such as "ã" no slice starts
        let Some(rest) = file.get(at..) else {
            continue;
        };
        if let Some(day) = rest.get(..10).and_then(clock::parse_day) {
            return Some((day, day));
        }
        let Some(week) = rest.get(..8) else {
            continue;
        };
        if week.as_bytes()[4] == b'-' && week.as_bytes()[5] == b'W' {
            let year: i64 = week.get(..4)?.parse().ok()?;
            let number: i64 = week.get(6..8)?.parse().ok()?;
            let jan_fourth = clock::parse_day(&format!("{year:04}-01-04"))?;
            let first_monday = jan_fourth - (jan_fourth + 3).rem_euclid(7);
            let monday = first_monday + (number - 1) * 7;
            return Some((monday, monday + 6));
        }
    }
    None
}

#[cfg(test)]
mod tests {

    use super::{iso_week, named_span, period};
    use crate::clock;

    #[test]
    fn time_words_name_a_span_of_days_and_leave_the_other_words() {
        // 2026-11-10 is a Tuesday
        let today = clock::parse_day("2026-11-10").unwrap();
        let day = |text: &str| clock::parse_day(text).unwrap();
        let span = |query: &str| {
            period(query, today).map(|(first, last, rest)| (first, last, rest.trim().to_string()))
        };
        assert_eq!(
            span("today journal"),
            Some((day("2026-11-09"), today, "journal".into()))
        );
        assert_eq!(
            span("Today's plans"),
            Some((day("2026-11-09"), today, "'s plans".into()))
        );
        assert_eq!(
            span("this week plans"),
            Some((day("2026-11-08"), today, "plans".into()))
        );
        assert_eq!(
            span("semana passada"),
            Some((day("2026-11-01"), day("2026-11-08"), String::new()))
        );
        assert_eq!(
            span("recent retrospectives").map(|s| s.0),
            Some(day("2026-10-27"))
        );
        assert_eq!(span("this month").map(|s| s.0), Some(day("2026-10-31")));
        assert_eq!(
            span("hoje"),
            Some((day("2026-11-09"), today, String::new()))
        );
        assert_eq!(span("todayish notes"), None);
        assert_eq!(span("plan 2026"), None);
    }

    #[test]
    fn a_file_name_dates_a_note_by_its_day_or_its_iso_week() {
        let day = |text: &str| clock::parse_day(text).unwrap();
        assert_eq!(
            named_span("2026-11-10-daily-plan.md"),
            Some((day("2026-11-10"), day("2026-11-10")))
        );
        assert_eq!(
            named_span("2026-W45-weekly-review.md"),
            Some((day("2026-11-02"), day("2026-11-08")))
        );
        assert_eq!(named_span("acme.md"), None);
        assert_eq!(iso_week(day("2026-11-10")).as_deref(), Some("2026-W46"));
        assert_eq!(iso_week(day("2027-01-01")).as_deref(), Some("2026-W53"));
    }

    #[test]
    fn a_file_name_with_an_accent_before_its_date_is_still_dated() {
        let day = |text: &str| clock::parse_day(text).unwrap();
        assert_eq!(
            named_span("reunião-2026-11-03.md"),
            Some((day("2026-11-03"), day("2026-11-03")))
        );
        assert_eq!(
            named_span("revisão-2026-W45.md"),
            Some((day("2026-11-02"), day("2026-11-08")))
        );
        assert_eq!(named_span("reunião.md"), None);
        assert_eq!(named_span("ação-é-só-ç.md"), None);
    }
}
