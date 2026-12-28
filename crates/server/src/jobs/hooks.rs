//! Where a rest-hook notification may be sent: to a public address, or to an origin that the
//! operator listed.

use url::{Host, Url};

use super::{PublicOnly, HTTP_TIMEOUT};

/// A scheme, a host and a port, as in `http://ops.internal:3301`. Two are the same only when all
/// three are, once the URL parser has read them: it lowers the case of a name and fills in the
/// port that a scheme has of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookOrigin {
    scheme: String,
    host: Host<String>,
    port: u16,
}

impl HookOrigin {
    /// Reads an origin as an operator writes one. Whatever else a URL can hold is refused: a path
    /// or a wildcard in the list would look as if it said something. The error does not repeat the
    /// text, which can hold a password.
    pub fn parse(text: &str) -> Result<Self, String> {
        let wrong = |what: &str| {
            Err(format!(
                "{what}: write a scheme, a host and a port, such as \"http://ops.internal:3301\""
            ))
        };
        let Ok(url) = Url::parse(text) else {
            return wrong("is not a URL");
        };
        let Some(origin) = Self::of(&url) else {
            return wrong("is not an http or https URL");
        };
        if !url.username().is_empty() || url.password().is_some() {
            return wrong("has a user name or a password");
        }
        if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
            return wrong("has more after the host and the port");
        }
        if matches!(&origin.host, Host::Domain(name) if name.contains('*')) {
            return wrong("has a wildcard, and each host is named in full");
        }
        Ok(origin)
    }

    /// Where a request to `url` goes, if it is one that a notification can be sent to.
    fn of(url: &Url) -> Option<Self> {
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        Some(Self {
            scheme: url.scheme().to_string(),
            host: url.host()?.to_owned(),
            port: url.port_or_known_default()?,
        })
    }
}

/// What sends notifications. It does not follow redirects: a notification that is redirected has
/// not been delivered, a 301, 302 or 303 would turn the POST into a GET the receiver never sees as
/// one, and the headers (which can hold a credential) must not follow it to another host.
pub(super) struct Hooks {
    /// Connects only to public addresses. The check is made on the addresses the name resolves to
    /// as it connects, so a name that resolves to a private address (or to a public one when it is
    /// written and a private one later) is refused all the same.
    public: ureq::Agent,
    /// Connects to any address.
    any: ureq::Agent,
    /// Whether every endpoint may be at any address.
    private: bool,
    /// The origins that may be at any address where the rest may not.
    allowed: Vec<HookOrigin>,
}

impl Hooks {
    pub(super) fn new(private: bool, allowed: &[HookOrigin]) -> Self {
        let builder = || ureq::AgentBuilder::new().timeout(HTTP_TIMEOUT).redirects(0);
        Self {
            public: builder().resolver(PublicOnly).build(),
            any: builder().build(),
            private,
            allowed: allowed.to_vec(),
        }
    }

