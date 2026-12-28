//! Decides who may talk to the local HTTP/WebSocket server.
//!
//! The server only listens on 127.0.0.1, but every web page the user opens can still
//! reach that address. It serves live key input, so a request is accepted only when it
//! comes from one of these:
//!
//! - our own pages (`/overlay` in OBS or a browser, `/control`): `Origin` equals `Host`
//! - an exported OBS file: it carries the token that was baked in when it was exported
//! - an OBS file exported before tokens existed: only from inside OBS, see
//!   [`is_obs_local_file`]
//! - programs that are not browsers: they send no `Origin`. A program running on this
//!   computer cannot be kept out here, because it can send any header it likes.

use axum::{
    extract::{Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use parking_lot::RwLock;
use std::sync::Arc;

use crate::state::AppState;

/// Everything the decision depends on.
#[derive(Debug, Clone, Copy, Default)]
pub struct Caller<'a> {
    pub path: &'a str,
    pub query: &'a str,
    pub host: Option<&'a str>,
    pub origin: Option<&'a str>,
    pub fetch_site: Option<&'a str>,
    pub user_agent: Option<&'a str>,
}

/// `Err` carries the reason shown in the 403 response.
pub fn check(caller: &Caller, token: &str) -> Result<(), &'static str> {
    // DNS rebinding: a site can point its own name at 127.0.0.1, but the browser then
    // sends that name as Host.
    let host = caller.host.ok_or("missing Host header")?;
    if !is_loopback_host(host) {
        return Err("unexpected Host header");
    }

    // The OAuth proxy sends the user back to /control, and pages hold no user data.
    if is_page(caller.path) {
        return Ok(());
    }

    match caller.origin {
        Some(origin) if is_same_origin(origin, host) => Ok(()),
        Some(origin) if caller.path == "/ws" => {
            if has_token(caller.query, token) || is_obs_local_file(origin, caller.user_agent) {
                Ok(())
            } else {
                Err("request from another site")
            }
        }
        Some(_) => Err("request from another site"),
        // Browsers leave Origin out of plain GETs, so those are told apart by
        // Sec-Fetch-Site.
        None => match caller.fetch_site {
            None | Some("same-origin") | Some("none") => Ok(()),
            Some(_) => Err("request from another site"),
        },
    }
}

/// Routes that only return a fixed page. Every other route is closed to other sites, so
/// a new route is protected unless it is added here.
pub fn is_page(path: &str) -> bool {
    matches!(
        path,
        "/" | "/overlay" | "/overlay.html" | "/control" | "/control.html"
    )
}

fn is_loopback_host(host: &str) -> bool {
    let (name, port) = match host.split_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (host, None),
    };
    let port_ok = port.is_none_or(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    port_ok && (name.eq_ignore_ascii_case("localhost") || name == "127.0.0.1")
}

fn is_same_origin(origin: &str, host: &str) -> bool {
    origin
        .strip_prefix("http://")
        .is_some_and(|authority| authority.eq_ignore_ascii_case(host))
}

/// OBS opens local files as `http://absolute/C:/...` through its own scheme handler
/// (`file://` in some builds). Neither can be the origin of a web page inside OBS, and
/// the user agent keeps ordinary browsers out.
///
/// `null` must never be accepted here: it is what a local file sends in a browser, but
/// also what any web page can send from a sandboxed iframe.
fn is_obs_local_file(origin: &str, user_agent: Option<&str>) -> bool {
    matches!(origin, "http://absolute" | "file://")
        && user_agent.is_some_and(|agent| agent.contains(" OBS/"))
}

fn has_token(query: &str, token: &str) -> bool {
    !token.is_empty()
        && query
            .split('&')
            .filter_map(|pair| pair.strip_prefix("token="))
            .any(|given| constant_time_eq(given.as_bytes(), token.as_bytes()))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y)) == 0
}

/// Middleware for every route of the local server.
pub async fn guard(
    State(state): State<Arc<RwLock<AppState>>>,
    request: Request,
    next: Next,
) -> Response {
    let verdict = {
        let headers = request.headers();
        let caller = Caller {
            path: request.uri().path(),
            query: request.uri().query().unwrap_or(""),
            host: text(headers, header::HOST.as_str()),
            origin: text(headers, header::ORIGIN.as_str()),
            fetch_site: text(headers, "sec-fetch-site"),
            user_agent: text(headers, header::USER_AGENT.as_str()),
        };
        check(&caller, &state.read().overlay_token)
    };

    let mut response = match verdict {
        Ok(()) => next.run(request).await,
        Err(reason) => (StatusCode::FORBIDDEN, format!("KeyViewer: {reason}")).into_response(),
    };
    let headers = response.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    // Stops other sites from loading our responses as scripts, images or styles.
    // Framing /overlay still works, so scenes that embed it are unaffected.
    headers.insert(
        "cross-origin-resource-policy",
        HeaderValue::from_static("same-origin"),
    );
    response
}

/// A header that is present but unreadable must not look like an absent one, because an
/// absent Origin is allowed.
fn text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .map(|value| value.to_str().unwrap_or("<unreadable>"))
}

