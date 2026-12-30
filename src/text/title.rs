use pulldown_cmark::{Event, Parser, Tag, TagEnd};

use super::section;
use crate::clock::{format_day, parse_day};

/// Names an editor gives a note nobody named, in English and Portuguese
const PLACEHOLDERS: [&str; 4] = ["untitled", "new note", "sem titulo", "nota sem titulo"];
const COPIES: [&str; 2] = ["copy", "copia"];
const WORDS: usize = 8;
/// A block with this many words is a title of its own, a shorter one goes on into the next block
const ENOUGH: usize = 3;
const MAX_CHARS: usize = 60;
/// The words are near the top, so a long note is not parsed for them
const HEAD_BYTES: usize = 4096;
const ID_DIGITS: usize = 16;

/// Whether a file name says nothing about its note: a placeholder, a time stamp or an id. A bare
/// date is the name of a daily note
pub(crate) fn is_placeholder(stem: &str) -> bool {
    // macOS can write `í` as two characters
    let name: String = stem
        .trim()
        .to_lowercase()
        .chars()
        .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
        .map(|c| match c {
            'í' => 'i',
            'ó' => 'o',
            c => c,
        })
        .collect();
    let trim = |name: &str| {
        name.trim_end_matches(|c: char| c.is_ascii_digit() || " -_().".contains(c))
            .to_string()
    };
    let mut bare = trim(&name);
    for copy in COPIES {
        if let Some(rest) = bare.strip_suffix(copy) {
            bare = trim(rest);
        }
    }
    if name.is_empty() || PLACEHOLDERS.contains(&bare.as_str()) {
        return true;
    }

    let packed: String = name.chars().filter(|c| !" -_.:".contains(*c)).collect();
    let is_id = packed.len() >= ID_DIGITS
        && packed.chars().all(|c| c.is_ascii_hexdigit())
        && packed.chars().any(|c| c.is_ascii_digit())
        && packed.chars().any(|c| c.is_ascii_alphabetic());
    is_id || is_time(&packed)
}

/// A valid date and time to the minute or finer, so a phone number or an address is a name
fn is_time(packed: &str) -> bool {
    let digits: String = packed.chars().filter(|c| !matches!(c, 't' | 'z')).collect();
    if digits.len() < 12 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }

    let below = |from: usize, limit: u32| {
        digits
            .get(from..from + 2)
            .is_none_or(|part| part.parse::<u32>().is_ok_and(|n| n < limit))
    };
    // Two dates are a range, and a time read as one gives a year long past
    let range = digits
        .get(8..16)
        .and_then(day_of)
        .is_some_and(|day| day.as_str() > "1900");
    !range && day_of(&digits).is_some() && below(8, 24) && below(10, 60) && below(12, 60)
}

/// The first words of a note's text, with no heading, markup, code or link target
pub(crate) fn first_words(body: &str) -> String {
    let mut end = body.len().min(HEAD_BYTES);
    while !body.is_char_boundary(end) {
        end -= 1;
    }

    let mut text = String::new();
    let mut hidden = 0_usize;
    let count = |text: &str| text.split_whitespace().count();
    for event in Parser::new_ext(&body[..end], section::options()) {
        match event {
            Event::Start(
                Tag::CodeBlock(_) | Tag::HtmlBlock | Tag::Image { .. } | Tag::Heading { .. },
            ) => hidden += 1,
            Event::End(
                TagEnd::CodeBlock | TagEnd::HtmlBlock | TagEnd::Image | TagEnd::Heading(_),
            ) => {
                hidden = hidden.saturating_sub(1);
            }
            Event::Text(part) | Event::Code(part) if hidden == 0 => text.push_str(&part),
            Event::SoftBreak | Event::HardBreak => text.push(' '),
            Event::End(TagEnd::Paragraph | TagEnd::Item | TagEnd::TableCell) => {
                if count(&text) >= ENOUGH {
                    break;
                }
                text.push(' ');
            }
            _ => {}
        }
        if count(&text) > WORDS {
            break;
        }
    }

    let mut out = String::new();
    // A `^id` at the end of a block names it and is no word of it
    for word in text
        .split_whitespace()
        .filter(|word| !word.starts_with('^'))
        .take(WORDS)
    {
        let space = usize::from(!out.is_empty());
        if out.chars().count() + space + word.chars().count() > MAX_CHARS {
            if out.is_empty() {
                out.extend(word.chars().take(MAX_CHARS));
            }
            break;
        }
        if space == 1 {
            out.push(' ');
        }
        out.push_str(word);
    }
    out.trim_end_matches([',', ';', ':', '.']).to_string()
}

