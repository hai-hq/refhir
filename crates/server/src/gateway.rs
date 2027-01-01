//! The gateway token: a secret that every request to the FHIR listener carries.
//!
//! A server without SMART leaves who may do what to a gateway in front of it. Without this, the
//! gateway is known only by where it is on the network, and whoever else can open a connection to
//! the port has every record behind it. With `[server] gateway_tokens` set, a request that does not
//! carry one of them in [`GATEWAY_HEADER`] is refused before anything looks at what it asks for, so
//! the refusal is the same for a tenant that exists and one that does not.
//!
//! The token says that the request came through the gateway, never who is calling: SMART, the admin
//! token, and the cluster secret are asked for as before.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{header, HeaderMap, HeaderValue, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::Router;
use sha2::{Digest, Sha256};

/// The request header that carries the gateway token. `Authorization` is the caller's own.
pub const GATEWAY_HEADER: &str = "x-refhir-gateway-token";
/// The fewest characters a gateway token may have.
const MIN_TOKEN_CHARS: usize = 16;
/// How often, at most, the log says that requests were refused.
const WARN_EVERY: Duration = Duration::from_secs(60);

/// The tokens a server takes, any of them, so that one can be replaced without a stop. A replica
/// sends the first to its primary.
#[derive(Clone)]
pub struct GatewayTokens {
    digests: Arc<[[u8; 32]]>,
    first: HeaderValue,
}

/// Says how many there are, and nothing of what they are.
impl std::fmt::Debug for GatewayTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "GatewayTokens({})", self.digests.len())
    }
}

impl GatewayTokens {
    /// The tokens as an operator gave them, or why they cannot be used. The reason names a token by
    /// its place in the list, since it goes to the log.
    pub fn new<T: AsRef<str>>(tokens: &[T]) -> Result<Self, String> {
        for (at, token) in tokens.iter().enumerate() {
            let (number, token) = (at + 1, token.as_ref());
            if token.chars().count() < MIN_TOKEN_CHARS {
                return Err(format!(
                    "gateway token {number} is shorter than {MIN_TOKEN_CHARS} characters; make one \
                     with `openssl rand -hex 32`"
                ));
            }
            // What a header can carry as it is. The comma separates tokens in the environment.
            if !token.chars().all(|c| c.is_ascii_graphic() && c != ',') {
                return Err(format!(
                    "gateway token {number} has a space, a comma or a character that is not ASCII, \
                     which a request header cannot carry safely"
                ));
            }
        }
        let first = tokens.first().ok_or("there is no gateway token")?;
        let mut first = HeaderValue::from_str(first.as_ref())
            .map_err(|_| "gateway token 1 is not a valid header value")?;
        first.set_sensitive(true);
        Ok(Self {
            digests: tokens
                .iter()
                .map(|token| Sha256::digest(token.as_ref().as_bytes()).into())
                .collect(),
            first,
        })
    }

    /// How many tokens are accepted.
    pub fn count(&self) -> usize {
        self.digests.len()
    }

    /// What this process sends to its primary, which holds the same tokens.
    pub(crate) fn own(&self) -> &HeaderValue {
        &self.first
    }

    /// [`GatewayTokens::own`] for a client that takes text.
    pub(crate) fn own_text(&self) -> &str {
        self.first.to_str().expect("a gateway token is ASCII")
    }

    /// Whether the request carries one of the tokens. The digests are compared, all of them and to
    /// the end, so the time it takes says nothing about how close a guess was.
    fn admits(&self, headers: &HeaderMap) -> bool {
        headers.get_all(GATEWAY_HEADER).iter().any(|given| {
            let given: [u8; 32] = Sha256::digest(given.as_bytes()).into();
            self.digests.iter().fold(false, |found, known| {
                let differs = given
                    .iter()
                    .zip(known)
                    .fold(0u8, |acc, (a, b)| acc | (a ^ b));
                found | (differs == 0)
            })
        })
    }
}

/// Whether `path` is one of the probes, which are open to everyone and name no tenant.
pub(crate) fn is_probe(path: &str) -> bool {
    matches!(path, "/livez" | "/readyz" | "/healthz")
}

struct Guard<F> {
    tokens: GatewayTokens,
    /// Which requests need no token.
    open: F,
    max_request_bytes: usize,
    refusals: Mutex<Refusals>,
}

/// Refusals the log has not said yet, and when it last said some.
#[derive(Default)]
struct Refusals {
    unsaid: u64,
    said: Option<Instant>,
}

/// `router`, for requests that carry one of `tokens` and those that `open` lets through without.
/// Every route the listener answers has to be in it: it goes around them all, once.
pub(crate) fn guard<F>(
    router: Router,
    tokens: Option<GatewayTokens>,
    max_request_bytes: usize,
    open: F,
) -> Router
where
    F: Fn(&Request<Body>) -> bool + Send + Sync + 'static,
{
    let Some(tokens) = tokens else {
        return router;
    };
    let guard = Arc::new(Guard {
        tokens,
        open,
        max_request_bytes,
        refusals: Mutex::default(),
    });
    router.layer(middleware::from_fn_with_state(guard, check::<F>))
}

async fn check<F>(
    State(guard): State<Arc<Guard<F>>>,
    mut request: Request<Body>,
    next: Next,
) -> Response
where
    F: Fn(&Request<Body>) -> bool + Send + Sync + 'static,
{
    if guard.tokens.admits(request.headers()) {
        // Nothing past this point has a use for it, and what is not there cannot be kept.
        request.headers_mut().remove(GATEWAY_HEADER);
        return next.run(request).await;
    }
    if (guard.open)(&request) {
        return next.run(request).await;
    }
    guard.note_refusal(&request);
    let xml = crate::http::prefers_xml(request.headers(), request.uri().query());
    crate::http::discard_body(request, guard.max_request_bytes).await;
    let mut response = crate::http::outcome_response(
        StatusCode::UNAUTHORIZED,
        "login",
        "this server answers only its gateway: the request has no right X-Refhir-Gateway-Token",
    );
    response.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("X-Refhir-Gateway-Token"),
    );
    crate::http::error_as_asked(response, xml, None).await
}

impl<F> Guard<F> {
    /// Logs that requests are refused, once in a while: each one would let whoever sends them fill
    /// the log. What was asked for is left out, since a path can name a patient.
    fn note_refusal(&self, request: &Request<Body>) {
        let mut refusals = self.refusals.lock().unwrap_or_else(|p| p.into_inner());
        refusals.unsaid += 1;
        if refusals.said.is_some_and(|at| at.elapsed() < WARN_EVERY) {
            return;
        }
        let from = request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(address)| address.ip().to_string());
        tracing::warn!(
            refused = refusals.unsaid,
            from = from.as_deref().unwrap_or("unknown"),
            "refused requests without a right gateway token (the address is the last one's)"
        );
        *refusals = Refusals {
            unsaid: 0,
            said: Some(Instant::now()),
        };
    }
}

#[cfg(test)]
mod tests;
