// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Flipper FZCO

//! Which web pages may talk to the installer from another origin.
//!
//! The installer's own page needs none of this. A recovery page served from
//! elsewhere — the hosted one, or one on `localhost` while it is developed —
//! does: the browser shows it a response only if the response names its
//! origin, and sends a `PUT` with a bundle only after an `OPTIONS` preflight
//! says it may.
//!
//! Allowed: the installer's own origin, the hosted recovery page
//! ([`RECOVERY_ORIGIN`]), loopback origins (`localhost`, `127.0.0.1`, `[::1]`,
//! any port), and every origin given with `--web-allow-origin`. A request from
//! any other origin that would change something is refused outright rather than
//! only hidden from the page, so a site the user happens to have open cannot
//! start an install.

/// The origin of Flipper One Web Recovery, which uploads the installer in
/// maskrom mode and then sends it a bundle:
/// <https://flipperdevices.github.io/flipperone-web-recovery/>.
pub const RECOVERY_ORIGIN: &str = "https://flipperdevices.github.io";

/// The origin a request came from, if the browser said, and whether it may
/// read responses and send changes.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// No `Origin` header: `curl`, a client app, or a plain navigation.
    NoOrigin,
    /// The installer's own page.
    SameOrigin,
    /// Another origin, allowed: responses carry CORS headers for it.
    Allowed(String),
    /// Another origin, not allowed.
    Refused(String),
}

/// Judge a request's `Origin` against the `Host` it was sent to.
pub fn judge(origin: Option<&str>, host: Option<&str>, extra: &[String]) -> Verdict {
    let Some(origin) = origin.map(str::trim).filter(|o| !o.is_empty()) else {
        return Verdict::NoOrigin;
    };
    let norm = normalize(origin);
    // Only a request that reached the installer by address can come from its
    // own page. A name may be one that a site has rebound to the installer's
    // address, and the browser then sends that site's requests here with its
    // own name as both the host and the origin.
    if let Some(host) = host.map(|h| h.trim().to_ascii_lowercase()) {
        if host_of(&host).is_some_and(is_address)
            && (norm == format!("http://{host}") || norm == format!("https://{host}"))
        {
            return Verdict::SameOrigin;
        }
    }
    if is_loopback(&norm) || norm == RECOVERY_ORIGIN || extra.iter().any(|e| normalize(e) == norm) {
        Verdict::Allowed(origin.to_string())
    } else {
        Verdict::Refused(origin.to_string())
    }
}

/// Check and tidy an origin given on the command line.
pub fn parse_origin(s: &str) -> Result<String, String> {
    let norm = normalize(s);
    let rest = norm
        .strip_prefix("http://")
        .or_else(|| norm.strip_prefix("https://"))
        .ok_or_else(|| format!("'{s}' is not an http:// or https:// origin"))?;
    if rest.contains(['/', '?', '#', '@', ' ']) || !host_of(rest).is_some_and(|h| !h.is_empty()) {
        return Err(format!(
            "'{s}' is not an origin: give scheme, host and port only, like https://example.com"
        ));
    }
    Ok(norm)
}

fn normalize(s: &str) -> String {
    s.trim().trim_end_matches('/').to_ascii_lowercase()
}

fn is_loopback(norm: &str) -> bool {
    let Some(rest) = norm
        .strip_prefix("http://")
        .or_else(|| norm.strip_prefix("https://"))
    else {
        return false;
    };
    host_of(rest).is_some_and(|host| matches!(host, "localhost" | "127.0.0.1" | "[::1]"))
}

/// The host in `host[:port]`, IPv6 addresses in their brackets; `None` when
/// what follows the host is not a port.
fn host_of(authority: &str) -> Option<&str> {
    let host = if authority.starts_with('[') {
        // [::1] or [::1]:port
        authority.split_inclusive(']').next().unwrap_or(authority)
    } else {
        authority.split(':').next().unwrap_or(authority)
    };
    match authority[host.len()..].strip_prefix(':') {
        None if authority.len() == host.len() => Some(host),
        Some(p) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => Some(host),
        _ => None,
    }
}

/// Whether `host` is an address rather than a name, `localhost` counting as
/// one: no site can have a browser send that as its host.
fn is_address(host: &str) -> bool {
    host == "localhost"
        || host.parse::<std::net::Ipv4Addr>().is_ok()
        || host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .is_some_and(|h| h.parse::<std::net::Ipv6Addr>().is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn judges_origins() {
        let extra = vec!["https://recovery.example.com".to_string()];
        let j = |o: Option<&str>, h: Option<&str>| judge(o, h, &extra);
        assert_eq!(j(None, Some("192.168.241.1")), Verdict::NoOrigin);
        assert_eq!(
            j(Some("http://192.168.241.1"), Some("192.168.241.1")),
            Verdict::SameOrigin
        );
        assert_eq!(
            j(Some("http://10.0.0.5:8080"), Some("10.0.0.5:8080")),
            Verdict::SameOrigin
        );
        assert_eq!(
            j(Some("http://[fe80::1]"), Some("[FE80::1]")),
            Verdict::SameOrigin
        );
        // A name is no proof: it may be a site rebound to the installer's
        // address, and then it is judged like any other origin.
        assert_eq!(
            j(Some("http://rebound.example"), Some("rebound.example")),
            Verdict::Refused("http://rebound.example".to_string())
        );
        assert_eq!(
            j(Some("http://box.local:8080"), Some("box.local:8080")),
            Verdict::Refused("http://box.local:8080".to_string())
        );
        for ok in [
            "http://localhost:8765",
            "http://localhost",
            "http://127.0.0.1:3000",
            "https://[::1]:8443",
            "https://recovery.example.com",
            "https://Recovery.Example.com/",
            "https://flipperdevices.github.io",
        ] {
            assert!(
                matches!(j(Some(ok), Some("192.168.241.1")), Verdict::Allowed(_)),
                "{ok}"
            );
        }
        for bad in [
            "https://evil.example",
            "http://localhost.evil.example",
            "http://127.0.0.1.evil.example",
            "http://localhost:80x",
            "http://recovery.example.com",
            "http://flipperdevices.github.io",
            "https://evil.github.io",
            "null",
        ] {
            let v = j(Some(bad), Some("192.168.241.1"));
            assert!(matches!(v, Verdict::Refused(_)), "{bad}");
        }
    }

    #[test]
    fn parses_command_line_origins() {
        assert_eq!(
            parse_origin("https://Example.com/").unwrap(),
            "https://example.com"
        );
        assert_eq!(
            parse_origin("http://10.0.0.5:8000").unwrap(),
            "http://10.0.0.5:8000"
        );
        assert!(parse_origin("example.com").is_err());
        assert!(parse_origin("https://example.com/recovery").is_err());
        assert!(parse_origin("https://").is_err());
        assert!(parse_origin("https://example.com:abc").is_err());
        assert!(parse_origin("https://example.com:").is_err());
        assert!(parse_origin("https://:8000").is_err());
        assert_eq!(
            parse_origin("http://[::1]:8000").unwrap(),
            "http://[::1]:8000"
        );
    }
}