    /// A `POST` to `endpoint`, or `None` where it is not an http or https URL.
    ///
    /// The endpoint is parsed once, and the URL that is judged is the one that is dialled. So what
    /// its text looks like does not matter (a listed host in the place of a user name, another
    /// port, a dot after the name): the origin compared is where the request goes.
    pub(super) fn post(&self, endpoint: &str) -> Option<ureq::Request> {
        let url = Url::parse(endpoint).ok()?;
        let origin = HookOrigin::of(&url)?;
        let agent = if self.private || self.allowed.contains(&origin) {
            &self.any
        } else {
            &self.public
        };
        Some(agent.request_url("POST", &url))
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::super::{http_post, NOT_PUBLIC};
    use super::*;

    fn origin(text: &str) -> HookOrigin {
        HookOrigin::parse(text).unwrap()
    }

    fn send(hooks: &Hooks, url: &str) -> Result<(), String> {
        http_post(hooks, url, &[], "1/Patient/p/_history/1", "")
    }

    /// A receiver on this machine that accepts everything, and how many requests it got.
    fn receiver() -> (u16, Arc<AtomicUsize>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let counted = hits.clone();
        std::thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                let mut request = Vec::new();
                let mut buffer = [0_u8; 1024];
                while !request.windows(4).any(|end| end == b"\r\n\r\n") {
                    match stream.read(&mut buffer) {
                        Ok(read) if read > 0 => request.extend_from_slice(&buffer[..read]),
                        _ => break,
                    }
                }
                counted.fetch_add(1, Ordering::SeqCst);
                let _ = stream.write_all(
                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        (port, hits)
    }

    #[test]
    fn only_a_listed_origin_is_reached_at_a_private_address() {
        let (port, hits) = receiver();
        let (other, other_hits) = receiver();
        let hooks = Hooks::new(
            false,
            &[
                origin(&format!("http://127.0.0.1:{port}")),
                origin(&format!("http://localhost:{port}/")),
                origin("http://allowed.example"),
            ],
        );
        for (sent, url) in [
            format!("http://127.0.0.1:{port}/hook?a=b"),
            // The same origin once it is parsed: the case of a name and of a scheme, another way to
            // write an address, a user name of its own.
            format!("HTTP://LocalHost:{port}/hook"),
            format!("http://2130706433:{port}/hook"),
            format!("http://user:secret@127.0.0.1:{port}/hook"),
        ]
        .iter()
        .enumerate()
        {
            assert_eq!(send(&hooks, url), Ok(()), "{url}");
            assert_eq!(hits.load(Ordering::SeqCst), sent + 1, "{url}");
        }
        let delivered = hits.load(Ordering::SeqCst);
        for url in [
            // Another port, another scheme, another private host.
            format!("http://127.0.0.1:{other}/hook"),
            "http://127.0.0.1/hook".to_string(),
            format!("https://127.0.0.1:{port}/hook"),
            format!("http://127.0.0.2:{port}/hook"),
            format!("http://[::1]:{port}/hook"),
            format!("http://[::ffff:127.0.0.1]:{port}/hook"),
            "http://10.0.0.5/".to_string(),
            // A listed host where a user name goes, and in the path and the query of another.
            "http://allowed.example@10.0.0.5/".to_string(),
            format!("http://127.0.0.1:{port}@10.0.0.5/"),
            format!("http://127.0.0.1:{other}/http://127.0.0.1:{port}/"),
            format!("http://127.0.0.1:{other}/?http://127.0.0.1:{port}"),
            format!("http://127.0.0.1:{other}\\@127.0.0.1:{port}/"),
        ] {
            assert_eq!(send(&hooks, &url), Err(NOT_PUBLIC.to_string()), "{url}");
        }
        // Another name, whether or not this machine resolves it with the dot.
        assert!(send(&hooks, &format!("http://localhost.:{port}/hook")).is_err());
        assert_eq!(hits.load(Ordering::SeqCst), delivered);
        assert_eq!(other_hits.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn an_entry_of_the_list_is_an_origin_and_nothing_more() {
        assert_eq!(
            origin("https://Ops.Internal"),
            origin("https://ops.internal:443/")
        );
        assert_ne!(
            origin("https://ops.internal"),
            origin("http://ops.internal")
        );
        assert_ne!(
            origin("http://ops.internal."),
            origin("http://ops.internal")
        );
        for bad in [
            "",
            "ops.internal",
            "ops.internal:3301",
            "10.0.0.0/8",
            "ftp://ops.internal",
            "blob:http://ops.internal",
            "http://",
            "http://ops.internal:99999",
            "http://*.internal",
            "http://ops.internal/hooks",
            "http://ops.internal?x",
            "http://ops.internal#x",
            "http://user@ops.internal",
            "http://user:hunter2@ops.internal",
        ] {
            let err = HookOrigin::parse(bad).unwrap_err();
            assert!(!err.contains("hunter2"), "{err}");
        }
    }
}
