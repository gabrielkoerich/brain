use std::fmt::Write as _;
use std::fs::File;
use std::io::Read;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::store::db::Writer;
use crate::store::sqlite::WriterBusy;
use crate::store::{db, sqlite};

/// About 100 years, in seconds
const MAX_EXPIRES: u64 = 100 * 365 * 86_400;

/// One row of `brain token list`. It never holds the token or its hash
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct TokenInfo {
    pub client: String,
    pub created: String,
    /// The day, UTC
    pub last_used: Option<String>,
    pub expires: Option<String>,
    pub expired: bool,
}

/// A token that never expires
pub fn add(config: &Config, client: &str) -> Result<String> {
    add_expiring(config, client, None)
}

/// `expires` is how long the token works, in seconds, `None` for a token that never expires
pub fn add_expiring(config: &Config, client: &str, expires: Option<u64>) -> Result<String> {
    validate_client(client)?;
    let token = random_token()?;
    let modifier = expires.map(|secs| format!("+{secs} seconds"));
    let modifier = modifier.as_deref();
    match Writer::open(config) {
        Ok(writer) => writer.put_token(client, &hash(&token), modifier)?,
        Err(err) if err.downcast_ref::<WriterBusy>().is_some() => {
            db::put_token_beside_server(&config.index_db(), client, &hash(&token), modifier)?;
        }
        Err(err) => return Err(err),
    }
    Ok(token)
}

/// A running server reads `tokens` on every request and caches nothing, so its next request with
/// the token gets 401
pub fn revoke(config: &Config, client: &str) -> Result<()> {
    let deleted = match Writer::open(config) {
        Ok(writer) => writer.delete_token(client)?,
        Err(err) if err.downcast_ref::<WriterBusy>().is_some() => {
            db::delete_token_beside_server(&config.index_db(), client)?
        }
        Err(err) => return Err(err),
    };
    if !deleted {
        bail!("{client} has no token");
    }

    Ok(())
}

pub fn list(config: &Config) -> Result<Vec<TokenInfo>> {
    let conn = sqlite::reader(&config.index_db())?;
    let mut stmt = conn.prepare(
        "SELECT client, created, last_used, expires,
             expires IS NOT NULL AND expires <= datetime('now')
         FROM tokens ORDER BY client",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(TokenInfo {
            client: row.get(0)?,
            created: row.get(1)?,
            last_used: row.get(2)?,
            expires: row.get(3)?,
            expired: row.get(4)?,
        })
    })?;
    rows.collect::<Result<_, _>>().context("read tokens")
}

/// One line per token under a header, in aligned columns
pub fn table(tokens: &[TokenInfo]) -> String {
    let mut rows = vec![["client", "created", "last used", "expires"].map(str::to_string)];
    for token in tokens {
        let expires = match (&token.expires, token.expired) {
            (None, _) => "never".to_string(),
            (Some(at), true) => format!("{at} (expired)"),
            (Some(at), false) => at.clone(),
        };
        let last_used = token
            .last_used
            .clone()
            .unwrap_or_else(|| "never".to_string());
        rows.push([
            token.client.clone(),
            token.created.clone(),
            last_used,
            expires,
        ]);
    }
    let widths: Vec<usize> = (0..3)
        .map(|col| rows.iter().map(|row| row[col].len()).max().unwrap_or(0))
        .collect();
    let mut out = String::new();
    for row in rows {
        for (cell, width) in row.iter().zip(&widths) {
            let _ = write!(out, "{cell:width$}  ");
        }
        let _ = writeln!(out, "{}", row[3]);
    }
    out
}

/// A duration such as `30m`, `12h`, `30d` or `2w`, in seconds
pub fn parse_duration(text: &str) -> Result<u64> {
    let wrong = || format!("{text:?} is not a duration such as 12h or 30d (units m, h, d, w)");
    let unit = text.chars().next_back().with_context(wrong)?;
    let secs = match unit {
        'm' => 60,
        'h' => 3600,
        'd' => 86_400,
        'w' => 604_800,
        _ => bail!(wrong()),
    };
    let count: u64 = text[..text.len() - unit.len_utf8()]
        .parse()
        .ok()
        .filter(|count| *count > 0)
        .with_context(wrong)?;
    // SQLite gives NULL for a date past year 9999, which would read as never
    count
        .checked_mul(secs)
        .filter(|secs| *secs <= MAX_EXPIRES)
        .context("a token expires within 100 years")
}

pub fn hash(token: &str) -> String {
    format!("{:x}", Sha256::digest(token.as_bytes()))
}

/// The client of a token that has not expired. A token's first use of the day queues its last use
/// to the writer, which never makes the lookup wait
pub fn find_client(config: &Config, writer: &Writer, hash: &str) -> Result<Option<String>> {
    let conn = sqlite::reader(&config.index_db())?;
    let Some((client, used_today)) = lookup(&conn, hash)? else {
        return Ok(None);
    };
    if !used_today && let Err(err) = writer.touch_token(hash) {
        eprintln!("token last used: {err:#}");
    }

    Ok(Some(client))
}

