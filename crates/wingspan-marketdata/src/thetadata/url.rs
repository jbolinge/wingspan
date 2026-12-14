//! The one validator of a Theta Terminal base URL.
//!
//! `base_url` is the only provider setting that arrives from the webview as
//! free text, so it is checked in exactly one place — here — and both the
//! app's config validation (and so the settings patch) and
//! [`ThetaDataConfig::new`](super::ThetaDataConfig::new) call it.
//!
//! Two rules matter more than the rest:
//!
//! * **No path other than `/v3`.** The client builds every URL as
//!   `{base_url}{endpoint path}` from a closed set of read paths
//!   ([`Endpoint`](super::Endpoint)); a base URL that carried a path of its
//!   own — `/v3/terminal` say — could steer one of those under a prefix the
//!   closed set was never meant to reach. So any other path is refused rather
//!   than trimmed.
//! * **The host spelling is kept verbatim.** The terminal answers 476 when the
//!   machine switches between `127.0.0.1` and `localhost` while it runs, so
//!   `localhost` must never be "helpfully" rewritten to the loopback address.

use reqwest::Url;

use super::API_PREFIX;

/// The canonical form of a Theta Terminal base URL, or the reason it is not
/// one. Used by BOTH `wingspan_app::config::Config::validate` (and so by the
/// settings patch) and [`ThetaDataConfig::new`](super::ThetaDataConfig::new).
///
/// `Ok` is `"{scheme}://{host}[:{port}]/v3"`: trimmed, a trailing `/`
/// dropped, `/v3` appended when absent, the host lower-cased and the default
/// port dropped by [`Url`], an IPv6 host in brackets. A non-loopback host is
/// allowed — the terminal's own config may bind it elsewhere.
pub fn normalize_base_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("it is empty".to_string());
    }
    let url = Url::parse(trimmed).map_err(|err| format!("it is not a URL ({err})"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("it must start with http:// or https://".to_string());
    }
    let host = match url.host_str() {
        Some(host) if !host.is_empty() => host.to_string(),
        _ => return Err("it has no host".to_string()),
    };
    if !url.username().is_empty() || url.password().is_some() {
        return Err("it must not carry a user name or password".to_string());
    }
    if url.query().is_some() {
        return Err("it must not carry a query string".to_string());
    }
    if url.fragment().is_some() {
        return Err("it must not carry a fragment".to_string());
    }
    let path = url.path().trim_end_matches('/');
    if !(path.is_empty() || path == API_PREFIX) {
        return Err(
            "it must be the terminal's address with no path other than /v3, like \
             http://127.0.0.1:25503/v3"
                .to_string(),
        );
    }
    let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
    Ok(format!("{}://{host}{port}{API_PREFIX}", url.scheme()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATH_REASON: &str = "it must be the terminal's address with no path other than /v3, \
                               like http://127.0.0.1:25503/v3";

    #[test]
    fn good_urls_normalize_to_one_canonical_form() {
        for (raw, want) in [
            (" http://127.0.0.1:25503 ", "http://127.0.0.1:25503/v3"),
            ("http://127.0.0.1:25503/", "http://127.0.0.1:25503/v3"),
            ("http://127.0.0.1:25503/v3", "http://127.0.0.1:25503/v3"),
            ("http://127.0.0.1:25503/v3/", "http://127.0.0.1:25503/v3"),
            ("http://127.0.0.1:25503/v3//", "http://127.0.0.1:25503/v3"),
            // Never rewritten to 127.0.0.1: the terminal answers 476 when the
            // spelling changes under it.
            ("http://localhost:25503/v3/", "http://localhost:25503/v3"),
            ("HTTP://LocalHost:25503", "http://localhost:25503/v3"),
            // A non-loopback host is allowed.
            ("http://192.168.1.20:25503", "http://192.168.1.20:25503/v3"),
            ("https://theta.lan", "https://theta.lan/v3"),
            // The default port is dropped by the parser.
            ("http://127.0.0.1:80/v3", "http://127.0.0.1/v3"),
            ("http://[::1]:25503", "http://[::1]:25503/v3"),
        ] {
            assert_eq!(normalize_base_url(raw).as_deref(), Ok(want), "{raw}");
        }
    }

    #[test]
    fn bad_urls_say_why_in_a_sentence() {
        let reason = |raw: &str| normalize_base_url(raw).unwrap_err();
        assert_eq!(reason(""), "it is empty");
        assert_eq!(reason("   "), "it is empty");
        assert!(reason("127.0.0.1:25503").starts_with("it is not a URL ("));
        assert!(reason("not a url").starts_with("it is not a URL ("));
        assert_eq!(reason("ftp://x"), "it must start with http:// or https://");
        assert_eq!(
            reason("file:///tmp/x"),
            "it must start with http:// or https://"
        );
        assert_eq!(
            reason("http://user:pw@127.0.0.1:25503"),
            "it must not carry a user name or password"
        );
        assert_eq!(
            reason("http://user@127.0.0.1:25503"),
            "it must not carry a user name or password"
        );
        assert_eq!(
            reason("http://127.0.0.1:25503/v3?format=csv"),
            "it must not carry a query string"
        );
        assert_eq!(
            reason("http://127.0.0.1:25503/?"),
            "it must not carry a query string"
        );
        assert_eq!(
            reason("http://127.0.0.1:25503/v3#x"),
            "it must not carry a fragment"
        );
        assert_eq!(
            reason("http://127.0.0.1:25503/v3#"),
            "it must not carry a fragment"
        );
    }

    #[test]
    fn no_path_can_steer_a_request_under_the_terminal_endpoints() {
        for raw in [
            "http://127.0.0.1:25503/v3/terminal/shutdown",
            "http://127.0.0.1:25503/v3/terminal",
            "http://127.0.0.1:25503/v2",
            "http://127.0.0.1:25503/v3/option",
            "http://127.0.0.1:25503/api/v3",
            "http://127.0.0.1:25503/V3x",
        ] {
            assert_eq!(normalize_base_url(raw).unwrap_err(), PATH_REASON, "{raw}");
        }
    }
}
