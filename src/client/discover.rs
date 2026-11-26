use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io::{BufRead, Read};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use std::{env, fs, thread};

use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::vault::session;

/// `tailscale status --json` answers from the local daemon, so a slow one is a stuck one
pub const STATUS_TIMEOUT: Duration = Duration::from_secs(2);
/// Every candidate is probed at once and the whole search ends here, however many do not answer
pub const PROBE_CAP: Duration = Duration::from_secs(2);

/// The port `brain serve` listens on unless `--listen` names another
const PORT: u16 = 8787;

/// The system hosts file
pub const HOSTS: &str = "/etc/hosts";

/// The first `name` in the folders of `path`, as a shell finds a command
pub fn on_path(name: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    env::split_paths(path?)
        .map(|dir| dir.join(name))
        .find(|file| file.is_file())
}

/// The servers that answered as brain, one URL per server, by whether the URL's name is vouched for
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Found {
    /// See `vouched`. Setup connects to one of these with no question
    pub vouched: Vec<String>,
    /// Any device of the tailnet or the local network can answer under these, so setup asks first
    pub unvouched: Vec<String>,
}

/// Whether the person already agreed to a server whose name nothing vouches for
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Consent {
    Ask,
    /// `--yes`
    Given,
}

/// The brain servers this machine reaches, from its tailnet and the `brain` names in the hosts
/// file at `hosts`
pub fn find(path: Option<&OsStr>, hosts: &Path) -> Found {
    let (status, dns, named) = reports(path, hosts);
    let groups = candidates(&status, &dns, &named);
    let answered = answers(&groups, PROBE_CAP);
    sort(&groups, &answered, &vouched(&status, &dns, &named))
}

/**
 * The URLs to probe, see `candidates`. With no `tailscale` on `path`, or when neither of its two
 * reports parses, the hosts file alone names them, since a machine that does not take the
 * tailnet's DNS reaches the server through a line there. A hosts file that is missing or cannot be
 * read adds nothing
 **/
pub fn gather(path: Option<&OsStr>, hosts: &Path) -> Vec<Vec<String>> {
    let (status, dns, named) = reports(path, hosts);
    candidates(&status, &dns, &named)
}

/// `tailscale status --json`, `tailscale dns status --json` and the `brain` names of the hosts file
fn reports(path: Option<&OsStr>, hosts: &Path) -> (Value, Value, Vec<String>) {
    let named = hosts_names(&fs::read_to_string(hosts).unwrap_or_default());
    // Both reports come from the local daemon, so they run side by side under one timeout
    let (status, dns) = on_path("tailscale", path).map_or((None, None), |binary| {
        thread::scope(|scope| {
            let dns = scope.spawn(|| dns_status(&binary, STATUS_TIMEOUT));
            let status = status(&binary, STATUS_TIMEOUT);
            (status, dns.join().ok().flatten())
        })
    });
    (
        status.unwrap_or(Value::Null),
        dns.unwrap_or(Value::Null),
        named,
    )
}

/// The domains the tailnet serves: the keys of its split DNS routes, then its search domains
fn served_domains(dns: &Value) -> Vec<String> {
    let routes = dns["SplitDNSRoutes"].as_object();
    let search = dns["SearchDomains"].as_array();
    routes
        .into_iter()
        .flat_map(|routes| routes.keys().map(String::as_str))
        .chain(search.into_iter().flatten().filter_map(Value::as_str))
        .map(|domain| domain.trim_matches('.').to_ascii_lowercase())
        // `ts.net` routes every tailnet's names, and no device is named under it directly
        .filter(|domain| plausible_host(domain) && domain != "ts.net")
        .collect()
}

/**
 * The candidate URLs whose name is vouched for: `https://brain.<domain>` for a domain the tailnet
 * serves, and `https://<name>` for a `brain` name of the hosts file. The tailnet's administrator
 * sets the first and root on this machine the second, and HTTPS proves that the server which
 * answers holds a certificate for that name. A `MagicDNS` name is not vouched for, since any device
 * of the tailnet can be named `brain`, so a domain under `ts.net` vouches for nothing. Nor is a
 * device's own name, or any `http://` URL
 **/
pub fn vouched(status: &Value, dns: &Value, hosts: &[String]) -> BTreeSet<String> {
    let suffixes: Vec<String> = [
        &status["MagicDNSSuffix"],
        &dns["CurrentTailnet"]["MagicDNSSuffix"],
    ]
    .into_iter()
    .filter_map(Value::as_str)
    .map(|suffix| suffix.trim_matches('.').to_ascii_lowercase())
    .collect();
    let magic = |domain: &String| domain.ends_with(".ts.net") || suffixes.contains(domain);
    served_domains(dns)
        .into_iter()
        .filter(|domain| !magic(domain))
        .map(|domain| format!("https://brain.{domain}"))
        .chain(hosts.iter().map(|name| format!("https://{name}")))
        .collect()
}

/// Folds and ranks the vouched answers and the others apart, so a server that copies the state
/// of a vouched one is never folded into it and never takes its place
pub fn sort(
    groups: &[Vec<String>],
    answered: &BTreeMap<String, String>,
    vouched: &BTreeSet<String>,
) -> Found {
    let (trusted, other): (BTreeMap<String, String>, BTreeMap<String, String>) = answered
        .iter()
        .map(|(url, state)| (url.clone(), state.clone()))
        .partition(|(url, _)| vouched.contains(url));
    Found {
        vouched: servers(groups, &trusted),
        unvouched: servers(groups, &other),
    }
}

