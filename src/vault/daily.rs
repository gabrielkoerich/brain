use anyhow::Result;
use regex::Regex;

use crate::clock::{self, civil_from_days, days_from_civil};
use crate::config::Config;
use crate::read::tree::{open_dbs, renumber};
use crate::store::acl::Access;
use crate::store::db::Writer;
use crate::store::errors::{BadQuery, Exists};
use crate::vault::edit::{self, New, Saved};
use crate::vault::write::Key;

/// One daily note, its date as `YYYY-MM-DD`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Day {
    pub date: String,
    pub id: String,
    pub path: String,
}

/// What a daily note page shows around the note
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nav {
    pub date: String,
    pub prev: Option<Day>,
    pub next: Option<Day>,
    pub month: Month,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Month {
    pub year: i32,
    pub month: u32,
    /// Blank cells before the 1st, Monday first
    pub lead: u32,
    pub len: u32,
    /// Day of the month and the id of its first note, in day order
    pub notes: Vec<(u32, String)>,
}

/// The source the daily folder is in
pub fn source(config: &Config) -> &str {
    config
        .daily
        .folder
        .trim_matches('/')
        .split('/')
        .next()
        .unwrap_or_default()
}

pub fn folder(config: &Config) -> &str {
    config.daily.folder.trim_matches('/')
}

/// Today's date in UTC
pub fn today() -> String {
    clock::now_utc().chars().take(10).collect()
}

/// True for a real calendar date written as `YYYY-MM-DD`
pub fn valid_date(date: &str) -> bool {
    parse_date(date).is_some()
}

fn parse_date(date: &str) -> Option<(i32, u32, u32)> {
    let bytes = date.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }

    let year: i32 = date[..4].parse().ok()?;
    let month: u32 = date[5..7].parse().ok()?;
    let day: u32 = date[8..].parse().ok()?;
    if !(1..=12).contains(&month) || day == 0 {
        return None;
    }

    (civil_from_days(days_from_civil(year, month, day)) == (year, month, day))
        .then_some((year, month, day))
}

/// The file name a new daily note for `date` gets
pub fn file_name(config: &Config, date: &str) -> String {
    let format = &config.daily.format;
    format
        .replace("YYYY", &date[..4])
        .replace("MM", &date[5..7])
        .replace("DD", &date[8..10])
        .replace('*', "daily")
}

/// The date a file name in the daily folder stands for
pub fn date_of_name(config: &Config, name: &str) -> Option<String> {
    let (pattern, order) = matcher(&config.daily.format);
    let caps = pattern.captures(name)?;
    let mut parts = ["", "", ""];
    for (group, part) in order.iter().enumerate() {
        parts[*part] = caps.get(group + 1)?.as_str();
    }
    let date = format!("{}-{}-{}", parts[0], parts[1], parts[2]);
    valid_date(&date).then_some(date)
}

/// The date of a daily note path, None for any other note
pub fn date_of(config: &Config, path: &str) -> Option<String> {
    let rest = path.strip_prefix(folder(config))?.strip_prefix('/')?;
    if rest.contains('/') {
        return None;
    }

    date_of_name(config, rest)
}