/// Random lowercase hex from the operating system.
pub fn random_hex(bytes: usize) -> Result<String, String> {
    let mut buffer = vec![0u8; bytes];
    getrandom::fill(&mut buffer).map_err(|e| format!("No random numbers available: {e}"))?;
    Ok(buffer.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";
    const CHROME: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/159.0.0.0 Safari/537.36";
    const OBS: &str =
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/138.0.0.0 Safari/537.36 OBS/33.0.3";

    fn ws<'a>(origin: Option<&'a str>, agent: &'a str, query: &'a str) -> Caller<'a> {
        Caller {
            path: "/ws",
            query,
            host: Some("localhost:8000"),
            origin,
            fetch_site: None,
            user_agent: Some(agent),
        }
    }

    #[test]
    fn key_stream_is_open_to_our_pages_and_obs_files_only() {
        let with_token = format!("targetMode=all&token={TOKEN}");
        let wrong_token = format!("token={}", "f".repeat(32));
        let cases: &[(Option<&str>, &str, &str, bool)] = &[
            // OBS browser source and browser tab on /overlay
            (Some("http://localhost:8000"), OBS, "", true),
            (Some("http://localhost:8000"), CHROME, "", true),
            // Exported file with its token, opened in OBS or elsewhere
            (Some("null"), CHROME, &with_token, true),
            (Some("http://absolute"), OBS, &with_token, true),
            // Files exported by v1.1.8 and older, opened in OBS
            (Some("http://absolute"), OBS, "targetMode=all", true),
            (Some("file://"), OBS, "", true),
            // Not a browser
            (None, "curl/8", "", true),
            // Web pages, including their sandboxed iframes
            (
                Some("https://evil.example"),
                CHROME,
                "targetMode=all",
                false,
            ),
            (Some("null"), CHROME, "targetMode=all", false),
            // Third-party widgets running inside OBS
            (Some("https://widget.example"), OBS, "", false),
            (Some("null"), OBS, "", false),
            // Another service on this computer
            (Some("http://localhost:3000"), CHROME, "", false),
            (Some("http://127.0.0.1:8000"), CHROME, "", false),
            (Some("https://localhost:8000"), CHROME, "", false),
            // OBS origins without OBS, and look-alikes
            (Some("http://absolute"), CHROME, "", false),
            (Some("file://"), CHROME, "", false),
            (
                Some("http://localhost:8000.evil.example"),
                CHROME,
                "",
                false,
            ),
            (Some("http://absolute.evil.example"), OBS, "", false),
            // Bad tokens
            (Some("null"), CHROME, &wrong_token, false),
            (Some("null"), CHROME, "token=", false),
            (Some("null"), CHROME, "token", false),
        ];
        for (origin, agent, query, allowed) in cases {
            let result = check(&ws(*origin, agent, query), TOKEN);
            assert_eq!(
                result.is_ok(),
                *allowed,
                "{origin:?} {agent} {query}: {result:?}"
            );
        }
    }

    #[test]
    fn an_unset_token_matches_nothing() {
        for query in ["token=", "token", ""] {
            assert!(check(&ws(Some("null"), CHROME, query), "").is_err());
        }
    }

    #[test]
    fn only_loopback_names_are_accepted_as_host() {
        for (host, allowed) in [
            (Some("localhost:8000"), true),
            (Some("LOCALHOST:8000"), true),
            (Some("127.0.0.1:8000"), true),
            (Some("localhost"), true),
            (Some("rebind.evil.example:8000"), false),
            (Some("localhost.evil.example:8000"), false),
            (Some("127.0.0.1.evil.example"), false),
            (Some("localhost:"), false),
            (Some("localhost:80@evil.example"), false),
            (Some("192.168.0.5:8000"), false),
            (Some(""), false),
            (None, false),
        ] {
            for path in ["/ws", "/overlay", "/control", "/api/windows"] {
                let caller = Caller {
                    path,
                    host,
                    ..Caller::default()
                };
                assert_eq!(check(&caller, TOKEN).is_ok(), allowed, "{host:?} {path}");
            }
        }
    }

    #[test]
    fn a_rebound_site_is_rejected_even_when_origin_equals_host() {
        let caller = Caller {
            path: "/ws",
            host: Some("evil.example:8000"),
            origin: Some("http://evil.example:8000"),
            ..Caller::default()
        };
        assert!(check(&caller, TOKEN).is_err());
    }

    #[test]
    fn data_routes_reject_other_sites_but_pages_can_be_opened_from_links() {
        for (path, site, allowed) in [
            ("/api/windows", Some("same-origin"), true),
            ("/api/windows", Some("none"), true),
            ("/api/windows", None, true),
            ("/api/windows", Some("cross-site"), false),
            ("/api/windows", Some("same-site"), false),
            ("/obs-local-file", Some("same-origin"), true),
            ("/obs-local-file", Some("cross-site"), false),
            ("/js/cloud-auth.js", Some("cross-site"), false),
            ("/some/future/route", Some("cross-site"), false),
            // The OAuth proxy redirects here
            ("/control", Some("cross-site"), true),
            ("/overlay", Some("cross-site"), true),
        ] {
            let caller = Caller {
                path,
                host: Some("localhost:8000"),
                fetch_site: site,
                ..Caller::default()
            };
            assert_eq!(check(&caller, TOKEN).is_ok(), allowed, "{path} {site:?}");
        }
    }

    #[test]
    fn the_token_opens_the_key_stream_and_nothing_else() {
        let query = format!("token={TOKEN}");
        for path in ["/api/windows", "/api/key-style", "/obs-local-file"] {
            let caller = Caller {
                path,
                query: &query,
                host: Some("localhost:8000"),
                origin: Some("null"),
                ..Caller::default()
            };
            assert!(check(&caller, TOKEN).is_err(), "{path}");
        }
    }

    #[test]
    fn an_unreadable_origin_does_not_count_as_absent() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_bytes(b"http://\xff").unwrap(),
        );
        let origin = text(&headers, "origin");
        assert!(origin.is_some());
        assert!(check(&ws(origin, CHROME, ""), TOKEN).is_err());
    }

    #[test]
    fn random_hex_has_the_requested_length_and_varies() {
        let (a, b) = (random_hex(32).unwrap(), random_hex(32).unwrap());
        assert_eq!(a.len(), 64);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }
}
