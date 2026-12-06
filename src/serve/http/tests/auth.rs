use std::collections::BTreeSet;
use std::net::IpAddr;
use std::sync::PoisonError;
use std::thread;
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, HeaderValue};

use super::{
    Answer, REFUSED, Tree, answer, paths_of, post, post_with, request, request_with, write_acl,
};
use crate::config::Net;
use crate::read::search::{Part, SearchResponse};
use crate::serve::http::auth::{
    Client, FORWARDED, FORWARDED_FOR, FORWARDED_HOST, PROXY_SIGNS, client_addr, from_a_page,
    host_name, names_this_server, net_client, refusal_prefix, trusted_notice,
};
use crate::serve::http::remote::{remote_get, remote_search};
use crate::serve::http::{Server, spawn};
use crate::store::acl::Acl;
use crate::store::db::Writer;
use crate::store::filters::Filters;
use crate::testing::NO_WAIT;
use crate::vault::session::{CLIENT_HEADER, Spool, SpooledWrite};
use crate::{
    config,
    serve::{render, token},
    vault::session,
};

/// The refusals logged for one client. Each test names its own, since tests share the list
fn refused(client: &str) -> Vec<String> {
    let mark = format!(" client={client} ");
    REFUSED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter(|line| line.contains(&mark))
        .cloned()
        .collect()
}

/// The `name=value` pair a `Set-Cookie` header gives back as a `Cookie` header
fn cookie_pair(set_cookie: &str) -> String {
    set_cookie.split(';').next().unwrap().to_string()
}

fn browse(base: &str, path: &str, extra: &[(&str, &str)]) -> Answer {
    let mut req = browser().get(format!("{base}{path}"));
    for (name, value) in extra {
        req = req.header(*name, *value);
    }
    answer(req.call().unwrap())
}

fn log_in(base: &str, token: &str, next: &str, origin: &str) -> Answer {
    answer(
        browser()
            .post(format!("{base}/ui/login"))
            .header("origin", origin)
            .send_form([("token", token), ("next", next)])
            .unwrap(),
    )
}

/// A browser that shows each redirect instead of following it
fn browser() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(10)))
        .build()
        .into()
}

/// A server on 127.0.0.1 whose UI takes `Remote-User` from `proxies`, and the agent's token
fn ui_behind(tree: &mut Tree, proxies: &[&str]) -> (Server, String) {
    tree.config.ui.remote_user_proxies = proxies
        .iter()
        .map(|net| Net::try_from((*net).to_string()).unwrap())
        .collect();
    let agent = token::add(&tree.config, "agent").unwrap();
    let writer = Writer::open(&tree.config).unwrap();
    let server = spawn(
        tree.config.clone(),
        writer,
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    (server, agent)
}

#[test]
fn the_client_address_is_the_peer_or_the_last_entry_a_listed_proxy_added() {
    let proxies: Vec<Net> = ["10.0.0.5", "172.18.0.0/16"]
        .iter()
        .map(|net| Net::try_from((*net).to_string()).unwrap())
        .collect();
    let ip = |text: &str| text.parse::<IpAddr>().unwrap();
    let lines = |values: &[&str]| {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(FORWARDED_FOR, HeaderValue::from_str(value).unwrap());
        }
        headers
    };
    let at = |text: &str| Client::At(ip(text));
    let from_proxy = |values: &[&str]| client_addr(&proxies, ip("10.0.0.5"), &lines(values));

    // A peer that is no proxy is the client, and what it forwards is never read
    let direct = client_addr(&proxies, ip("100.101.102.103"), &HeaderMap::new());
    assert_eq!(direct, at("100.101.102.103"));
    assert_eq!(
        client_addr(&proxies, ip("::ffff:192.0.2.7"), &HeaderMap::new()),
        at("192.0.2.7")
    );
    assert_eq!(
        client_addr(&proxies, ip("203.0.113.9"), &lines(&["100.101.102.103"])),
        Client::UnlistedProxy
    );
    let mut rfc = HeaderMap::new();
    rfc.insert(FORWARDED, HeaderValue::from_static("for=100.101.102.103"));
    assert_eq!(
        client_addr(&proxies, ip("203.0.113.9"), &rfc),
        Client::UnlistedProxy
    );

    for sign in PROXY_SIGNS {
        let mut headers = HeaderMap::new();
        headers.insert(sign, HeaderValue::from_static("203.0.113.9"));
        assert_eq!(
            client_addr(&proxies, ip("100.101.102.103"), &headers),
            Client::UnlistedProxy,
            "{sign}"
        );
    }

    assert_eq!(from_proxy(&["100.101.102.103"]), at("100.101.102.103"));
    assert_eq!(
        from_proxy(&["100.101.102.103, 203.0.113.9"]),
        at("203.0.113.9")
    );
    // A header the client sent on its own line still comes before the proxy's
    assert_eq!(
        from_proxy(&["100.101.102.103", "203.0.113.9"]),
        at("203.0.113.9")
    );
    assert_eq!(
        from_proxy(&["203.0.113.9", "100.101.102.103"]),
        at("100.101.102.103")
    );
    // Listed proxies at the end of the chain are skipped, and only those
    assert_eq!(
        from_proxy(&["100.101.102.103, 198.51.100.4, 172.18.0.3, 10.0.0.5"]),
        at("198.51.100.4")
    );
    assert_eq!(from_proxy(&["fd7a:115c:a1e0::1"]), at("fd7a:115c:a1e0::1"));
    assert_eq!(
        from_proxy(&["::ffff:100.101.102.103"]),
        at("100.101.102.103")
    );
    let unknowns: [&[&str]; 9] = [
        &[],
        &[""],
        &["unknown"],
        &["100.101.102.103, unknown"],
        &["100.101.102.103,"],
        &["100.101.102.103:4711"],
        &["[fd7a:115c:a1e0::1]:4711"],
        &["10.0.0.5, 172.18.0.3"],
        &["100.101.102.103", ""],
    ];
    for unknown in unknowns {
        assert_eq!(from_proxy(unknown), Client::Unknown, "{unknown:?}");
    }
    // The RFC 7239 header of a listed proxy is not read
    let mut both = rfc.clone();
    both.insert(FORWARDED_FOR, HeaderValue::from_static("203.0.113.9"));
    assert_eq!(
        client_addr(&proxies, ip("10.0.0.5"), &both),
        at("203.0.113.9")
    );
    assert_eq!(client_addr(&proxies, ip("10.0.0.5"), &rfc), Client::Unknown);
}