/// The format as a regex, and which date part each capture group holds: 0 year, 1 month, 2 day
fn matcher(format: &str) -> (Regex, Vec<usize>) {
    let mut pattern = String::from("^");
    let mut order = Vec::new();
    let mut rest = format;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("YYYY") {
            pattern.push_str("([0-9]{4})");
            order.push(0);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("MM") {
            pattern.push_str("([0-9]{2})");
            order.push(1);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("DD") {
            pattern.push_str("([0-9]{2})");
            order.push(2);
            rest = after;
        } else if let Some(after) = rest.strip_prefix('*') {
            pattern.push_str("[^/]*");
            rest = after;
        } else {
            let c = rest.chars().next().unwrap_or_default();
            pattern.push_str(&regex::escape(&c.to_string()));
            rest = &rest[c.len_utf8()..];
        }
    }
    pattern.push('$');
    let pattern = Regex::new(&pattern).unwrap_or_else(|_| Regex::new("^$").expect("empty regex"));
    (pattern, order)
}

/// Every daily note the viewer can read, by date, then path
pub fn days(config: &Config, access: &Access) -> Result<Vec<Day>> {
    let dir = folder(config);
    if config.source(source(config)).is_none() {
        return Ok(Vec::new());
    }

    let (grants, grant_args) = access.sql();
    let sql = renumber(
        &format!("SELECT d.id, d.path FROM docs d WHERE d.path >= ?1 AND d.path < ?2{grants}"),
        3,
    );
    let mut out = Vec::new();
    for (db, conn) in open_dbs(config, access)? {
        let mut args = vec![format!("{dir}/"), format!("{dir}0")];
        args.extend(grant_args.iter().cloned());
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args), |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (id, path) = row?;
            if let Some(date) = date_of(config, &path) {
                out.push(Day {
                    date,
                    id: format!("{db}:{id}"),
                    path,
                });
            }
        }
    }
    out.sort_by(|a, b| (&a.date, &a.path).cmp(&(&b.date, &b.path)));
    Ok(out)
}

/// The first daily note for `date`
pub fn find(config: &Config, access: &Access, date: &str) -> Result<Option<Day>> {
    Ok(days(config, access)?
        .into_iter()
        .find(|day| day.date == date))
}

/// The path of the daily note for `date`, created from the daily template when there is none
pub fn ensure(config: &Config, writer: &Writer, access: &Access, date: &str) -> Result<String> {
    if let Some(day) = find(config, access, date)? {
        return Ok(day.path);
    }

    let path = format!("{}/{}", folder(config), file_name(config, date));
    let new = New {
        template: config.daily.template.as_deref(),
        date: Some(date),
        props: Vec::new(),
    };
    match edit::create(config, writer, access, &path, &new, None) {
        Ok(saved) => Ok(saved.path),
        Err(err) if err.downcast_ref::<Exists>().is_some() => Ok(path),
        Err(err) => Err(err),
    }
}

/// Appends `text` to the daily note for `date`, today when absent, and creates the note first
pub fn append(
    config: &Config,
    writer: &Writer,
    access: &Access,
    date: Option<&str>,
    text: &str,
    key: Option<&Key>,
) -> Result<Saved> {
    let date = match date {
        Some(date) if valid_date(date) => date.to_string(),
        Some(_) => return Err(BadQuery("date is not YYYY-MM-DD".into()).into()),
        None => today(),
    };
    let path = ensure(config, writer, access, &date)?;
    edit::append(config, writer, access, &path, text, key)
}

