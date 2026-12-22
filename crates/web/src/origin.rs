//! The TCP listener and the browser's HTTPS origin can have different ports.
use anyhow::{Context, Result, ensure};
use axum::{extract::Request, http::header};
use std::net::SocketAddr;

pub fn direct(listen: SocketAddr) -> String {
    let origin = format!("https://{listen}");
    origin.strip_suffix(":443").unwrap_or(&origin).to_owned()
}

pub fn parse(input: &str) -> Result<String> {
    const EXPECTED: &str = "Enter an HTTPS origin such as https://vilicus.example.com";
    let input = input.trim().to_ascii_lowercase();
    let raw = input.strip_suffix('/').unwrap_or(&input);
    let url = url::Url::parse(raw).ok().context(EXPECTED)?;
    let Some(url::Host::Domain(host)) = url.host() else {
        anyhow::bail!(EXPECTED)
    };
    let canonical = url.origin().ascii_serialization();
    // Require a literal DNS name. Do not silently discard paths, credentials,
    // escapes or other syntax that a URL parser might normalize away.
    ensure!(
        url.scheme() == "https"
            && url.port() != Some(0)
            && (raw == canonical || (url.port().is_none() && raw == format!("{canonical}:443")))
            && host.len() <= 253
            && host.split('.').all(|label| {
                (1..=63).contains(&label.len())
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            }),
        EXPECTED
    );
    Ok(canonical)
}

/// Set by the outer layer before any authentication or CORS processing.
#[derive(Clone, Debug)]
pub struct Destination(pub String);

pub struct Origins {
    pub direct: String,
    pub named: Option<String>,
}

impl Origins {
    pub fn preferred(&self) -> &str {
        self.named.as_deref().unwrap_or(&self.direct)
    }

    /// Require the proxy to preserve Host. Forwarded headers cannot add origins.
    pub fn destination(&self, req: &Request) -> Option<Destination> {
        let mut hosts = req.headers().get_all(header::HOST).iter();
        let host = hosts.next().map(|h| h.to_str()).transpose().ok()?;
        if hosts.next().is_some() {
            return None;
        }
        let authority = req.uri().authority().map(|a| a.as_str());
        let target = authority.or(host)?;
        if let Some(host) = host
            && !host.eq_ignore_ascii_case(target)
        {
            return None;
        }
        let canonical = target.strip_suffix(":443").unwrap_or(target);
        if target != canonical {
            let authority = canonical.parse::<axum::http::uri::Authority>().ok()?;
            if authority.port().is_some() {
                return None;
            }
        }
        std::iter::once(&self.direct)
            .chain(self.named.iter())
            .find(|o| {
                o.strip_prefix("https://")
                    .is_some_and(|s| s.eq_ignore_ascii_case(canonical))
            })
            .cloned()
            .map(Destination)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;

    #[test]
    fn only_literal_https_dns_origins_are_accepted() {
        assert_eq!(
            parse("https://Desk.Example:443/").unwrap(),
            "https://desk.example"
        );
        assert_eq!(
            parse("https://desk.example:8443").unwrap(),
            "https://desk.example:8443"
        );
        for bad in [
            "http://desk.example",
            "https://a@desk.example",
            "https://desk.example/ui",
            "https://desk.example/a/..",
            "https://desk.example?",
            "https://desk.example#x",
            "https://desk.example:0",
            "https://desk.example:65536",
            "https://*.example",
            "https://127.0.0.1",
            "https://[::1]",
            "https://0x7f000001",
            "https://desk..example",
            "https://desk.example.",
            "https://-desk.example",
            "https://desk.example\\",
            "https://desk.example:443:443",
            "https://desk.example%2f",
            "https://d<e.sk",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn target_must_match_the_listener_or_the_configured_authority() {
        let origins = Origins {
            direct: direct("[::1]:443".parse().unwrap()),
            named: Some("https://desk.example:8443".into()),
        };
        let request = |host: &str| {
            Request::get("/")
                .header("Host", host)
                .header("X-Forwarded-Host", "desk.example:8443")
                .body(Body::empty())
                .unwrap()
        };
        assert_eq!(
            origins.destination(&request("[::1]")).unwrap().0,
            "https://[::1]"
        );
        assert_eq!(
            origins
                .destination(&request("DESK.example:8443"))
                .unwrap()
                .0,
            origins.preferred()
        );
        for host in [
            "other.example",
            "desk.example",
            "desk.example:443",
            "desk.example:8443:443",
        ] {
            assert!(origins.destination(&request(host)).is_none());
        }
        let mut req = request("[::1]:443");
        *req.uri_mut() = "https://desk.example:8443/".parse().unwrap();
        assert!(origins.destination(&req).is_none());
        req.headers_mut().remove(header::HOST);
        assert_eq!(origins.destination(&req).unwrap().0, origins.preferred());
    }
}