/**
 * The server setup connects to, or None when none answered. A vouched server wins over every
 * other and needs no question, and several vouched ones are picked from. A server that is not
 * vouched for gets nothing before the person agrees: a terminal is asked, `Consent::Given` is the
 * answer of a script, and without either the error names the URL
 **/
pub fn choose(
    found: &Found,
    mut terminal: Option<&mut impl BufRead>,
    consent: Consent,
) -> Result<Option<String>> {
    match (found.vouched.as_slice(), found.unvouched.as_slice()) {
        ([one], _) => {
            eprintln!("found brain at {one}");
            Ok(Some(one.clone()))
        }
        ([], []) => Ok(None),
        ([], [one]) if consent == Consent::Given => {
            eprintln!("found brain at {one}");
            Ok(Some(one.clone()))
        }
        ([], [one]) => {
            let Some(input) = terminal.as_mut() else {
                bail!(
                    "found a server at {one} that answers as brain. It is not under a name your tailnet vouches for, so nothing was sent to it. To use it, run `brain setup --url {one}` or `brain setup --yes`"
                );
            };
            eprint!(
                "found a server at {one} that answers as brain. It is not under a name your tailnet vouches for. Use it? [y/N] "
            );
            let mut answer = String::new();
            input.read_line(&mut answer)?;
            if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                bail!("no server chosen. Name one: brain setup --url <URL>");
            }

            Ok(Some(one.clone()))
        }
        ([], several) => {
            eprintln!("None of these servers is under a name your tailnet vouches for.");
            pick(several, terminal).map(Some)
        }
        (several, _) => pick(several, terminal).map(Some),
    }
}

/**
 * The host names of a hosts file whose first label is exactly `brain`, lowercased and each once.
 * A line is an address and then its names, and `#` starts a comment. A line that does not start
 * with an address is skipped, as is a name with a character no host name has
 **/
pub fn hosts_names(text: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for line in text.lines() {
        let mut fields = line
            .split('#')
            .next()
            .unwrap_or_default()
            .split_whitespace();
        // macOS writes a link-local address with its zone, `fe80::1%lo0`
        let addr = fields.next().and_then(|addr| addr.split('%').next());
        if addr.is_none_or(|addr| addr.parse::<IpAddr>().is_err()) {
            continue;
        }

        for name in fields {
            let name = name.trim_end_matches('.').to_ascii_lowercase();
            if name.split('.').next() == Some("brain")
                && plausible_host(&name)
                && !names.contains(&name)
            {
                names.push(name);
            }
        }
    }
    names
}

fn plausible_host(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
}

/// The JSON of `tailscale status --json`, or None when it fails, hangs past `timeout` or is not JSON
pub fn status(binary: &Path, timeout: Duration) -> Option<Value> {
    report(binary, &["status", "--json"], timeout)
}

/// The JSON of `tailscale dns status --json`, which an older tailscale does not have
pub fn dns_status(binary: &Path, timeout: Duration) -> Option<Value> {
    report(binary, &["dns", "status", "--json"], timeout)
}

fn report(binary: &Path, args: &[&str], timeout: Duration) -> Option<Value> {
    let mut child = Command::new(binary)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut out = child.stdout.take()?;
    let (done, text) = mpsc::channel();
    // The status of a big tailnet is larger than a pipe buffer, so it is read while the child runs
    thread::spawn(move || {
        let mut text = String::new();
        let _ = out.read_to_string(&mut text);
        let _ = done.send(text);
    });
    let text = text.recv_timeout(timeout);
    if text.is_err() {
        let _ = child.kill();
    }
    let _ = child.wait();
    serde_json::from_str(&text.ok()?).ok()
}

/**
 * The URLs to probe, grouped by device and in the order they are tried. First the device named
 * `brain`, as `examples/docker` joins the tailnet, then `brain.` under each domain the tailnet
 * serves, where a reverse proxy answers for a server on another machine, then each of `hosts`,
 * the `brain` names of the hosts file, then every device that is online, each over HTTPS and then
 * on brain's own port. `status` is `tailscale status --json` and `dns` is
 * `tailscale dns status --json`. Tailscale owns both formats, so a field that is missing or has
 * another type is skipped
 **/
pub fn candidates(status: &Value, dns: &Value, hosts: &[String]) -> Vec<Vec<String>> {
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    let suffix = status["MagicDNSSuffix"]
        .as_str()
        .map(|suffix| suffix.trim_matches('.'))
        .filter(|suffix| !suffix.is_empty());
    if let Some(suffix) = suffix {
        let name = format!("brain.{suffix}");
        let urls = vec![format!("https://{name}"), format!("http://brain:{PORT}")];
        groups.push((name, urls));
    }

    for domain in served_domains(dns) {
        let name = format!("brain.{domain}");
        if !groups
            .iter()
            .any(|(have, _)| have.eq_ignore_ascii_case(&name))
        {
            let urls = vec![format!("https://{name}")];
            groups.push((name, urls));
        }
    }

    for name in hosts {
        if groups
            .iter()
            .any(|(have, _)| have.eq_ignore_ascii_case(name))
        {
            continue;
        }

        let mut urls = vec![format!("https://{name}")];
        if name == "brain" {
            urls.push(format!("http://brain:{PORT}"));
        }
        // The tailnet's own group already asks the bare name on brain's port
        urls.retain(|url| !groups.iter().any(|(_, have)| have.contains(url)));
        if !urls.is_empty() {
            groups.push((name.clone(), urls));
        }
    }

    let peers = status["Peer"].as_object();
    let devices = status
        .get("Self")
        .into_iter()
        .chain(peers.into_iter().flat_map(|peers| peers.values()));
    for device in devices {
        if device["Online"].as_bool() != Some(true) {
            continue;
        }

        let Some(name) = device["DNSName"]
            .as_str()
            .map(|name| name.trim_end_matches('.'))
            .filter(|name| !name.is_empty())
        else {
            continue;
        };
        let urls = [format!("https://{name}"), format!("http://{name}:{PORT}")];
        match groups.iter_mut().find(|(have, _)| have == name) {
            Some((_, group)) => {
                for url in urls {
                    if !group.contains(&url) {
                        group.push(url);
                    }
                }
            }
            None => groups.push((name.to_string(), urls.to_vec())),
        }
    }
    groups.into_iter().map(|(_, urls)| urls).collect()
}