/// The client of a token that has not expired, and whether its last use is today
fn lookup(conn: &Connection, hash: &str) -> Result<Option<(String, bool)>> {
    conn.query_row(
        "SELECT client, last_used IS NOT NULL AND last_used >= date('now') FROM tokens
         WHERE hash = ?1 AND (expires IS NULL OR expires > datetime('now'))",
        [hash],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
    .context("read tokens")
}

fn validate_client(client: &str) -> Result<()> {
    if client.is_empty()
        || !client
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        bail!("client name must be letters, digits, '.', '_' or '-'");
    }
    Ok(())
}

pub fn random_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    let mut file = File::open("/dev/urandom").context("open /dev/urandom")?;
    file.read_exact(&mut bytes).context("read random bytes")?;
    let mut token = String::from("brain_");
    for byte in bytes {
        let _ = write!(token, "{byte:02x}");
    }
    Ok(token)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::thread;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::config;
    use crate::store::sqlite::open_reader;

    fn set(config: &Config, sql: &str) {
        Connection::open(config.index_db())
            .unwrap()
            .execute_batch(sql)
            .unwrap();
    }

    fn config(dir: &Path) -> Config {
        config::parse(&format!(
            r#"
            vault = "/v"
            data_dir = "{}"
            [[sources]]
            name = "vault"
            path = "/v"
            glob = "**/*.md"
            scope = "global"
            read_only = false
            "#,
            dir.display()
        ))
        .unwrap()
    }

    #[test]
    fn add_stores_the_hash_and_prints_the_token_once() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let first = add(&config, "alice-cli").unwrap();
        assert!(first.starts_with("brain_"));
        let conn = open_reader(&config.index_db()).unwrap();
        let (client, stored): (String, String) = conn
            .query_row("SELECT client, hash FROM tokens", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(client, "alice-cli");
        assert_eq!(stored, hash(&first));
        assert_ne!(stored, first);
        let file = fs::read(config.index_db()).unwrap();
        assert!(
            !file
                .windows(first.len())
                .any(|window| window == first.as_bytes()),
            "plaintext token was written to index.db"
        );

        let second = add(&config, "alice-cli").unwrap();
        assert_ne!(first, second);
        let hashes: Vec<String> = {
            let mut stmt = conn
                .prepare("SELECT hash FROM tokens WHERE client = 'alice-cli'")
                .unwrap();
            let rows = stmt.query_map([], |row| row.get(0)).unwrap();
            rows.map(|row| row.unwrap()).collect()
        };
        assert_eq!(hashes, vec![hash(&second)]);
        let writer = Writer::open(&config).unwrap();
        assert_eq!(
            find_client(&config, &writer, &hash(&second))
                .unwrap()
                .as_deref(),
            Some("alice-cli")
        );
        assert_eq!(find_client(&config, &writer, &hash(&first)).unwrap(), None);
        assert_eq!(find_client(&config, &writer, "nope").unwrap(), None);
        assert!(add(&config, "has space").is_err());
        assert!(add(&config, "").is_err());
    }

    #[test]
    fn list_shows_each_token_and_never_the_token_or_its_hash() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let forever = add(&config, "desk").unwrap();
        let day = add_expiring(&config, "laptop", Some(86_400)).unwrap();
        set(
            &config,
            "UPDATE tokens SET created = '2026-11-01 10:00:00', last_used = '2026-11-02';
             UPDATE tokens SET expires = '2000-01-01 00:00:00' WHERE client = 'desk'",
        );
        set(
            &config,
            "UPDATE tokens SET expires = '9000-01-01 00:00:00' WHERE client = 'laptop'",
        );
        let tokens = list(&config).unwrap();
        assert_eq!(
            tokens,
            vec![
                TokenInfo {
                    client: "desk".to_string(),
                    created: "2026-11-01 10:00:00".to_string(),
                    last_used: Some("2026-11-02".to_string()),
                    expires: Some("2000-01-01 00:00:00".to_string()),
                    expired: true,
                },
                TokenInfo {
                    client: "laptop".to_string(),
                    created: "2026-11-01 10:00:00".to_string(),
                    last_used: Some("2026-11-02".to_string()),
                    expires: Some("9000-01-01 00:00:00".to_string()),
                    expired: false,
                },
            ]
        );
        let json = serde_json::to_string(&tokens).unwrap();
        let text = table(&tokens);
        assert_eq!(
            text,
            "client  created              last used   expires\n\
             desk    2026-11-01 10:00:00  2026-11-02  2000-01-01 00:00:00 (expired)\n\
             laptop  2026-11-01 10:00:00  2026-11-02  9000-01-01 00:00:00\n"
        );
        for secret in [&forever, &day, &hash(&forever), &hash(&day)] {
            assert!(!json.contains(secret.as_str()), "{json}");
            assert!(!text.contains(secret.as_str()), "{text}");
        }
    }

    #[test]
    fn a_token_without_expires_never_expires_and_one_with_it_does() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let forever = add(&config, "desk").unwrap();
        let hour = add_expiring(&config, "laptop", Some(3600)).unwrap();
        let tokens = list(&config).unwrap();
        assert_eq!(tokens[0].expires, None);
        assert_eq!(
            table(&tokens)
                .lines()
                .nth(1)
                .unwrap()
                .split_whitespace()
                .last(),
            Some("never")
        );
        let expires = tokens[1].expires.clone().unwrap();
        let conn = open_reader(&config.index_db()).unwrap();
        let ahead: i64 = conn
            .query_row(
                "SELECT unixepoch(?1) - unixepoch(created) FROM tokens WHERE client = 'laptop'",
                [&expires],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(ahead, 3600);
        assert_eq!(lookup(&conn, &hash(&hour)).unwrap().unwrap().0, "laptop");

        set(
            &config,
            "UPDATE tokens SET expires = datetime('now', '-1 seconds') WHERE client = 'laptop'",
        );
        assert_eq!(lookup(&conn, &hash(&hour)).unwrap(), None);
        assert!(list(&config).unwrap()[1].expired);
        assert_eq!(lookup(&conn, &hash(&forever)).unwrap().unwrap().0, "desk");

        // Adding again replaces the expiry with the new one
        let again = add(&config, "laptop").unwrap();
        assert_eq!(lookup(&conn, &hash(&again)).unwrap().unwrap().0, "laptop");
        assert_eq!(list(&config).unwrap()[1].expires, None);
    }

    #[test]
    fn revoke_deletes_the_token_and_fails_for_a_client_without_one() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let desk = add(&config, "desk").unwrap();
        let laptop = add(&config, "laptop").unwrap();
        revoke(&config, "laptop").unwrap();
        let conn = open_reader(&config.index_db()).unwrap();
        assert_eq!(lookup(&conn, &hash(&laptop)).unwrap(), None);
        assert_eq!(lookup(&conn, &hash(&desk)).unwrap().unwrap().0, "desk");
        let err = revoke(&config, "laptop").unwrap_err();
        assert_eq!(err.to_string(), "laptop has no token");

        // Beside a writer, as beside a running server, it goes through a plain connection
        let writer = Writer::open(&config).unwrap();
        revoke(&config, "desk").unwrap();
        assert_eq!(find_client(&config, &writer, &hash(&desk)).unwrap(), None);
        assert_eq!(list(&config).unwrap(), []);
    }

    #[test]
    fn the_first_use_of_the_day_records_it_and_later_uses_write_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let token = add(&config, "desk").unwrap();
        let writer = Writer::open(&config).unwrap();
        let conn = open_reader(&config.index_db()).unwrap();
        assert_eq!(
            lookup(&conn, &hash(&token)).unwrap(),
            Some(("desk".to_string(), false))
        );
        assert_eq!(list(&config).unwrap()[0].last_used, None);

        assert_eq!(
            find_client(&config, &writer, &hash(&token))
                .unwrap()
                .as_deref(),
            Some("desk")
        );
        let today: String = conn
            .query_row("SELECT date('now')", [], |row| row.get(0))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while list(&config).unwrap()[0].last_used.as_deref() != Some(today.as_str()) {
            assert!(Instant::now() < deadline, "last use never landed");
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            lookup(&conn, &hash(&token)).unwrap(),
            Some(("desk".to_string(), true))
        );

        // A use on a later day writes the new day
        set(&config, "UPDATE tokens SET last_used = '2000-01-01'");
        assert_eq!(
            lookup(&conn, &hash(&token)).unwrap(),
            Some(("desk".to_string(), false))
        );
        find_client(&config, &writer, &hash(&token)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while list(&config).unwrap()[0].last_used.as_deref() != Some(today.as_str()) {
            assert!(Instant::now() < deadline, "the new day never landed");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn durations_take_a_count_and_a_unit() {
        assert_eq!(parse_duration("30m").unwrap(), 1800);
        assert_eq!(parse_duration("12h").unwrap(), 43_200);
        assert_eq!(parse_duration("30d").unwrap(), 2_592_000);
        assert_eq!(parse_duration("2w").unwrap(), 1_209_600);
        for wrong in [
            "",
            "d",
            "0d",
            "-1d",
            "30",
            "30s",
            "1.5d",
            "30é",
            "99999999999w",
        ] {
            assert!(parse_duration(wrong).is_err(), "{wrong}");
        }
    }
}