#[test]
fn the_start_notice_names_the_networks_warns_of_a_public_one_and_says_when_an_acl_ends_it() {
    let nets = |nets: &[&str]| -> Vec<Net> {
        nets.iter()
            .map(|net| Net::try_from((*net).to_string()).unwrap())
            .collect()
    };
    let grants =
        Acl::parse("[client.owner]\ngrants = [{ scope = \"*\", perm = \"admin\" }]\n").unwrap();
    let base = config::parse("vault = \"/v\"\ndata_dir = \"/d\"\nsources = []\n").unwrap();
    let with = |trusted: &[&str], proxies: &[&str], hosts: &[&str]| {
        let mut config = base.clone();
        config.server.trusted_networks = nets(trusted);
        config.ui.remote_user_proxies = nets(proxies);
        config.server.hosts = hosts.iter().map(|host| (*host).to_string()).collect();
        config
    };
    let none = Vec::<String>::new();
    assert_eq!(trusted_notice(&base, &Acl::open()), none);
    assert_eq!(
        trusted_notice(&with(&[], &["10.0.0.5"], &[]), &grants),
        none
    );

    let private = with(&["100.64.0.0/10", "fd7a:115c:a1e0::/48"], &[], &[]);
    let private = trusted_notice(&private, &Acl::open());
    assert_eq!(private.len(), 1, "{private:?}");
    assert!(
        private[0].contains("100.64.0.0/10, fd7a:115c:a1e0::/48")
            && private[0].contains("needs no token"),
        "{private:?}"
    );

    let public = with(&["100.64.0.0/10", "203.0.113.0/24"], &[], &[]);
    let public = trusted_notice(&public, &Acl::open());
    assert_eq!(public.len(), 2, "{public:?}");
    assert!(
        public[1].starts_with("warn: ") && public[1].contains("203.0.113.0/24"),
        "{public:?}"
    );
    let off = trusted_notice(
        &with(&["100.64.0.0/10", "203.0.113.0/24"], &[], &[]),
        &grants,
    );
    assert_eq!(off.len(), 1, "{off:?}");
    assert!(off[0].contains("does nothing"), "{off:?}");

    // Loopback, and a listed proxy inside a trusted network, each get a warning
    let loopback = trusted_notice(&with(&["127.0.0.0/8"], &[], &[]), &Acl::open());
    assert_eq!(loopback.len(), 2, "{loopback:?}");
    assert!(
        loopback[1].starts_with("warn: ") && loopback[1].contains("holds loopback"),
        "{loopback:?}"
    );
    let inside = with(
        &["100.64.0.0/10"],
        &["100.64.0.99", "172.18.0.2"],
        &["brain.example.com"],
    );
    let inside = trusted_notice(&inside, &Acl::open());
    assert_eq!(inside.len(), 2, "{inside:?}");
    assert!(
        inside[1].starts_with("warn: the proxy 100.64.0.99/32 is inside"),
        "{inside:?}"
    );

    let named = with(&["100.64.0.0/10"], &["172.18.0.2"], &["brain.example.com"]);
    assert_eq!(trusted_notice(&named, &Acl::open()).len(), 1);
}

#[test]
fn the_process_secret_opens_nothing_with_no_trusted_network_and_names_only_an_address() {
    let trusted = vec![Net::try_from("100.64.0.0/10".to_string()).unwrap()];
    let hash = token::hash("brain_secret");
    let ip = |text: &str| text.parse::<IpAddr>().ok();
    assert_eq!(
        net_client(&trusted, &hash, "brain_secret@100.101.102.103"),
        ip("100.101.102.103")
    );
    assert_eq!(
        net_client(&trusted, &hash, "brain_secret@fd7a:115c:a1e0::1"),
        ip("fd7a:115c:a1e0::1")
    );
    assert_eq!(net_client(&[], &hash, "brain_secret@100.101.102.103"), None);
    for token in [
        "brain_secret",
        "brain_secret@",
        "brain_secret@owner",
        "brain_secret@100.101.102.103 owner",
        "brain_secret@local",
        "brain_other@100.101.102.103",
        "@100.101.102.103",
        "brain_secret@x@100.101.102.103",
    ] {
        assert_eq!(net_client(&trusted, &hash, token), None, "{token}");
    }
}

