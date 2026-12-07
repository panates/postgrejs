//! Which web pages may open a session.
//!
//! A WebSocket handshake is not subject to CORS: any page a user visits can open a connection to
//! the proxy, and the browser sends that page's origin in the `Origin` header. The proxy compares
//! it with a configured list and refuses the handshake for an origin that is not on it.

/// The browser origins allowed to open a session.
///
/// A request with no `Origin` header is allowed: browsers always send one on a WebSocket
/// handshake, so a request without one is not from a browser. Such a client can put any `Origin`
/// it likes in a request, so the header cannot keep it out. Only PostgreSQL's own authentication
/// does that.
#[derive(Debug, Clone, Default)]
pub struct Origins {
    any: bool,
    list: Vec<String>,
}

impl Origins {
    /// Allows every origin. Meant for development: any page the user opens can then reach the
    /// proxy with the user's cookies.
    pub fn any() -> Self {
        Self {
            any: true,
            list: Vec::new(),
        }
    }

    /// Allows the given origins, each written as `scheme://host` or `scheme://host:port`, such as
    /// `https://app.example.com`. `*` in the list allows every origin. An empty list allows none:
    /// only clients that send no `Origin` header, which browsers always do, can connect.
    ///
    /// # Errors
    ///
    /// Names the first entry that is not an `http` or `https` origin.
    pub fn new<I, S>(origins: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut allowed = Self::default();
        for origin in origins {
            let origin = origin.as_ref();
            if origin == "*" {
                allowed.any = true;
                continue;
            }
            // A trailing slash is forgiven here, where it is a typo in the configuration. A
            // browser never sends one.
            let normalized = normalize(origin.strip_suffix('/').unwrap_or(origin))
                .ok_or_else(|| format!("{origin:?} is not an origin such as https://app.example.com"))?;
            if !allowed.list.contains(&normalized) {
                allowed.list.push(normalized);
            }
        }
        Ok(allowed)
    }

    /// Whether a handshake with this `Origin` header, or none, may go ahead.
    pub fn allows(&self, origin: Option<&str>) -> bool {
        match origin {
            None => true,
            Some(_) if self.any => true,
            Some(origin) => normalize(origin).is_some_and(|o| self.list.contains(&o)),
        }
    }
}

/// `origin` in the form browsers send it: lowercase, and without the port when it is the
/// scheme's default. `None` for anything that is not an `http` or `https` origin, `null`
/// included, which sandboxed frames and local files send.
fn normalize(origin: &str) -> Option<String> {
    let lower = origin.to_ascii_lowercase();
    let (scheme, rest) = lower.split_once("://")?;
    let default_port = match scheme {
        "http" => "80",
        "https" => "443",
        _ => return None,
    };
    if rest.is_empty() || rest.contains(['/', '?', '#', '@']) {
        return None;
    }
    // An IPv6 host is bracketed, and its colons are not the port's.
    let (host, port) = match rest.rfind(':') {
        Some(i) if !rest[i..].contains(']') => (&rest[..i], Some(&rest[i + 1..])),
        _ => (rest, None),
    };
    if host.is_empty() {
        return None;
    }
    match port {
        None => Some(format!("{scheme}://{host}")),
        Some(p) if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) => None,
        Some(p) if p == default_port => Some(format!("{scheme}://{host}")),
        Some(p) => Some(format!("{scheme}://{host}:{p}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_a_listed_origin_however_it_is_written() {
        let origins = Origins::new(["https://App.Example.com/", "http://localhost:5173"]).unwrap();
        assert!(origins.allows(Some("https://app.example.com")));
        assert!(origins.allows(Some("https://app.example.com:443")));
        assert!(origins.allows(Some("http://localhost:5173")));
    }

    #[test]
    fn refuses_an_origin_that_differs_in_scheme_host_or_port() {
        let origins = Origins::new(["https://app.example.com"]).unwrap();
        assert!(!origins.allows(Some("http://app.example.com")));
        assert!(!origins.allows(Some("https://evil.example.com")));
        assert!(!origins.allows(Some("https://app.example.com:8443")));
        assert!(!origins.allows(Some("https://app.example.com.evil.com")));
        assert!(!origins.allows(Some("null")));
    }

    #[test]
    fn allows_a_client_that_sends_no_origin() {
        assert!(Origins::default().allows(None));
    }

    #[test]
    fn allows_no_browser_with_an_empty_list() {
        assert!(!Origins::default().allows(Some("https://app.example.com")));
    }

    #[test]
    fn allows_anything_with_a_star() {
        let origins = Origins::new(["*"]).unwrap();
        assert!(origins.allows(Some("https://anything.example")));
        assert!(origins.allows(Some("null")));
        assert!(Origins::any().allows(Some("http://localhost:3000")));
    }

    #[test]
    fn reads_ipv6_hosts() {
        let origins = Origins::new(["http://[::1]:8080"]).unwrap();
        assert!(origins.allows(Some("http://[::1]:8080")));
        assert!(!origins.allows(Some("http://[::1]")));
        assert_eq!(normalize("https://[::1]:443").as_deref(), Some("https://[::1]"));
    }

    #[test]
    fn refuses_to_configure_what_is_not_an_origin() {
        for bad in [
            "app.example.com",
            "ftp://x",
            "https://",
            "https://x/path",
            "https://x:port",
            "https://u@x",
        ] {
            assert!(Origins::new([bad]).is_err(), "{bad}");
        }
    }
}