/// Asks `/health` of every URL at once and returns one URL per server that answered as brain. It
/// returns at `cap` with what answered by then
pub fn probe(groups: &[Vec<String>], cap: Duration) -> Vec<String> {
    servers(groups, &answers(groups, cap))
}

/// The state each URL answered with, of the URLs that answered as brain within `cap`
fn answers(groups: &[Vec<String>], cap: Duration) -> BTreeMap<String, String> {
    let deadline = Instant::now() + cap;
    let agent = session::no_redirects(cap, cap);
    let (done, answers) = mpsc::channel();
    let mut asked = 0usize;
    for url in groups.iter().flatten() {
        let (agent, url, done) = (agent.clone(), url.clone(), done.clone());
        asked += 1;
        thread::spawn(move || {
            let state = health(&agent, &url);
            let _ = done.send((url, state));
        });
    }
    drop(done);

    let mut answered = BTreeMap::new();
    for _ in 0..asked {
        let left = deadline.saturating_duration_since(Instant::now());
        match answers.recv_timeout(left) {
            Ok((url, Some(state))) => {
                answered.insert(url, state);
            }
            Ok((_, None)) => {}
            Err(_) => break,
        }
    }
    answered
}

/**
 * One URL per server, from the URLs that answered and the state each answer carried. Two URLs are
 * one server when they are names of one device, or when their answers carry the same state, which
 * is how a name behind a reverse proxy and the device's own name turn out to be one server. Of a
 * server's URLs, HTTPS wins over HTTP, then a `brain` name over a device name, then the order of
 * `groups`
 **/
pub fn servers(groups: &[Vec<String>], answered: &BTreeMap<String, String>) -> Vec<String> {
    struct Server<'a> {
        devices: BTreeSet<usize>,
        states: BTreeSet<&'a str>,
        /// Each with its place in the order of `groups`
        urls: Vec<(usize, &'a String)>,
    }

    let mut found: Vec<Server<'_>> = Vec::new();
    let mut place = 0usize;
    for (device, urls) in groups.iter().enumerate() {
        for url in urls {
            place += 1;
            let Some(state) = answered.get(url) else {
                continue;
            };
            let mut server = Server {
                devices: BTreeSet::from([device]),
                states: BTreeSet::from([state.as_str()]),
                urls: vec![(place, url)],
            };
            // A URL can join two servers found so far, so every match folds into this one
            let mut kept = Vec::new();
            for have in found {
                if have.devices.contains(&device) || have.states.contains(state.as_str()) {
                    server.devices.extend(have.devices);
                    server.states.extend(have.states);
                    server.urls.extend(have.urls);
                } else {
                    kept.push(have);
                }
            }
            kept.push(server);
            found = kept;
        }
    }
    // A fold moves a server to the end, and the list a person reads follows the order of `groups`
    found.sort_by_key(|server| server.devices.first().copied());
    found
        .iter()
        .filter_map(|server| {
            let best = server
                .urls
                .iter()
                .min_by_key(|(place, url)| (rank(url), *place));
            best.map(|(_, url)| (*url).clone())
        })
        .collect()
}

/// Lower is better: HTTPS, then a name that starts with `brain`
fn rank(url: &str) -> (bool, bool) {
    let host = url.split_once("://").map_or(url, |(_, rest)| rest);
    let named_brain = host == "brain" || host.starts_with("brain.") || host.starts_with("brain:");
    (!url.starts_with("https://"), !named_brain)
}

/**
 * The state of a brain server from its `/health`, or None when the answer is not brain's. The
 * report needs no token and always carries `ok`, `status` and `access`, which another service on
 * the tailnet does not answer by chance. It has no instance id, so the state stands in for one: the
 * doc and chunk counts, the embedding model, the access mode and the time each job last ended. Two
 * servers do not share all of them, and two answers of one server do unless a write or a job ended
 * between them, in which case the server is listed twice and the person picks
 **/
fn health(agent: &ureq::Agent, base: &str) -> Option<String> {
    // With no token the request carries the client mark, so the answer's `token` is this client's
    let mut response = session::with_token(agent.get(format!("{base}/health")), "")
        .call()
        .ok()?;
    let health = response.body_mut().read_json::<Value>().ok()?;
    if !(health["ok"].is_boolean() && health["status"].is_string() && health["access"].is_string())
    {
        return None;
    }

    let jobs: Vec<(&String, &Value)> = health["jobs"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, job)| (name, &job["last_ok"]))
        .collect();
    let state = json!([
        health["docs"],
        health["chunks"],
        health["embed"]["model"],
        health["access"],
        jobs
    ]);
    Some(state.to_string())
}