#[test]
fn a_request_from_a_page_or_under_another_host_name_is_not_a_trusted_callers() {
    // Each request carries the client mark, and `name` beside it
    let page = |name: &'static str, value: &'static str| {
        let mut headers = HeaderMap::new();
        headers.insert(CLIENT_HEADER, HeaderValue::from_static("1.0.0"));
        headers.insert(name, HeaderValue::from_static(value));
        from_a_page(&headers)
    };
    // What an image tag or a typed address sends has no mark
    assert!(from_a_page(&HeaderMap::new()));
    assert!(!page("user-agent", "curl"));
    assert!(page("origin", "https://evil.example"));
    assert!(page("origin", "null"));
    assert!(page("origin", "http://127.0.0.1:8787"));
    for site in ["cross-site", "same-site", "same-origin", "none", ""] {
        assert!(page("sec-fetch-site", site), "{site}");
    }

    for (value, host) in [
        ("brain.example.com", Some("brain.example.com")),
        ("Brain.Example.COM.:8443", Some("brain.example.com")),
        ("127.0.0.1:8787", Some("127.0.0.1")),
        ("[fd7a:115c:a1e0::1]:8787", Some("fd7a:115c:a1e0::1")),
        ("[::1]", Some("::1")),
        (" localhost ", Some("localhost")),
        ("", None),
        (":8787", None),
        ("[::1", None),
        ("[::1]evil.example", None),
        ("[::1].evil.example:80", None),
        ("[::1]:", Some("::1")),
        ("[::1]:80x", None),
    ] {
        assert_eq!(host_name(value).as_deref(), host, "{value:?}");
    }

    let proxies = vec![Net::try_from("10.0.0.5".to_string()).unwrap()];
    let hosts = vec!["brain".to_string(), "Brain.Example.com".to_string()];
    let direct = "100.101.102.103".parse::<IpAddr>().unwrap();
    let proxy = "10.0.0.5".parse::<IpAddr>().unwrap();
    let forwarded = |values: &[&str]| {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(FORWARDED_HOST, HeaderValue::from_str(value).unwrap());
        }
        headers
    };
    let empty = HeaderMap::new();

    // A direct connection names an address, localhost or a listed name
    for host in [
        "100.90.80.70:8787",
        "[fd7a:115c:a1e0::1]:8787",
        "localhost:8787",
        "brain:8787",
        "BRAIN.example.com",
    ] {
        assert!(
            names_this_server(&hosts, &proxies, direct, &empty, Some(host)),
            "{host}"
        );
    }
    for host in [
        "evil.example:8787",
        "brain.example.com.evil.example",
        "",
        "100.90.80.70.evil.example",
    ] {
        assert!(
            !names_this_server(&hosts, &proxies, direct, &empty, Some(host)),
            "{host}"
        );
    }
    assert!(!names_this_server(&hosts, &proxies, direct, &empty, None));
    assert!(!names_this_server(
        &[],
        &proxies,
        direct,
        &empty,
        Some("brain.example.com")
    ));
    assert!(names_this_server(
        &[],
        &proxies,
        direct,
        &empty,
        Some("127.0.0.1:8787")
    ));
    // What an unlisted peer forwards is not the name
    assert!(!names_this_server(
        &hosts,
        &proxies,
        direct,
        &forwarded(&["brain.example.com"]),
        Some("evil.example")
    ));

    // Through a listed proxy the forwarded name counts, and every entry of it
    let through = |values: &[&str], host: Option<&str>| {
        names_this_server(&hosts, &proxies, proxy, &forwarded(values), host)
    };
    assert!(through(&["brain.example.com"], Some("10.0.0.9:8787")));
    assert!(through(&[], Some("brain.example.com")));
    assert!(!through(&["evil.example"], Some("brain.example.com")));
    assert!(!through(&["evil.example, brain.example.com"], None));
    assert!(!through(&["brain.example.com", "evil.example"], None));
    assert!(!through(&[], Some("10.0.0.9:8787")));
    assert!(!through(&[], None));
    // With no names listed nothing a proxy forwards is this server's
    for name in ["evil.example", "brain.example.com"] {
        assert!(!names_this_server(
            &[],
            &proxies,
            proxy,
            &forwarded(&[name]),
            Some(name)
        ));
    }
}

