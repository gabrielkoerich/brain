use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use axum::http::header::{COOKIE, ORIGIN, REFERER};

/// The cookie that holds a client's own token for the web UI
pub(crate) const COOKIE_NAME: &str = "brain_token";

/// How long a browser keeps the login. Revoking the token ends it sooner
pub(crate) const LIFETIME: Duration = Duration::from_hours(30 * 24);

/// Failed logins one peer address may make in one `WINDOW`
const MAX_FAILS: u32 = 5;

const WINDOW: Duration = Duration::from_mins(1);

/// Peers the limiter tracks at once. A full map refuses new peers until a window ends
const MAX_PEERS: usize = 4096;

/// Whether the browser reached brain over HTTPS, which decides the cookie's `Secure` attribute
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Transport {
    Plain,
    Https,
}

/// The token in the login cookie, if the request carries one
pub(crate) fn token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(name, value)| *name == COOKIE_NAME && !value.is_empty())
        .map(|(_, value)| value)
}

pub(crate) fn set_cookie(token: &str, transport: Transport) -> String {
    let secure = match transport {
        Transport::Plain => "",
        Transport::Https => "; Secure",
    };
    format!(
        "{COOKIE_NAME}={token}; Path=/ui; Max-Age={}; HttpOnly; SameSite=Strict{secure}",
        LIFETIME.as_secs()
    )
}

/// A browser lets a plain or a secure answer overwrite a cookie, so the clear has no `Secure`
pub(crate) fn clear_cookie() -> String {
    format!("{COOKIE_NAME}=; Path=/ui; Max-Age=0; HttpOnly; SameSite=Strict")
}

/// A brain token holds only these bytes, so it goes into the cookie as it is
pub(crate) fn cookie_safe(token: &str) -> bool {
    !token.is_empty()
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Where a login sends the browser: a path under `/ui`, never another site
pub(crate) fn safe_next(next: &str) -> &str {
    let under_ui = next
        .strip_prefix("/ui")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/') || rest.starts_with('?'));
    if under_ui && !next.contains('\\') && !next.chars().any(char::is_control) {
        next
    } else {
        "/ui"
    }
}

/// The scheme and host of the page that sent the request, from `Origin`, else `Referer`
fn sender(headers: &HeaderMap) -> Option<(&str, &str)> {
    let value = headers
        .get(ORIGIN)
        .or_else(|| headers.get(REFERER))?
        .to_str()
        .ok()?;
    let (scheme, rest) = value.split_once("://")?;
    let host = rest.split(['/', '?', '#']).next()?;
    Some((scheme, host))
}

/// Whether the page that sent the request is on `host`, the host the request was sent to
pub(crate) fn same_origin(headers: &HeaderMap, host: Option<&str>) -> bool {
    let Some(host) = host else {
        return false;
    };
    sender(headers).is_some_and(|(_, from)| !from.is_empty() && from.eq_ignore_ascii_case(host))
}

/// A browser writes `Origin` itself, so a forged one only changes the forger's own cookie
pub(crate) fn sent_over_https(headers: &HeaderMap) -> bool {
    sender(headers).is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("https"))
}

/// Failed logins per peer address, each counted from its first failure for one `WINDOW`
#[derive(Default)]
pub(crate) struct Limiter {
    peers: Mutex<HashMap<IpAddr, (Instant, u32)>>,
}

impl Limiter {
    pub(crate) fn blocked(&self, peer: IpAddr, now: Instant) -> bool {
        let mut peers = self.peers.lock().unwrap_or_else(PoisonError::into_inner);
        match peers.get(&peer) {
            Some(&(start, _)) if now.duration_since(start) >= WINDOW => {
                peers.remove(&peer);
                false
            }
            Some(&(_, fails)) => fails >= MAX_FAILS,
            None => {
                prune(&mut peers, now);
                peers.len() >= MAX_PEERS
            }
        }
    }