/// The day a time stamp starts with, such as `2026-12-30T10:15:00Z` or `20261230101500`
pub(crate) fn day_of(stamp: &str) -> Option<String> {
    let stamp = stamp.trim();
    let dashed = match stamp.get(..8) {
        Some(day) if day.bytes().all(|b| b.is_ascii_digit()) => {
            format!("{}-{}-{}", &day[..4], &day[4..6], &day[6..])
        }
        _ => stamp.to_string(),
    };
    // A day such as February 31 parses and would roll over
    parse_day(&dashed)
        .map(format_day)
        .filter(|day| dashed.starts_with(day.as_str()))
}

/// `day` and `words` as one title, or the one that is there
pub(crate) fn dated(day: &str, words: &str) -> String {
    match (day.is_empty(), words.is_empty()) {
        (false, false) => format!("{day} · {words}"),
        (false, true) => day.to_string(),
        (true, _) => words.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::{dated, day_of, first_words, is_placeholder};

    #[test]
    fn only_a_name_that_says_nothing_is_a_placeholder() {
        for stem in [
            "Untitled",
            "untitled 3",
            "Untitled-2",
            "Untitled (1)",
            "Sem título 4",
            "Sem ti\u{301}tulo",
            "Untitled (copy)",
            "Untitled copy 2",
            "2026-12-30 101500-2",
            "New note",
            "2026-12-30 101500",
            "2026-12-30T10-15-00Z",
            "2026-12-30T10-15-12-123Z",
            "202612301015",
            "3f2b8c1e-9a4d-4c55-8e21-0b7d9a6c1f10",
        ] {
            assert!(is_placeholder(stem), "{stem}");
        }
        for stem in [
            "Barcelona trip",
            "untitled-note",
            "2026-12-30",
            "2026-12-30-daily",
            "20261230",
            "2026-W52",
            "2026",
            "facade",
            "decade-2020",
            "a1b2c3d",
            "New notebook",
            "copy",
            "192.168.100.100",
            "5511987654321",
            "2026-12-30-2026-12-31",
            "2026-12-30-01",
        ] {
            assert!(!is_placeholder(stem), "{stem}");
        }
    }

    #[test]
    fn the_first_words_hold_no_markup() {
        for (body, want) in [
            (
                "Call **the** accountant about the tax form before Friday noon",
                "Call the accountant about the tax form before",
            ),
            (
                "- [ ] milk\n- [ ] eggs\n- [ ] bread\n- [ ] tea\n",
                "milk eggs bread",
            ),
            (
                "See [the plan](https://example.com/x) and [[shop/public|shop]].",
                "See the plan and shop",
            ),
            (
                "```\nlet x = 1;\n```\n\n![shot](a.png)\n\nThe fix, at last ^abc",
                "The fix, at last",
            ),
            (
                "<!-- hidden -->\n\n> quoted words come first\n",
                "quoted words come first",
            ),
            ("Ligar para o João amanhã\n", "Ligar para o João amanhã"),
            (
                "Short\n\nThen a longer block\n",
                "Short Then a longer block",
            ),
            ("\n\n", ""),
        ] {
            assert_eq!(first_words(body), want, "{body}");
        }
        assert_eq!(first_words(&"é".repeat(5000)).chars().count(), 60);
    }

    #[test]
    fn a_day_comes_from_any_stamp_and_a_title_from_what_is_there() {
        for stamp in [
            "2026-12-30",
            "2026-12-30T10:15:00Z",
            "20261230101500",
            "2026-12-30 101500",
        ] {
            assert_eq!(day_of(stamp).as_deref(), Some("2026-12-30"), "{stamp}");
        }
        for stamp in [
            "",
            "Untitled 3",
            "3f2b8c1e",
            "20269930101500",
            "2026-02-31 101500",
            "é",
        ] {
            assert_eq!(day_of(stamp), None, "{stamp}");
        }
        assert_eq!(dated("2026-12-30", "Call them"), "2026-12-30 · Call them");
        assert_eq!(dated("2026-12-30", ""), "2026-12-30");
        assert_eq!(dated("", "Call them"), "Call them");
    }
}