#[test]
fn remote_user_from_an_address_outside_the_proxy_list_gets_401() {
    let mut tree = Tree::new();
    let (server, agent) = ui_behind(&mut tree, &["10.0.0.0/8", "fd00::/8"]);
    let base = server.base();
    let owner = [("remote-user", "owner")];

    let (status, body) = request_with(&base, None, "/ui?q=secretword", &owner);
    assert_eq!(status, 401, "{body}");
    assert!(!body.contains("Hidden ledger"), "{body}");
    // A token does not make a forged header pass
    let (status, body) = request_with(&base, Some(&agent), "/ui", &owner);
    assert_eq!(status, 401, "{body}");
    let (status, body) = request(&base, Some(&agent), "/ui");
    assert_eq!(status, 200, "{body}");
}

#[test]
fn remote_user_from_a_listed_proxy_gets_that_client_s_grants() {
    let mut tree = Tree::new();
    let (server, _) = ui_behind(&mut tree, &["10.0.0.5", "127.0.0.0/8"]);
    let base = server.base();

    let (status, body) = request_with(&base, None, "/ui?q=secretword", &[("remote-user", "owner")]);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("Hidden ledger"), "{body}");
    let (status, body) = request_with(&base, None, "/ui?q=secretword", &[("remote-user", "agent")]);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("No notes matched."), "{body}");
    assert!(!body.contains("Hidden ledger"), "{body}");
}

#[test]
fn with_no_proxy_listed_remote_user_is_ignored_and_a_bearer_token_still_works() {
    let mut tree = Tree::new();
    let (server, agent) = ui_behind(&mut tree, &[]);
    let base = server.base();
    let owner = [("remote-user", "owner")];

    let (status, body) = request_with(&base, None, "/ui?q=secretword", &owner);
    assert_eq!(status, 401, "{body}");
    assert!(!body.contains("Hidden ledger"), "{body}");
    let (status, body) = request_with(&base, Some(&agent), "/ui?q=secretword", &owner);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("No notes matched."), "{body}");
    assert!(!body.contains("Hidden ledger"), "{body}");
    let (status, body) = request(&base, Some(&agent), "/ui/status");
    assert_eq!(status, 200, "{body}");
}

#[test]
fn a_login_cookie_carries_the_token_s_grants_and_a_bad_token_gets_401_and_no_cookie() {
    let mut tree = Tree::new();
    let (server, agent) = ui_behind(&mut tree, &[]);
    let owner = token::add(&tree.config, "owner").unwrap();
    let base = server.base();

    let login = log_in(&base, &owner, "/ui?q=secretword", &base);
    assert_eq!(login.status, 303, "{}", login.body);
    assert_eq!(login.location, "/ui?q=secretword");
    assert_eq!(
        login.cookie,
        format!("brain_token={owner}; Path=/ui; Max-Age=2592000; HttpOnly; SameSite=Strict"),
        "a plain login sets no Secure"
    );
    let cookie = cookie_pair(&login.cookie);
    let page = browse(&base, "/ui?q=secretword", &[("cookie", &cookie)]);
    assert_eq!(page.status, 200, "{}", page.body);
    assert!(page.body.contains("Hidden ledger"), "{}", page.body);

    let login = log_in(&base, &agent, "/ui", &base);
    assert_eq!(login.status, 303, "{}", login.body);
    let cookie = cookie_pair(&login.cookie);
    let page = browse(&base, "/ui?q=secretword", &[("cookie", &cookie)]);
    assert_eq!(page.status, 200, "{}", page.body);
    assert!(page.body.contains("No notes matched."), "{}", page.body);
    assert!(!page.body.contains("Hidden ledger"), "{}", page.body);

    // The browser says it reached the page over HTTPS, so the cookie is Secure
    let https = base.replace("http://", "https://");
    let login = log_in(&base, &agent, "/ui", &https);
    assert_eq!(login.status, 303, "{}", login.body);
    assert!(login.cookie.ends_with("; Secure"), "{}", login.cookie);

    let login = log_in(&base, "brain_00", "/ui", &base);
    assert_eq!(login.status, 401, "{}", login.body);
    assert_eq!(login.cookie, "", "a failed login sets no cookie");
    assert!(
        login.body.contains("That token is not valid."),
        "{}",
        login.body
    );
    assert!(!login.body.contains("brain_00"), "{}", login.body);
}

#[test]
fn a_browser_with_no_login_goes_to_the_login_page_and_a_script_gets_401() {
    let mut tree = Tree::new();
    let (server, agent) = ui_behind(&mut tree, &[]);
    let base = server.base();
    let html = ("accept", "text/html,application/xhtml+xml,*/*;q=0.8");

    let page = browse(&base, "/ui/tasks?open=1", &[html]);
    assert_eq!(page.status, 303, "{}", page.body);
    assert_eq!(page.location, "/ui/login?next=/ui/tasks%3Fopen%3D1");
    let form = browse(&base, &page.location, &[html]);
    assert_eq!(form.status, 200, "{}", form.body);
    assert!(
        form.body
            .contains("name=\"next\" value=\"/ui/tasks?open=1\""),
        "{}",
        form.body
    );
    assert!(form.body.contains("method=\"post\""), "{}", form.body);

    // A revoked or unknown token in the cookie is cleared on the way to the login page
    let page = browse(&base, "/ui", &[html, ("cookie", "brain_token=brain_00")]);
    assert_eq!(page.status, 303, "{}", page.body);
    assert!(
        page.cookie.starts_with("brain_token=; Path=/ui; Max-Age=0"),
        "{}",
        page.cookie
    );

    for (path, extra) in [
        ("/ui/tasks", vec![]),
        ("/ui/tasks", vec![("accept", "*/*")]),
        ("/ui/api/complete?q=x", vec![html]),
        ("/ui", vec![html, ("authorization", "Bearer brain_00")]),
    ] {
        let page = browse(&base, path, &extra);
        assert_eq!(page.status, 401, "{path} {extra:?}: {}", page.body);
    }
    let post = answer(
        browser()
            .post(format!("{base}/ui/inbox"))
            .header("accept", "text/html")
            .header("origin", &base)
            .header("x-filename", "a.pdf")
            .send(b"%PDF-1.4".to_vec())
            .unwrap(),
    );
    assert_eq!(post.status, 401, "{}", post.body);
    let page = browse(
        &base,
        "/ui",
        &[html, ("authorization", &format!("Bearer {agent}"))],
    );
    assert_eq!(page.status, 200, "{}", page.body);
}