    pub(crate) fn failed(&self, peer: IpAddr, now: Instant) {
        let mut peers = self.peers.lock().unwrap_or_else(PoisonError::into_inner);
        if !peers.contains_key(&peer) {
            prune(&mut peers, now);
            if peers.len() >= MAX_PEERS {
                return;
            }
        }

        let entry = peers.entry(peer).or_insert((now, 0));
        if now.duration_since(entry.0) >= WINDOW {
            *entry = (now, 0);
        }
        entry.1 += 1;
    }
}

fn prune(peers: &mut HashMap<IpAddr, (Instant, u32)>, now: Instant) {
    if peers.len() >= MAX_PEERS {
        peers.retain(|_, (start, _)| now.duration_since(*start) < WINDOW);
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use axum::http::HeaderValue;

    use super::*;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(*name, HeaderValue::from_static(value));
        }
        map
    }

    #[test]
    fn the_token_comes_from_its_own_cookie_among_others() {
        let map = headers(&[
            ("cookie", "theme=dark; brain_token=brain_ab12"),
            ("cookie", "x=1"),
        ]);
        assert_eq!(token(&map), Some("brain_ab12"), "the login cookie");
        assert_eq!(
            token(&headers(&[("cookie", "brain_token=")])),
            None,
            "an empty cookie"
        );
        assert_eq!(
            token(&headers(&[("cookie", "xbrain_token=a")])),
            None,
            "another name"
        );
    }

    #[test]
    fn next_stays_under_ui() {
        assert_eq!(
            safe_next("/ui/tasks?open=1"),
            "/ui/tasks?open=1",
            "a ui path"
        );
        assert_eq!(safe_next("/ui"), "/ui", "the home page");
        for bad in [
            "https://evil.example/ui",
            "//evil.example/ui",
            "/uix",
            "/api/search",
            "/ui\\evil",
            "/ui/\r\nSet-Cookie: x=1",
            "",
        ] {
            assert_eq!(safe_next(bad), "/ui", "{bad:?}");
        }
    }

    #[test]
    fn same_origin_compares_the_sender_host_with_the_request_host() {
        let host = Some("brain.example:8787");
        let ok = headers(&[("origin", "https://brain.example:8787")]);
        assert!(same_origin(&ok, host), "matching origin");
        assert!(sent_over_https(&ok), "https origin");
        let referer = headers(&[("referer", "http://BRAIN.example:8787/ui/tasks?x=1")]);
        assert!(same_origin(&referer, host), "matching referer");
        assert!(!sent_over_https(&referer), "plain referer");
        // A foreign Origin wins over a matching Referer
        let both = headers(&[
            ("origin", "https://evil.example"),
            ("referer", "https://brain.example:8787/ui"),
        ]);
        assert!(!same_origin(&both, host), "foreign origin");
        assert!(
            !same_origin(&headers(&[("origin", "null")]), host),
            "null origin"
        );
        assert!(!same_origin(&headers(&[]), host), "no sender");
        assert!(!same_origin(&ok, None), "no host");
    }

    #[test]
    fn five_failures_block_a_peer_for_the_rest_of_the_minute_only() {
        let limiter = Limiter::default();
        let peer = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 9));
        let other = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 10));
        let start = Instant::now();
        for _ in 0..MAX_FAILS {
            assert!(!limiter.blocked(peer, start), "under the limit");
            limiter.failed(peer, start);
        }
        assert!(limiter.blocked(peer, start + WINDOW / 2), "at the limit");
        assert!(!limiter.blocked(other, start), "another peer");
        assert!(!limiter.blocked(peer, start + WINDOW), "after the window");
    }

    #[test]
    fn a_full_map_refuses_new_peers_until_a_window_ends() {
        let limiter = Limiter::default();
        let start = Instant::now();
        for n in 0..MAX_PEERS {
            let peer = IpAddr::V4(Ipv4Addr::from(u32::try_from(n).unwrap()));
            limiter.failed(peer, start);
        }
        let new = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
        assert!(limiter.blocked(new, start), "a full map");
        assert!(!limiter.blocked(new, start + WINDOW), "every window ended");
    }
}