/// The previous and next daily notes and the month of a daily note, None for any other note
pub fn nav(config: &Config, access: &Access, path: &str) -> Result<Option<Nav>> {
    let Some(date) = date_of(config, path) else {
        return Ok(None);
    };
    let Some((year, month, _)) = parse_date(&date) else {
        return Ok(None);
    };
    let days = days(config, access)?;
    let prev = days.iter().rev().find(|day| day.date < date).cloned();
    let next = days.iter().find(|day| day.date > date).cloned();
    let prefix = &date[..8];
    let mut notes: Vec<(u32, String)> = Vec::new();
    for day in days.iter().filter(|day| day.date.starts_with(prefix)) {
        let n: u32 = day.date[8..].parse().unwrap_or(0);
        if notes.last().is_none_or(|last| last.0 != n) {
            notes.push((n, day.id.clone()));
        }
    }
    let first = days_from_civil(year, month, 1);
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let len = u32::try_from(days_from_civil(next_year, next_month, 1) - first)
        .expect("a month has 28 to 31 days");
    // 1970-01-01 was a Thursday, three days after a Monday
    let lead = u32::try_from((first + 3).rem_euclid(7)).expect("rem_euclid(7) is 0 to 6");
    Ok(Some(Nav {
        date,
        prev,
        next,
        month: Month {
            year,
            month,
            lead,
            len,
            notes,
        },
    }))
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::Receiver;
    use std::sync::{Arc, Mutex, PoisonError, mpsc};
    use std::time::{Duration, Instant};
    use std::{fs, thread};

    use super::*;
    use crate::store::db::{Apply, ApplyCx, ApplyOut};
    use crate::{config, upkeep::ingest, vault::write};

    fn config(dir: &Path, extra: &str) -> Config {
        let vault = dir.join("vault");
        let notes = dir.join("notes");
        let data = dir.join("data");
        for folder in [vault.join("global"), notes.join("journal"), data.clone()] {
            fs::create_dir_all(folder).unwrap();
        }
        for name in [
            "2026-10-03-sat.md",
            "2026-10-07-wed.md",
            "2026-10-07-later.md",
            "2026-11-02-mon.md",
            "notes-about-journals.md",
        ] {
            fs::write(notes.join("journal").join(name), "# Day\n\nbody\n").unwrap();
        }
        let config = config::parse(&format!(
            r#"
            vault = "{vault}"
            data_dir = "{data}"
            {extra}
            [[sources]]
            name = "vault"
            path = "{vault}"
            glob = "**/*.md"
            scope = "global"
            read_only = false
            [[sources]]
            name = "notes"
            path = "{notes}"
            glob = "**/*.md"
            scope = "personal"
            read_only = true
            ui_writable = true
            "#,
            vault = vault.display(),
            notes = notes.display(),
            data = data.display(),
        ))
        .unwrap();
        ingest::run(&config).unwrap();
        config
    }

    #[test]
    fn a_format_names_new_notes_and_reads_dates_back() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path(), "[daily]\nformat = \"DD.MM.YYYY.md\"");
        assert_eq!(file_name(&config, "2026-10-31"), "31.10.2026.md");
        assert_eq!(
            date_of_name(&config, "31.10.2026.md").as_deref(),
            Some("2026-10-31")
        );
        assert_eq!(date_of_name(&config, "31x10.2026.md"), None);
        assert_eq!(date_of_name(&config, "31.02.2026.md"), None);

        let config = self::config(dir.path(), "");
        assert_eq!(file_name(&config, "2026-10-31"), "2026-10-31-daily.md");
        assert_eq!(
            date_of(&config, "notes/journal/2026-10-07-wed.md").as_deref(),
            Some("2026-10-07")
        );
        assert_eq!(date_of(&config, "notes/journal/sub/2026-10-07-x.md"), None);
        assert_eq!(
            date_of(&config, "notes/journal/notes-about-journals.md"),
            None
        );
        assert!(
            config::parse(
                "vault = \"v\"\ndata_dir = \"d\"\nsources = []\n[daily]\nformat = \"YYYY-MM.md\""
            )
            .is_err()
        );
    }

    #[test]
    fn the_month_grid_marks_days_with_notes_and_the_links_skip_empty_days() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path(), "");
        let all = Access::all();
        let wed = nav_for(&config, "notes/journal/2026-10-07-wed.md");
        assert_eq!(wed.prev.unwrap().path, "notes/journal/2026-10-03-sat.md");
        assert_eq!(wed.next.unwrap().path, "notes/journal/2026-11-02-mon.md");
        let days: Vec<u32> = wed.month.notes.iter().map(|(day, _)| *day).collect();
        assert_eq!(days, [3, 7]);
        // October 2026 starts on a Thursday and has 31 days
        assert_eq!((wed.month.lead, wed.month.len), (3, 31));

        let first = nav_for(&config, "notes/journal/2026-10-03-sat.md");
        assert_eq!(first.prev, None);
        assert_eq!(
            first.next.unwrap().path,
            "notes/journal/2026-10-07-later.md"
        );
        assert_eq!(
            nav(&config, &all, "notes/journal/notes-about-journals.md").unwrap(),
            None
        );
        let found = find(&config, &all, "2026-10-07").unwrap().unwrap();
        assert_eq!(found.path, "notes/journal/2026-10-07-later.md");
        assert_eq!(find(&config, &all, "2026-10-08").unwrap(), None);
    }

    fn nav_for(config: &Config, path: &str) -> Nav {
        nav(config, &Access::all(), path).unwrap().unwrap()
    }

    #[test]
    fn appending_with_no_note_today_creates_it_from_the_template() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("notes/templates")).unwrap();
        fs::write(
            dir.path().join("notes/templates/daily.md"),
            "---\ntitle: {{date}}\n---\n\n# {{title}}\n\nOpened {{today}} at {{time}}\n",
        )
        .unwrap();
        let config = config(
            dir.path(),
            "[daily]\ntemplate = \"notes/templates/daily.md\"",
        );
        let writer = Writer::open(&config).unwrap();
        let all = Access::all();
        let saved = append(
            &config,
            &writer,
            &all,
            Some("2026-10-20"),
            "- 09:00 first",
            None,
        )
        .unwrap();
        assert_eq!(saved.path, "notes/journal/2026-10-20-daily.md");
        append(
            &config,
            &writer,
            &all,
            Some("2026-10-20"),
            "- 09:05 second",
            None,
        )
        .unwrap();
        let text =
            fs::read_to_string(dir.path().join("notes/journal/2026-10-20-daily.md")).unwrap();
        let (head, tail) = text.split_once("Opened ").unwrap();
        assert_eq!(
            head,
            "---\ntitle: 2026-10-20\n---\n\n# 2026-10-20-daily\n\n"
        );
        assert!(tail.starts_with(&today()), "{tail}");
        assert!(
            tail.ends_with("\n- 09:00 first\n- 09:05 second\n"),
            "{tail}"
        );
        assert!(find(&config, &all, "2026-10-20").unwrap().is_some());

        let saved = append(
            &config,
            &writer,
            &all,
            Some("2026-10-07"),
            "- 10:00 more",
            None,
        )
        .unwrap();
        assert_eq!(saved.path, "notes/journal/2026-10-07-later.md");
        assert!(append(&config, &writer, &all, Some("2026-13-01"), "x", None).is_err());
    }

    /// Holds the writer until the test sends or drops the sender, or for 10 s
    struct Gate(Mutex<Receiver<()>>);

    impl Apply for Gate {
        fn apply(self: Box<Self>, _cx: &ApplyCx<'_>) -> ApplyOut {
            let gate = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            let _ = gate.recv_timeout(Duration::from_secs(10));
            ApplyOut {
                result: Err(anyhow::anyhow!("gate")),
                embeds: Vec::new(),
                changed: false,
            }
        }
    }

    #[test]
    fn a_replayed_daily_append_lands_once_while_the_first_still_runs() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path(), "");
        let writer = Writer::open(&config).unwrap();
        let (release, gate) = mpsc::channel();
        writer
            .apply_nowait(Box::new(Gate(Mutex::new(gate))))
            .unwrap();
        let started = Arc::new(AtomicUsize::new(0));
        let send = || {
            let (config, writer, started) = (config.clone(), writer.clone(), Arc::clone(&started));
            thread::spawn(move || {
                write::once(
                    &config,
                    &writer,
                    "owner",
                    Some("append-1"),
                    "daily_append",
                    |key| {
                        started.fetch_add(1, Ordering::SeqCst);
                        let saved = append(
                            &config,
                            &writer,
                            &Access::all(),
                            Some("2026-10-20"),
                            "- 09:00 only once",
                            key,
                        )?;
                        Ok(serde_json::to_string(&saved)?)
                    },
                )
            })
        };
        let first = send();
        let replay = send();
        // Both copies are past the key check and wait on the held writer
        let deadline = Instant::now() + Duration::from_secs(5);
        while started.load(Ordering::SeqCst) < 2 {
            assert!(Instant::now() < deadline, "the writes did not start");
            thread::sleep(Duration::from_millis(5));
        }
        thread::sleep(Duration::from_millis(100));
        release.send(()).unwrap();

        let first = first.join().unwrap().unwrap();
        let replay = replay.join().unwrap().unwrap();
        assert_eq!(first, replay);
        let text =
            fs::read_to_string(dir.path().join("notes/journal/2026-10-20-daily.md")).unwrap();
        assert_eq!(text.matches("- 09:00 only once").count(), 1, "{text}");
    }
}