#[test]
fn a_cookie_write_from_another_site_gets_403_and_one_from_this_host_lands() {
    let mut tree = Tree::new();
    let (server, _) = ui_behind(&mut tree, &[]);
    let owner = token::add(&tree.config, "owner").unwrap();
    let base = server.base();
    let cookie = cookie_pair(&log_in(&base, &owner, "/ui", &base).cookie);
    let upload = |name: &str, extra: &[(&str, &str)]| {
        let mut req = browser()
            .post(format!("{base}/ui/inbox"))
            .header("x-filename", name)
            .header("cookie", &cookie);
        for (header, value) in extra {
            req = req.header(*header, *value);
        }
        answer(req.send(b"%PDF-1.4".to_vec()).unwrap())
    };
    let inbox = tree.config.vault.join("inbox");

    let foreign = upload("a.pdf", &[("origin", "https://evil.example")]);
    assert_eq!(foreign.status, 403, "{}", foreign.body);
    let referer = upload("b.pdf", &[("referer", "https://evil.example/ui")]);
    assert_eq!(referer.status, 403, "{}", referer.body);
    let none = upload("c.pdf", &[]);
    assert_eq!(none.status, 403, "{}", none.body);
    assert!(!inbox.join("a.pdf").exists() && !inbox.join("b.pdf").exists());
    assert!(!inbox.join("c.pdf").exists());

    let same = upload("d.pdf", &[("origin", &base)]);
    assert_eq!(same.status, 200, "{}", same.body);
    assert!(inbox.join("d.pdf").exists());
    let referer = upload("e.pdf", &[("referer", &format!("{base}/ui/inbox"))]);
    assert_eq!(referer.status, 200, "{}", referer.body);

    // A bearer token is no ambient credential, so it needs no Origin
    let bearer = answer(
        browser()
            .post(format!("{base}/ui/inbox"))
            .header("x-filename", "f.pdf")
            .header("authorization", &format!("Bearer {owner}"))
            .send(b"%PDF-1.4".to_vec())
            .unwrap(),
    );
    assert_eq!(bearer.status, 200, "{}", bearer.body);
}

#[test]
fn logout_clears_the_cookie_and_next_never_leaves_the_ui() {
    let mut tree = Tree::new();
    let (server, agent) = ui_behind(&mut tree, &[]);
    let base = server.base();
    let logout = |origin: &str| {
        answer(
            browser()
                .post(format!("{base}/ui/logout"))
                .header("origin", origin)
                .header("cookie", &format!("brain_token={agent}"))
                .send_empty()
                .unwrap(),
        )
    };

    let out = logout(&base);
    assert_eq!(out.status, 303, "{}", out.body);
    assert_eq!(out.location, "/ui/login");
    assert_eq!(
        out.cookie,
        "brain_token=; Path=/ui; Max-Age=0; HttpOnly; SameSite=Strict"
    );
    let out = logout("https://evil.example");
    assert_eq!(out.status, 403, "{}", out.body);
    assert_eq!(out.cookie, "");
    let foreign = log_in(&base, &agent, "/ui", "https://evil.example");
    assert_eq!(foreign.status, 403, "{}", foreign.body);
    assert_eq!(foreign.cookie, "");

    for next in [
        "https://evil.example/ui",
        "//evil.example/ui",
        "/api/search?q=x",
    ] {
        let login = log_in(&base, &agent, next, &base);
        assert_eq!(login.status, 303, "{next}: {}", login.body);
        assert_eq!(login.location, "/ui", "{next}");
        let form = browse(
            &base,
            &format!("/ui/login?next={}", render::encode(next)),
            &[],
        );
        assert!(
            form.body.contains("name=\"next\" value=\"/ui\""),
            "{next}: {}",
            form.body
        );
    }
}