/// One server out of several. A terminal is asked for the number, and without one the list is the
/// error, so a script never connects to a server it did not name
pub fn pick(found: &[String], terminal: Option<&mut impl BufRead>) -> Result<String> {
    let list = found
        .iter()
        .enumerate()
        .map(|(at, url)| format!("  {}. {url}", at + 1))
        .collect::<Vec<_>>()
        .join("\n");
    let Some(input) = terminal else {
        bail!(
            "found {} brain servers on the tailnet:\n{list}\nName one: brain setup --url <URL>",
            found.len()
        );
    };
    eprintln!(
        "found {} brain servers on the tailnet:\n{list}",
        found.len()
    );
    eprint!("Which one (1 to {}): ", found.len());
    let mut answer = String::new();
    input.read_line(&mut answer)?;
    let chosen = answer
        .trim()
        .parse::<usize>()
        .ok()
        .and_then(|number| found.get(number.checked_sub(1)?));
    match chosen {
        Some(url) => Ok(url.clone()),
        None => bail!("no server chosen. Name one: brain setup --url <URL>"),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::mpsc::{Receiver, Sender, TryRecvError};
    use std::sync::{Arc, Mutex};

    use serde_json::json;

    use super::*;
    use crate::testing::{BLOCKED, NO_WAIT};

    const BRAIN_HEALTH: &str = r#"{"ok":true,"status":"ok","indexing":false,"docs":12,"chunks":40,"embed":{"model":"m"},"jobs":{"ingest":{"last_ok":1700000000}},"access":"simple"}"#;
    /// Another server: its ingest ended at another time
    const OTHER_HEALTH: &str = r#"{"ok":true,"status":"ok","indexing":false,"docs":12,"chunks":40,"embed":{"model":"m"},"jobs":{"ingest":{"last_ok":1700000900}},"access":"simple"}"#;

    /// A server that answers every request with one body until the guard drops
    struct Fake {
        url: String,
        _stop: Sender<()>,
    }

    /// `body` None accepts the connection and never answers
    fn fake(content_type: &'static str, body: Option<&'static str>) -> Fake {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (stop, stopped): (Sender<()>, Receiver<()>) = mpsc::channel();
        thread::spawn(move || {
            let mut held = Vec::new();
            let deadline = Instant::now() + BLOCKED;
            // A dropped guard disconnects the channel, which also ends the thread of a failed test
            while matches!(stopped.try_recv(), Err(TryRecvError::Empty))
                && Instant::now() < deadline
            {
                let Ok((mut stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let Some(body) = body else {
                    held.push(stream);
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });
        Fake { url, _stop: stop }
    }

    /// A URL nothing listens on
    fn closed() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", listener.local_addr().unwrap())
    }

    #[test]
    fn candidates_start_with_the_brain_device_then_every_online_device() {
        let status = json!({
            "Version": "1.90.0",
            "MagicDNSSuffix": "tail1234.ts.net",
            "Self": {"DNSName": "laptop.tail1234.ts.net.", "Online": true, "New": 1},
            "Peer": {
                "nodekey:a": {"DNSName": "nas.tail1234.ts.net.", "Online": true},
                "nodekey:b": {"DNSName": "phone.tail1234.ts.net.", "Online": false},
                "nodekey:c": {"DNSName": "brain.tail1234.ts.net.", "Online": true},
                "nodekey:d": {"DNSName": "", "Online": true},
                "nodekey:e": {"DNSName": 7, "Online": true},
                "nodekey:f": "not a device",
                "nodekey:g": {"DNSName": "old.tail1234.ts.net."}
            }
        });
        // No `dns status`, as an older tailscale answers, leaves the list as it was
        assert_eq!(
            candidates(&status, &Value::Null, &[]),
            candidates(
                &status,
                &json!({"TailscaleDNS": true, "SearchDomains": []}),
                &[]
            )
        );
        assert_eq!(
            candidates(&status, &Value::Null, &[]),
            vec![
                vec![
                    "https://brain.tail1234.ts.net".to_string(),
                    "http://brain:8787".to_string(),
                    "http://brain.tail1234.ts.net:8787".to_string(),
                ],
                vec![
                    "https://laptop.tail1234.ts.net".to_string(),
                    "http://laptop.tail1234.ts.net:8787".to_string(),
                ],
                vec![
                    "https://nas.tail1234.ts.net".to_string(),
                    "http://nas.tail1234.ts.net:8787".to_string(),
                ],
            ]
        );
    }

    #[test]
    fn a_status_with_no_tailnet_or_another_shape_has_no_candidates() {
        for status in [
            json!({}),
            json!([]),
            json!({"MagicDNSSuffix": "", "Peer": null, "Self": null}),
            json!({"MagicDNSSuffix": 3, "Peer": [1, 2], "Self": "x"}),
        ] {
            assert!(candidates(&status, &status, &[]).is_empty(), "{status}");
        }
    }

    #[test]
    fn the_domains_the_tailnet_serves_each_add_a_brain_name() {
        let status = json!({
            "MagicDNSSuffix": "tail1234.ts.net",
            "Peer": {"nodekey:a": {"DNSName": "nas.tail1234.ts.net.", "Online": true}}
        });
        let dns = json!({
            "TailscaleDNS": true,
            "CurrentTailnet": {"MagicDNSSuffix": "tail1234.ts.net"},
            "SplitDNSRoutes": {
                "home.arpa": [{"Addr": "100.64.0.1"}],
                "Home.Example.com.": [{"Addr": "100.64.0.1"}],
                "ts.net.": [{"Addr": "192.0.2.53"}],
                "bad name/x": [],
                "": []
            },
            "SearchDomains": ["tail1234.ts.net", "home.example.com", "lan.example.com.", 7]
        });
        assert_eq!(
            candidates(&status, &dns, &[]),
            vec![
                vec![
                    "https://brain.tail1234.ts.net".to_string(),
                    "http://brain:8787".to_string(),
                ],
                vec!["https://brain.home.arpa".to_string()],
                vec!["https://brain.home.example.com".to_string()],
                vec!["https://brain.lan.example.com".to_string()],
                vec![
                    "https://nas.tail1234.ts.net".to_string(),
                    "http://nas.tail1234.ts.net:8787".to_string(),
                ],
            ]
        );

        // The domains alone are enough, and a report of another shape adds nothing
        assert_eq!(
            candidates(&Value::Null, &dns, &[])[..2],
            [
                vec!["https://brain.home.arpa".to_string()],
                vec!["https://brain.home.example.com".to_string()],
            ]
        );
        for dns in [
            json!({"SplitDNSRoutes": ["home.arpa"], "SearchDomains": "home.arpa"}),
            json!({"SplitDNSRoutes": null}),
            json!("dns"),
        ] {
            assert_eq!(
                candidates(&status, &dns, &[]),
                candidates(&status, &Value::Null, &[]),
                "{dns}"
            );
        }
    }

    #[test]
    fn two_urls_whose_answers_carry_one_state_are_one_server_and_the_brain_name_wins() {
        let proxied = "https://brain.home.example.com".to_string();
        let device = "https://nas.tail1234.ts.net".to_string();
        let port = "http://nas.tail1234.ts.net:8787".to_string();
        let other = "http://lab.tail1234.ts.net:8787".to_string();
        let groups = vec![
            vec![
                "https://brain.tail1234.ts.net".to_string(),
                "http://brain:8787".to_string(),
            ],
            vec![device.clone(), port.clone()],
            vec![proxied.clone()],
            vec![other.clone()],
        ];
        let answers = |urls: &[(&String, &str)]| -> BTreeMap<String, String> {
            urls.iter()
                .map(|(url, state)| ((*url).clone(), (*state).to_string()))
                .collect()
        };

        // The proxy's name and the device's own port reach one server, and a second server stays
        let answered = answers(&[(&port, "a"), (&proxied, "a"), (&other, "b")]);
        assert_eq!(servers(&groups, &answered), vec![proxied.clone(), other]);

        // HTTPS wins before the name does
        let answered = answers(&[(&device, "a"), (&groups[0][1], "a")]);
        assert_eq!(servers(&groups, &answered), vec![device.clone()]);

        // One device counts once even when a write landed between its two answers
        let answered = answers(&[(&device, "a"), (&port, "c")]);
        assert_eq!(servers(&groups, &answered), vec![device.clone()]);

        // A URL that shares a device with one server and a state with another joins all three
        let answered = answers(&[(&device, "a"), (&proxied, "c"), (&port, "c")]);
        assert_eq!(servers(&groups, &answered), vec![proxied]);
        assert_eq!(servers(&groups, &BTreeMap::new()), Vec::<String>::new());
    }

    #[test]
    fn one_brain_among_devices_that_are_not_brain_is_found() {
        let brain = fake("application/json", Some(BRAIN_HEALTH));
        let other_json = fake("application/json", Some(r#"{"ok":true,"version":"2"}"#));
        let html = fake(
            "text/html",
            Some("<html><body>ok status access</body></html>"),
        );
        let groups = vec![
            vec![closed(), closed()],
            vec![other_json.url],
            vec![html.url],
            vec![closed(), brain.url.clone()],
        ];
        assert_eq!(probe(&groups, PROBE_CAP), vec![brain.url]);
    }

    #[test]
    fn a_device_that_answers_on_two_urls_counts_once_and_two_devices_count_twice() {
        let first = fake("application/json", Some(BRAIN_HEALTH));
        let second = fake("application/json", Some(OTHER_HEALTH));
        let same_device = vec![vec![first.url.clone(), second.url.clone()]];
        assert_eq!(probe(&same_device, PROBE_CAP), vec![first.url.clone()]);

        let two_devices = vec![vec![first.url.clone()], vec![second.url.clone()]];
        assert_eq!(probe(&two_devices, PROBE_CAP), vec![first.url, second.url]);
    }

    #[test]
    fn one_server_that_answers_under_two_devices_names_is_found_once() {
        let proxy = fake("application/json", Some(BRAIN_HEALTH));
        let device = fake("application/json", Some(BRAIN_HEALTH));
        let groups = vec![vec![proxy.url.clone()], vec![closed(), device.url]];
        assert_eq!(probe(&groups, PROBE_CAP), vec![proxy.url]);
    }

    #[test]
    fn a_device_that_never_answers_does_not_hold_the_search_past_its_cap() {
        let brain = fake("application/json", Some(BRAIN_HEALTH));
        let silent = fake("application/json", None);
        let groups = vec![vec![silent.url], vec![brain.url.clone()]];
        let start = Instant::now();
        let found = probe(&groups, PROBE_CAP);
        assert!(
            start.elapsed() < NO_WAIT,
            "the probe waited {:?} on a device that holds its answer for {BLOCKED:?}",
            start.elapsed()
        );
        assert_eq!(found, vec![brain.url]);
    }

    fn script(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("tailscale");
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn no_tailscale_binary_or_a_broken_one_finds_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let none = Found::default();
        let hosts = dir.path().join("no-hosts");
        assert_eq!(find(Some(dir.path().as_os_str()), &hosts), none);
        assert_eq!(find(None, &hosts), none);

        // a loaded machine starts a script slower than STATUS_TIMEOUT, so only the hang test uses it
        let binary = script(dir.path(), "echo 'not json'; exit 1");
        assert!(status(&binary, BLOCKED).is_none());
        assert_eq!(find(Some(dir.path().as_os_str()), &hosts), none);

        let binary = script(dir.path(), r#"echo '{"MagicDNSSuffix":"tail1234.ts.net"}'"#);
        let status = status(&binary, BLOCKED).unwrap();
        assert_eq!(status["MagicDNSSuffix"], "tail1234.ts.net");
    }

    #[test]
    fn the_hosts_file_gives_the_names_whose_first_label_is_brain() {
        let text = "# brain.commented.example.com\n\
            127.0.0.1\tlocalhost\n\
            100.101.102.103 brain.example.com # the server\n\
            100.101.102.104\t nas.example.com  Brain.Home.Example.com. brain\n\
            fd7a:115c:a1e0::1 brain.v6.example.com\n\
            fe80::1%lo0 brain.zone.example.com\n\
            100.101.102.103 brain.example.com\n\
            100.101.102.105 brainstorm.example.com mybrain.example.com my.brain.example.com\n\
            100.101.102.106 brain.bad_name.example.com brain/x\n\
            brain.no-address.example.com\n\
            not-an-address brain.other.example.com\n\
            \n\
            100.101.102.107";
        assert_eq!(
            hosts_names(text),
            [
                "brain.example.com",
                "brain.home.example.com",
                "brain",
                "brain.v6.example.com",
                "brain.zone.example.com",
            ]
        );
        assert_eq!(hosts_names(""), Vec::<String>::new());
    }

    #[test]
    fn the_hosts_names_join_the_brain_names_and_none_is_asked_twice() {
        let names = |names: &[&str]| -> Vec<String> {
            names.iter().map(|name| (*name).to_string()).collect()
        };
        assert_eq!(
            candidates(
                &Value::Null,
                &Value::Null,
                &names(&["brain.example.com", "brain"])
            ),
            vec![
                vec!["https://brain.example.com".to_string()],
                vec!["https://brain".to_string(), "http://brain:8787".to_string()],
            ]
        );

        let status = json!({
            "MagicDNSSuffix": "tail1234.ts.net",
            "Peer": {"nodekey:a": {"DNSName": "nas.tail1234.ts.net.", "Online": true}}
        });
        let dns = json!({"SearchDomains": ["home.example.com"]});
        let hosts = names(&[
            "brain.home.example.com",
            "brain.tail1234.ts.net",
            "brain.example.com",
            "brain",
        ]);
        assert_eq!(
            candidates(&status, &dns, &hosts),
            vec![
                vec![
                    "https://brain.tail1234.ts.net".to_string(),
                    "http://brain:8787".to_string(),
                ],
                vec!["https://brain.home.example.com".to_string()],
                vec!["https://brain.example.com".to_string()],
                vec!["https://brain".to_string()],
                vec![
                    "https://nas.tail1234.ts.net".to_string(),
                    "http://nas.tail1234.ts.net:8787".to_string(),
                ],
            ]
        );
    }

    /// The name of a hosts line resolves only through the system's own hosts file, and its URL is
    /// HTTPS on 443, so the probe of that URL is covered by the tests that probe a fake server
    #[test]
    fn a_hosts_line_alone_names_the_server_with_no_tailscale_installed() {
        let dir = tempfile::tempdir().unwrap();
        let hosts = dir.path().join("hosts");
        fs::write(&hosts, "100.101.102.103 brain.example.com\n").unwrap();
        let no_tailscale = Some(dir.path().as_os_str());
        let named = vec![vec!["https://brain.example.com".to_string()]];
        assert_eq!(gather(no_tailscale, &hosts), named);
        assert_eq!(gather(None, &hosts), named);
        let none = Vec::<Vec<String>>::new();
        assert_eq!(gather(no_tailscale, &dir.path().join("missing")), none);
        assert_eq!(gather(no_tailscale, dir.path()), none);

        // A tailscale that answers nothing useful leaves the hosts names
        script(dir.path(), "echo 'not json'; exit 1");
        assert_eq!(gather(no_tailscale, &hosts), named);

        // The URL a hosts line gave is found once it answers as brain
        let brain = fake("application/json", Some(BRAIN_HEALTH));
        let groups = vec![vec![closed()], vec![brain.url.clone()]];
        assert_eq!(probe(&groups, PROBE_CAP), vec![brain.url]);
    }

    #[test]
    fn only_a_name_the_tailnet_or_the_hosts_file_sets_is_vouched_for_and_only_over_https() {
        let status = json!({
            "MagicDNSSuffix": "tail1234.ts.net",
            "Self": {"DNSName": "laptop.tail1234.ts.net.", "Online": true},
            "Peer": {
                "nodekey:a": {"DNSName": "brain.tail1234.ts.net.", "Online": true},
                "nodekey:b": {"DNSName": "nas.tail1234.ts.net.", "Online": true}
            }
        });
        let dns = json!({
            "CurrentTailnet": {"MagicDNSSuffix": "tail1234.ts.net"},
            "SplitDNSRoutes": {"home.example.com.": [], "other9999.ts.net": [], "ts.net": []},
            "SearchDomains": ["tail1234.ts.net", "Lan.Example.com"]
        });
        let hosts = vec!["brain.hosts.example.com".to_string(), "brain".to_string()];
        let vouched = vouched(&status, &dns, &hosts);
        let all: Vec<String> = candidates(&status, &dns, &hosts)
            .into_iter()
            .flatten()
            .collect();
        let (yes, no): (Vec<&str>, Vec<&str>) = all
            .iter()
            .map(String::as_str)
            .partition(|url| vouched.contains(*url));
        assert_eq!(
            yes,
            [
                "https://brain.home.example.com",
                "https://brain.lan.example.com",
                "https://brain.hosts.example.com",
                "https://brain",
            ]
        );
        assert_eq!(
            no,
            [
                // Any device of the tailnet can be named brain
                "https://brain.tail1234.ts.net",
                "http://brain:8787",
                "http://brain.tail1234.ts.net:8787",
                "https://brain.other9999.ts.net",
                "https://laptop.tail1234.ts.net",
                "http://laptop.tail1234.ts.net:8787",
                "https://nas.tail1234.ts.net",
                "http://nas.tail1234.ts.net:8787",
            ]
        );
        assert!(vouched.iter().all(|url| url.starts_with("https://")));

        // With no report of the suffix a name under ts.net is still a MagicDNS name
        let bare = json!({"SearchDomains": ["tail1234.ts.net", "home.arpa"]});
        assert_eq!(
            super::vouched(&Value::Null, &bare, &[]),
            BTreeSet::from(["https://brain.home.arpa".to_string()])
        );
        // A hosts line for the MagicDNS name is root's word for that address
        assert!(
            super::vouched(&status, &dns, &["brain.tail1234.ts.net".to_string()])
                .contains("https://brain.tail1234.ts.net")
        );
    }

    #[test]
    fn a_server_that_copies_the_state_of_a_vouched_one_never_takes_its_place() {
        let real = "https://brain.home.example.com".to_string();
        let copy = "https://brain.tail1234.ts.net".to_string();
        let port = "http://brain:8787".to_string();
        let device = "https://nas.tail1234.ts.net".to_string();
        // The copy comes first in the order of `groups` and is HTTPS under a brain name too
        let groups = vec![
            vec![copy.clone(), port.clone()],
            vec![real.clone()],
            vec![device.clone()],
        ];
        let vouched = BTreeSet::from([real.clone()]);
        let answers = |urls: &[(&String, &str)]| -> BTreeMap<String, String> {
            urls.iter()
                .map(|(url, state)| ((*url).clone(), (*state).to_string()))
                .collect()
        };

        let same = answers(&[(&copy, "a"), (&port, "a"), (&real, "a"), (&device, "b")]);
        let found = sort(&groups, &same, &vouched);
        assert_eq!(found.vouched, vec![real.clone()]);
        assert_eq!(found.unvouched, vec![copy.clone(), device.clone()]);
        assert_eq!(
            choose(&found, None::<&mut &[u8]>, Consent::Ask).unwrap(),
            Some(real.clone())
        );
        // The old folding took the copy
        assert_eq!(servers(&groups, &same), vec![copy.clone(), device.clone()]);

        let alone = sort(&groups, &answers(&[(&copy, "a")]), &vouched);
        assert_eq!(alone.vouched, Vec::<String>::new());
        assert_eq!(alone.unvouched, vec![copy]);
        let two = BTreeSet::from([real.clone(), device.clone()]);
        let found = sort(&groups, &same, &two);
        assert_eq!(found.vouched, vec![real, device]);
    }

    #[test]
    fn a_server_nothing_vouches_for_is_used_only_after_a_yes() {
        let url = "http://nas.tail1234.ts.net:8787".to_string();
        let found = Found {
            vouched: Vec::new(),
            unvouched: vec![url.clone()],
        };
        let err = choose(&found, None::<&mut &[u8]>, Consent::Ask)
            .unwrap_err()
            .to_string();
        assert!(err.contains(&format!("found a server at {url}")), "{err}");
        assert!(
            err.contains("not under a name your tailnet vouches for"),
            "{err}"
        );
        assert!(
            err.contains(&format!("brain setup --url {url}")) && err.contains("brain setup --yes"),
            "{err}"
        );
        assert_eq!(
            choose(&found, None::<&mut &[u8]>, Consent::Given).unwrap(),
            Some(url.clone())
        );
        for yes in ["y\n", "Y\n", " yes \n"] {
            assert_eq!(
                choose(&found, Some(&mut yes.as_bytes()), Consent::Ask).unwrap(),
                Some(url.clone()),
                "{yes:?}"
            );
        }
        for no in ["\n", "n\n", "", "1\n", "yes please\n"] {
            assert!(
                choose(&found, Some(&mut no.as_bytes()), Consent::Ask).is_err(),
                "{no:?} chose the server"
            );
        }

        // Several are listed, and a yes does not pick among them
        let several = Found {
            vouched: Vec::new(),
            unvouched: vec![url.clone(), "http://lab.tail1234.ts.net:8787".to_string()],
        };
        for consent in [Consent::Ask, Consent::Given] {
            let err = choose(&several, None::<&mut &[u8]>, consent)
                .unwrap_err()
                .to_string();
            assert!(err.contains("found 2 brain servers"), "{err}");
        }
        assert_eq!(
            choose(&several, Some(&mut &b"1\n"[..]), Consent::Ask).unwrap(),
            Some(url)
        );

        // Two vouched servers are picked from as before, and no server is no choice
        let vouched = Found {
            vouched: vec![
                "https://brain.a.example.com".into(),
                "https://brain.b.example.com".into(),
            ],
            unvouched: vec!["http://brain:8787".into()],
        };
        assert!(choose(&vouched, None::<&mut &[u8]>, Consent::Given).is_err());
        assert_eq!(
            choose(&vouched, Some(&mut &b"2\n"[..]), Consent::Ask).unwrap(),
            Some("https://brain.b.example.com".to_string())
        );
        assert_eq!(
            choose(&Found::default(), None::<&mut &[u8]>, Consent::Ask).unwrap(),
            None
        );
    }

    /// A server that answers as brain and keeps the head of every request it got
    fn recording() -> (Fake, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (stop, stopped): (Sender<()>, Receiver<()>) = mpsc::channel();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        thread::spawn(move || {
            let deadline = Instant::now() + BLOCKED;
            while matches!(stopped.try_recv(), Err(TryRecvError::Empty))
                && Instant::now() < deadline
            {
                let Ok((mut stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut buf = [0u8; 2048];
                let read = stream.read(&mut buf).unwrap_or(0);
                log.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..read]).to_lowercase());
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{BRAIN_HEALTH}",
                        BRAIN_HEALTH.len()
                    )
                    .as_bytes(),
                );
            }
        });
        (Fake { url, _stop: stop }, seen)
    }

    #[test]
    fn a_server_nothing_vouches_for_gets_its_health_asked_and_nothing_else() {
        let (server, seen) = recording();
        let groups = vec![vec![server.url.clone()]];
        let found = sort(&groups, &answers(&groups, PROBE_CAP), &BTreeSet::new());
        assert_eq!(found.unvouched, groups[0]);
        assert!(choose(&found, None::<&mut &[u8]>, Consent::Ask).is_err());

        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert!(seen[0].starts_with("get /health "), "{seen:?}");
        assert!(
            !seen[0].contains("authorization") && !seen[0].contains("whoami"),
            "{seen:?}"
        );
        drop(server);
    }

    #[test]
    fn tailscale_is_asked_for_its_status_and_its_dns_status() {
        let dir = tempfile::tempdir().unwrap();
        let binary = script(
            dir.path(),
            r#"case "$1 $2 $3" in
"status --json ") echo '{"MagicDNSSuffix":"tail1234.ts.net"}' ;;
"dns status --json") echo '{"SplitDNSRoutes":{"home.example.com":[]}}' ;;
*) exit 1 ;;
esac"#,
        );
        let report = status(&binary, BLOCKED).unwrap();
        let dns = dns_status(&binary, BLOCKED).unwrap();
        assert_eq!(
            candidates(&report, &dns, &[]),
            vec![
                vec![
                    "https://brain.tail1234.ts.net".to_string(),
                    "http://brain:8787".to_string(),
                ],
                vec!["https://brain.home.example.com".to_string()],
            ]
        );

        // An older tailscale has no `dns status`, and the status alone still gives its names
        let binary = script(
            dir.path(),
            r#"[ "$1" = status ] || { echo 'unknown subcommand: dns' >&2; exit 1; }
echo '{"MagicDNSSuffix":"tail1234.ts.net"}'"#,
        );
        assert!(dns_status(&binary, BLOCKED).is_none());
        assert!(status(&binary, BLOCKED).is_some());
    }

    #[test]
    fn a_tailscale_that_hangs_is_killed_at_the_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let binary = script(dir.path(), &format!("exec sleep {}", BLOCKED.as_secs()));
        let start = Instant::now();
        assert!(status(&binary, STATUS_TIMEOUT).is_none());
        assert!(
            start.elapsed() < NO_WAIT,
            "the status waited {:?} on a tailscale that sleeps {BLOCKED:?}",
            start.elapsed()
        );
    }

    #[test]
    fn two_servers_are_listed_for_a_script_and_asked_on_a_terminal() {
        let found = vec![
            "https://brain.tail1234.ts.net".to_string(),
            "http://nas.tail1234.ts.net:8787".to_string(),
        ];
        let err = pick(&found, None::<&mut &[u8]>).unwrap_err().to_string();
        assert!(err.contains("found 2 brain servers"), "{err}");
        assert!(
            err.contains("1. https://brain.tail1234.ts.net")
                && err.contains("2. http://nas.tail1234.ts.net:8787"),
            "{err}"
        );
        assert!(err.contains("brain setup --url <URL>"), "{err}");

        assert_eq!(pick(&found, Some(&mut &b"2\n"[..])).unwrap(), found[1]);
        for answer in ["0\n", "3\n", "\n", "nas\n"] {
            assert!(
                pick(&found, Some(&mut answer.as_bytes())).is_err(),
                "{answer:?} chose a server"
            );
        }
    }
}