#[test]
fn five_failed_logins_from_one_peer_get_429_for_the_rest_of_the_minute() {
    let mut tree = Tree::new();
    let (server, agent) = ui_behind(&mut tree, &[]);
    let base = server.base();

    for n in 0..5 {
        let login = log_in(&base, &format!("brain_{n:02}"), "/ui", &base);
        assert_eq!(login.status, 401, "attempt {n}: {}", login.body);
    }
    let login = log_in(&base, &agent, "/ui", &base);
    assert_eq!(login.status, 429, "{}", login.body);
    assert_eq!(login.cookie, "", "a limited login sets no cookie");
    assert!(
        login.body.contains("Too many failed logins."),
        "{}",
        login.body
    );
}

#[test]
fn a_token_cannot_see_personal_rows_and_auth_fails_closed() {
    let tree = Tree::new();
    let agent = token::add(&tree.config, "agent").unwrap();
    let owner = token::add(&tree.config, "owner").unwrap();
    let stranger = token::add(&tree.config, "stranger").unwrap();
    let writer = Writer::open(&tree.config).unwrap();
    let server = spawn(
        tree.config.clone(),
        writer,
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let base = server.base();

    let (status, body) = request(&base, None, "/health");
    assert_eq!(status, 200, "{body}");
    let health: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(health["ok"], true, "{body}");
    assert_eq!(health["indexing"], false, "{body}");
    assert!(health["docs"].as_i64().unwrap() > 0, "{body}");

    let (status, body) = request(&base, None, "/api/search?q=publicword");
    assert_eq!(status, 401, "{body}");
    let (status, body) = request(&base, Some("no-such-token"), "/api/search?q=publicword");
    assert_eq!(status, 401, "{body}");
    let (status, body) = request(&base, Some(""), "/api/search?q=secretword");
    assert_eq!(status, 401, "{body}");
    // A valid token for a client the acl does not list
    let (status, body) = request(&base, Some(&stranger), "/api/search?q=publicword");
    assert_eq!(status, 401, "{body}");
    assert!(!body.contains("publicword"), "{body}");

    let (status, body) = request(&base, Some(&agent), "/api/search?q=publicword");
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        paths_of(&body),
        vec![
            "vault/global/rule.md".to_string(),
            "vault/projects/shop/public.md".to_string(),
        ]
    );
    assert!(!body.contains("secretword"), "{body}");
    assert!(!body.contains("Hidden ledger"), "{body}");
    assert!(!body.contains("notes/journal/hidden.md"), "{body}");
    assert!(!body.contains("moneyword"), "{body}");
    assert!(!body.contains("tenor"), "{body}");

    for path in [
        "/api/search?q=secretword",
        "/api/search?q=secretword&status=any",
        "/api/search?q=secretword&source=notes",
        "/api/search?q=publicword&source=notes",
        "/api/search?q=moneyword",
    ] {
        let (status, body) = request(&base, Some(&agent), path);
        assert_eq!(status, 200, "{path} {body}");
        assert_eq!(paths_of(&body), Vec::<String>::new(), "{path} {body}");
        assert!(!body.contains("secretword"), "{path} {body}");
        assert!(!body.contains("moneyword"), "{path} {body}");
        assert!(!body.contains("Hidden ledger"), "{path} {body}");
    }

    // An OR widens the words, never the grants
    let (status, body) = request(
        &base,
        Some(&agent),
        "/api/search?q=secretword%20OR%20publicword",
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        paths_of(&body),
        vec![
            "vault/global/rule.md".to_string(),
            "vault/projects/shop/public.md".to_string(),
        ]
    );
    assert!(!body.contains("secretword"), "{body}");
    assert!(!body.contains("Hidden ledger"), "{body}");

    let (status, body) = request(
        &base,
        Some(&agent),
        "/api/search?q=publicword&project=tenor",
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(paths_of(&body), Vec::<String>::new(), "{body}");
    assert!(!body.contains("secretword"), "{body}");
    assert!(!body.contains("tenor"), "{body}");

    for path in [
        "/api/search?q=secretword&scope=personal",
        "/api/search?q=moneyword&scope=finance",
        "/api/search?q=publicword&scope=project&project=tenor",
    ] {
        let (status, body) = request(&base, Some(&agent), path);
        assert_eq!(status, 403, "{path} {body}");
        assert!(!body.contains("secretword"), "{path} {body}");
        assert!(!body.contains("moneyword"), "{path} {body}");
        assert!(!body.contains("Hidden ledger"), "{path} {body}");
        assert!(!body.contains("notes/"), "{path} {body}");
    }

    let (status, body) = request(&base, Some(&agent), "/api/search?q=publicword&scope=nope");
    assert_eq!(status, 400, "{body}");
    let (status, body) = request(&base, Some(&agent), "/api/search?q=...");
    assert_eq!(status, 400, "{body}");

    let (status, body) = request(&base, Some(&owner), "/api/search?q=secretword");
    assert_eq!(status, 200, "{body}");
    let owner_hits: SearchResponse = serde_json::from_str(&body).unwrap();
    assert_eq!(owner_hits.hits.len(), 1, "{body}");
    assert_eq!(owner_hits.hits[0].path, "notes/journal/hidden.md");
    assert!(owner_hits.hits[0].snippet.contains("secretword"), "{body}");
    let personal_id = owner_hits.hits[0].id.clone();
    assert!(personal_id.starts_with("personal:"), "{personal_id}");

    let (status, body) = request(&base, Some(&owner), "/api/search?q=moneyword");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("notes/investment/money.md"), "{body}");

    let (status, body) = request(&base, Some(&owner), "/api/search?q=publicword&project=shop");
    assert_eq!(status, 200, "{body}");
    let shop_id = paths_of(&body);
    assert_eq!(shop_id, vec!["vault/projects/shop/public.md".to_string()]);
    let shop_hits: SearchResponse = serde_json::from_str(&body).unwrap();
    let shop_id = shop_hits.hits[0].id.clone();

    let (status, owner_doc) = request(&base, Some(&owner), &format!("/api/docs/{shop_id}"));
    assert_eq!(status, 200, "{owner_doc}");
    assert!(
        owner_doc.contains("notes/journal/hidden.md"),
        "owner should see the personal link: {owner_doc}"
    );
    assert!(owner_doc.contains("Hidden ledger"), "{owner_doc}");

    let (status, body) = request(&base, Some(&agent), &format!("/api/docs/{shop_id}"));
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("publicword"), "{body}");
    assert!(!body.contains("secretword"), "{body}");
    assert!(!body.contains("Hidden ledger"), "{body}");
    assert!(!body.contains("notes/journal/hidden.md"), "{body}");
    assert!(!body.contains("personal:"), "{body}");
    assert!(!body.contains("moneyword"), "{body}");

    let (status, body) = request(&base, Some(&agent), &format!("/api/docs/{personal_id}"));
    assert_eq!(status, 403, "{body}");
    assert!(!body.contains("secretword"), "{body}");
    assert!(!body.contains("Hidden ledger"), "{body}");
    let (status, body) = request(&base, Some(&agent), "/api/docs/personal:9999");
    assert_eq!(status, 403, "{body}");
    let (status, _) = request(&base, None, &format!("/api/docs/{personal_id}"));
    assert_eq!(status, 401);

    let remote = remote_search(&base, &agent, "publicword", &Filters::default()).unwrap();
    assert_eq!(
        remote
            .hits
            .iter()
            .map(|hit| hit.path.as_str())
            .collect::<Vec<_>>()
            .into_iter()
            .collect::<BTreeSet<_>>(),
        ["vault/global/rule.md", "vault/projects/shop/public.md"]
            .into_iter()
            .collect()
    );
    let denied = remote_get(&base, &agent, &personal_id, Part::default()).unwrap_err();
    let denied = format!("{denied:#}");
    assert!(denied.contains("403"), "{denied}");
    assert!(!denied.contains("secretword"), "{denied}");
    assert!(!denied.contains("Hidden ledger"), "{denied}");

    let note = remote_get(&base, &agent, &shop_id, Part::default()).unwrap();
    assert_eq!(note.path, "vault/projects/shop/public.md");
    assert!(note.links.is_empty(), "{:?}", note.links);
    assert!(note.backlinks.is_empty(), "{:?}", note.backlinks);
    let total = note.body.split_inclusive('\n').count();
    let ranged = remote_get(&base, &agent, &shop_id, Part::lines("2-3")).unwrap();
    assert_eq!(ranged.body.lines().count(), 2, "{}", ranged.body);
    assert_eq!(ranged.lines.as_deref(), Some("2-3"));
    let past = remote_get(&base, &agent, &shop_id, Part::lines("999")).unwrap_err();
    let past = format!("{past:#}");
    assert!(
        past.contains(&format!("lines 1-{total} are valid")),
        "{past}"
    );
    let (status, body) = request(
        &base,
        Some(&agent),
        &format!("/api/v1/docs/{shop_id}?turns=1-2"),
    );
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("is a note"), "{body}");

    write_acl(&tree.acl, "this is not toml {{{");
    thread::sleep(Duration::from_millis(500));
    let (status, body) = request(&base, Some(&agent), "/api/search?q=publicword");
    assert_eq!(status, 200, "{body}");
    assert!(!body.contains("secretword"), "{body}");

    write_acl(
        &tree.acl,
        r#"
        [client.agent]
        grants = [
          { scope = "global", perm = "read" },
          { scope = "project", project = "shop", perm = "write" },
          { scope = "personal", perm = "read" },
        ]

        [client.owner]
        grants = [{ scope = "*", perm = "admin" }]
        "#,
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut saw = false;
    while Instant::now() < deadline {
        let (status, body) = request(&base, Some(&agent), "/api/search?q=secretword");
        if status == 200 && body.contains("notes/journal/hidden.md") {
            assert!(body.contains("secretword"), "{body}");
            assert!(!body.contains("moneyword"), "{body}");
            saw = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(saw, "acl reload did not grant personal");
    let (status, body) = request(&base, Some(&agent), "/api/search?q=moneyword");
    assert_eq!(status, 200, "{body}");
    assert_eq!(paths_of(&body), Vec::<String>::new(), "{body}");
    let (status, body) = request(&base, Some(&agent), "/api/search?q=moneyword&scope=finance");
    assert_eq!(status, 403, "{body}");
    assert!(!body.contains("moneyword"), "{body}");
}

#[test]
fn a_403_is_logged_under_api_mcp_and_ui_only() {
    assert_eq!(refusal_prefix("/api/v1/search"), Some("/api"));
    assert_eq!(refusal_prefix("/mcp"), Some("/mcp"));
    assert_eq!(refusal_prefix("/ui/tasks"), Some("/ui"));
    assert_eq!(refusal_prefix("/health"), None);
    assert_eq!(refusal_prefix("/uix"), None);
}

#[test]
fn every_403_is_logged_with_its_client_and_route_and_nothing_else() {
    let tree = Tree::new();
    // A client no other test logs, since tests share the list
    let probe = token::add(&tree.config, "refused-probe").unwrap();
    let writer = Writer::open(&tree.config).unwrap();
    let server = spawn(
        tree.config.clone(),
        writer,
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let base = server.base();

    let (status, body) = request(&base, Some(&probe), "/api/sessions?id=claude:secret-id");
    assert_eq!(status, 403, "{body}");
    let (status, body) = post(
        &base,
        Some(&probe),
        "/api/v1/distill",
        &serde_json::json!({ "agent": "claude", "id": "secret-id" }),
    );
    assert_eq!(status, 403, "{body}");
    // A request that passes, and one with no valid token, log nothing
    let (status, body) = request(&base, Some(&probe), "/api/whoami");
    assert_eq!(status, 200, "{body}");
    let (status, body) = request(&base, Some("brain_00"), "/api/sessions");
    assert_eq!(status, 401, "{body}");
    assert_eq!(
        refused("refused-probe"),
        [
            "auth: 403 client=refused-probe GET /api/sessions",
            "auth: 403 client=refused-probe POST /api/v1/distill",
        ]
    );

    // The UI names the client the proxy sent, and the route in place of the note path
    let user = [("remote-user", "refused-user")];
    let (status, body) = request_with(
        &base,
        None,
        "/ui/edit/notes/journal/hidden.md?x=secretword",
        &user,
    );
    assert_eq!(status, 403, "{body}");
    let (status, body) = request_with(&base, None, "/ui/eval?x=secretword", &user);
    assert_eq!(status, 403, "{body}");
    assert_eq!(
        refused("refused-user"),
        [
            "auth: 403 client=refused-user GET /ui/edit/{*path}",
            "auth: 403 client=refused-user GET /ui/eval",
        ]
    );

    // A 403 with no client behind it writes no line, so a caller with no token cannot fill the log
    let (status, body) = post_with(
        &base,
        "/ui/logout",
        &[("origin", "http://elsewhere.example")],
        &serde_json::json!({}),
    );
    assert_eq!(status, 403, "{body}");
    let all = REFUSED.lock().unwrap_or_else(PoisonError::into_inner);
    assert!(
        !all.iter().any(|line| line.contains("/ui/logout")),
        "{all:?}"
    );
    for secret in ["secret-id", "secretword", "hidden.md", probe.as_str()] {
        assert!(!all.iter().any(|line| line.contains(secret)), "{secret}");
    }
}

#[test]
fn a_client_with_no_grants_gets_401_so_a_spool_keeps_every_write() {
    let tree = Tree::new();
    // The acl file names no such client, as after a section is removed or the file is emptied
    let nobody = token::add(&tree.config, "nobody").unwrap();
    let reader = token::add(&tree.config, "reader").unwrap();
    let writer = Writer::open(&tree.config).unwrap();
    let server = spawn(
        tree.config.clone(),
        writer,
        &tree.acl,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let base = server.base();
    let handoff = |key: &str| {
        serde_json::json!({
            "project": "shop", "body": "Goal: none\n", "agent": "claude",
            "session": "s1", "idempotency_key": key
        })
    };

    let (status, body) = post(&base, Some(&nobody), "/api/handoff", &handoff("k0"));
    assert_eq!(
        (status, body.as_str()),
        (401, r#"{"error":"unauthorized"}"#)
    );
    let (status, body) = request(&base, Some(&nobody), "/api/search?q=publicword");
    assert_eq!(status, 401, "{body}");
    // A client with a grant is still told that this one write is outside it
    let (status, body) = post(&base, Some(&reader), "/api/handoff", &handoff("k1"));
    assert_eq!(status, 403, "{body}");
    // The UI answers such a token as before, with a 403
    let (status, body) = request(&base, Some(&nobody), "/ui?q=publicword");
    assert_eq!(status, 403, "{body}");
    assert!(!body.contains("publicword"), "{body}");

    let state = tempfile::tempdir().unwrap();
    let spool = Spool::new(state.path().to_path_buf());
    for key in ["k2", "k3"] {
        let write = SpooledWrite {
            path: "api/handoff".into(),
            protocol: None,
            body: handoff(key),
        };
        spool.store_write(key, &write).unwrap();
    }
    let agent = session::no_redirects(NO_WAIT, session::CONNECT_TIMEOUT);
    let stats = spool.flush_writes(&|write| session::send(&agent, &base, &nobody, write));
    assert_eq!((stats.sent, stats.rejected, stats.failed), (0, 0, 1));
    assert_eq!(spool.status().writes, 2);
    assert_eq!(spool.status().rejected, 0);
}
