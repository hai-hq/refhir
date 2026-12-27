//! Access tokens issued by an authorization server the server trusts (SMART App Launch 2.2 with
//! the authorization server apart from the resource server, and RFC 9068 JWT access tokens).
//!
//! The server verifies such a token with the keys the authorization server publishes, and then
//! treats it as one of its own: the same [`Token`], so the same scope, compartment, audit and
//! `/sync` checks hold. A token that fails any check is refused, and never served as a request
//! that has no token.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use jsonwebtoken::jwk::{AlgorithmParameters, EllipticCurve, Jwk, KeyAlgorithm, PublicKeyUse};
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::store::{is_loopback_host, normalize_patient_id, parse_http_uri};
use super::Token;

/// How long a fetched key set is used before it is fetched again.
const JWKS_TTL: Duration = Duration::from_secs(3600);
/// The shortest time between two fetches that an unknown `kid` causes, so tokens with made-up
/// key ids cannot make the server flood the authorization server.
const REFETCH_MIN: Duration = Duration::from_secs(10);
/// How long a fetch may take.
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);
/// The largest key set the server reads.
const JWKS_MAX_BYTES: u64 = 1024 * 1024;
/// Clock skew allowed for `exp` and `nbf`, in seconds.
const LEEWAY: u64 = 30;
/// The most verified tokens kept in memory.
const VERIFIED_MAX: usize = 10_000;

/// The authorization server a server trusts, as the admin API takes it (`smart_trust`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SmartTrust {
    /// The `iss` its tokens carry, compared exactly.
    pub issuer: String,
    /// Where its signing keys are published.
    pub jwks_uri: String,
    /// The `aud` its tokens must carry. `None`: the server's public URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audience: Option<String>,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revocation_endpoint: Option<String>,
    #[serde(default)]
    pub scopes_supported: Vec<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

impl SmartTrust {
    /// The settings, checked, with addresses kept as given.
    pub fn validate(&self) -> Result<(), String> {
        if self.issuer.trim().is_empty() || self.issuer.contains(char::is_whitespace) {
            return Err("smart_trust.issuer must be a URL with no spaces".into());
        }
        address(&self.issuer, "smart_trust.issuer", false)?;
        address(&self.jwks_uri, "smart_trust.jwks_uri", true)?;
        address(
            &self.authorization_endpoint,
            "smart_trust.authorization_endpoint",
            false,
        )?;
        address(&self.token_endpoint, "smart_trust.token_endpoint", false)?;
        if let Some(endpoint) = &self.revocation_endpoint {
            address(endpoint, "smart_trust.revocation_endpoint", false)?;
        }
        if let Some(audience) = &self.audience {
            address(audience, "smart_trust.audience", false)?;
        }
        for (what, items) in [
            ("scopes_supported", &self.scopes_supported),
            ("capabilities", &self.capabilities),
        ] {
            if items
                .iter()
                .any(|item| item.is_empty() || item.contains(char::is_whitespace))
            {
                return Err(format!(
                    "smart_trust.{what} holds an empty value or one with a space"
                ));
            }
        }
        Ok(())
    }

    /// `/.well-known/smart-configuration` for this authorization server.
    pub(crate) fn configuration(&self) -> Value {
        let mut document = json!({
            "issuer": self.issuer,
            "jwks_uri": self.jwks_uri,
            "authorization_endpoint": self.authorization_endpoint,
            "token_endpoint": self.token_endpoint,
            "grant_types_supported": ["authorization_code"],
            "response_types_supported": ["code"],
            "code_challenge_methods_supported": ["S256"],
            "scopes_supported": self.scopes_supported,
            "capabilities": self.capabilities,
        });
        if let Some(endpoint) = &self.revocation_endpoint {
            document["revocation_endpoint"] = json!(endpoint);
        }
        document
    }

    /// The CapabilityStatement's `rest.security` for this authorization server.
    pub(crate) fn security_extension(&self) -> Value {
        let mut uris = vec![
            json!({"url": "authorize", "valueUri": self.authorization_endpoint}),
            json!({"url": "token", "valueUri": self.token_endpoint}),
        ];
        if let Some(endpoint) = &self.revocation_endpoint {
            uris.push(json!({"url": "revoke", "valueUri": endpoint}));
        }
        json!({
            "cors": true,
            "service": [{"coding": [{
                "system": "http://terminology.hl7.org/CodeSystem/restful-security-service",
                "code": "SMART-on-FHIR"
            }]}],
            "extension": [{
                "url": "http://fhir-registry.smarthealthit.org/StructureDefinition/oauth-uris",
                "extension": uris
            }]
        })
    }
}

/// An `http` or `https` address. A key set is fetched over `https` only, or over `http` from this
/// machine.
fn address(url: &str, what: &str, fetched: bool) -> Result<(), String> {
    let parsed = parse_http_uri(url).ok_or_else(|| format!("{what} {url} is not a URL"))?;
    if fetched && parsed.scheme != "https" && !is_loopback_host(&parsed.host) {
        return Err(format!(
            "{what} {url} must be https (http only on localhost)"
        ));
    }
    Ok(())
}

/// Where a server reads the trusted authorization server now. A process that serves many tenants
/// changes it for one while it is served.
#[derive(Clone, Default)]
pub(crate) struct TrustCell(Arc<RwLock<Option<Arc<TrustedIssuer>>>>);

impl TrustCell {
    pub(crate) fn new(settings: Option<SmartTrust>) -> Self {
        let cell = Self::default();
        cell.set(settings);
        cell
    }

    pub(crate) fn get(&self) -> Option<Arc<TrustedIssuer>> {
        self.0.read().expect("trust").clone()
    }

    /// Replaces the settings. Unchanged settings keep their key set and verified tokens.
    pub(crate) fn set(&self, settings: Option<SmartTrust>) {
        let mut current = self.0.write().expect("trust");
        if current.as_ref().map(|issuer| &issuer.settings) == settings.as_ref() {
            return;
        }
        *current = settings.map(|settings| Arc::new(TrustedIssuer::new(settings)));
    }
}

/// A trusted authorization server, its key set, and the tokens it issued that were verified.
pub(crate) struct TrustedIssuer {
    pub(crate) settings: SmartTrust,
    keys: RwLock<KeySet>,
    /// Held while the key set is fetched, so only one request fetches it at a time.
    fetching: Mutex<()>,
    /// By the SHA-256 of the token: what it was verified as, and for which audience.
    verified: Mutex<HashMap<[u8; 32], (Token, String)>>,
}

#[derive(Default)]
struct KeySet {
    keys: Arc<Vec<PreparedKey>>,
    fetched: Option<Instant>,
    /// When a fetch last failed, so the next waits [`REFETCH_MIN`].
    failed: Option<Instant>,
}

/// A key of the set, with the decoding key built once when the set is fetched.
struct PreparedKey {
    jwk: Jwk,
    key: DecodingKey,
}

impl TrustedIssuer {
    fn new(settings: SmartTrust) -> Self {
        Self {
            settings,
            keys: RwLock::default(),
            fetching: Mutex::default(),
            verified: Mutex::default(),
        }
    }

    /// The audience tokens must carry: the setting, or else `public_url`.
    pub(crate) fn audience(&self, public_url: Option<&str>) -> Option<String> {
        self.settings
            .audience
            .as_deref()
            .or(public_url)
            .map(|audience| audience.trim_end_matches('/').to_string())
    }

    /// Whether [`TrustedIssuer::verify`] answers `token` from memory.
    pub(crate) fn is_cached(&self, token: &str, audience: Option<&str>) -> bool {
        self.cached(token, audience).is_some()
    }

    fn cached(&self, token: &str, audience: Option<&str>) -> Option<Token> {
        let audience = audience?;
        let verified = self.verified.lock().expect("verified");
        let (record, for_audience) = verified.get(&digest(token))?;
        (for_audience == audience && record.exp > super::now()).then(|| record.clone())
    }

    /// The token, verified, as the server's own tokens are kept. May fetch the key set, which
    /// blocks.
    pub(crate) fn verify(&self, token: &str, audience: Option<&str>) -> Result<Token, String> {
        let audience = audience.ok_or("the server has no audience for trusted tokens")?;
        if let Some(record) = self.cached(token, Some(audience)) {
            return Ok(record);
        }
        let record = self.check(token, audience)?;
        let mut verified = self.verified.lock().expect("verified");
        if verified.len() >= VERIFIED_MAX {
            let now = super::now();
            verified.retain(|_, (record, _)| record.exp > now);
            if verified.len() >= VERIFIED_MAX {
                verified.clear();
            }
        }
        verified.insert(digest(token), (record.clone(), audience.to_string()));
        Ok(record)
    }

    fn check(&self, token: &str, audience: &str) -> Result<Token, String> {
        let header = jsonwebtoken::decode_header(token).map_err(|_| "not a signed JWT")?;
        // Only these are accepted: never `none` or a shared secret (HS*), which anyone who holds
        // the published key could use to sign.
        if !matches!(
            header.alg,
            Algorithm::RS256 | Algorithm::ES256 | Algorithm::EdDSA
        ) {
            return Err(format!("{:?} is not an accepted algorithm", header.alg));
        }
        let keys = self.keys_for(header.kid.as_deref())?;
        if !keys.iter().any(|prepared| {
            (header.kid.is_none() || prepared.jwk.common.key_id == header.kid)
                && fits(&prepared.jwk, header.alg)
        }) {
            return Err("no key of the trusted issuer matches the token".into());
        }
        let mut validation = Validation::new(header.alg);
        validation.algorithms = vec![header.alg];
        validation.leeway = LEEWAY;
        validation.validate_nbf = true;
        // A claim the checks rely on is required, so one of the wrong type is refused rather than
        // passed over as absent.
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        validation.set_issuer(&[&self.settings.issuer]);
        validation.set_audience(&[audience.to_string(), format!("{audience}/")]);
        let mut claims = None;
        for prepared in keys.iter().filter(|prepared| {
            (header.kid.is_none() || prepared.jwk.common.key_id == header.kid)
                && fits(&prepared.jwk, header.alg)
        }) {
            if let Ok(data) = jsonwebtoken::decode::<Value>(token, &prepared.key, &validation) {
                claims = Some(data.claims);
                break;
            }
        }
        let claims = claims.ok_or("the token's signature or claims do not check out")?;
        token_of(&claims)
    }

    /// The key set, fetched again when it is stale or does not know `kid`: at most once in
    /// [`REFETCH_MIN`], and not again for [`REFETCH_MIN`] after a fetch fails. The fetch runs with
    /// no lock on the set, so requests the set can answer do not wait for it.
    fn keys_for(&self, kid: Option<&str>) -> Result<Arc<Vec<PreparedKey>>, String> {
        let wanted = |set: &KeySet| {
            let stale = set.fetched.is_none_or(|at| at.elapsed() >= JWKS_TTL);
            let unknown = kid.is_some_and(|kid| {
                !set.keys
                    .iter()
                    .any(|prepared| prepared.jwk.common.key_id.as_deref() == Some(kid))
            });
            let may_refetch = set.fetched.is_none_or(|at| at.elapsed() >= REFETCH_MIN)
                && set.failed.is_none_or(|at| at.elapsed() >= REFETCH_MIN);
            (stale || unknown) && may_refetch
        };
        {
            let set = self.keys.read().expect("keys");
            if !wanted(&set) {
                return Self::answer(&set);
            }
        }
        let _fetching = self.fetching.lock().expect("fetching");
        // Another request may have fetched it while this one waited.
        if !wanted(&self.keys.read().expect("keys")) {
            return Self::answer(&self.keys.read().expect("keys"));
        }
        let fetched = fetch_jwks(&self.settings.jwks_uri);
        let mut set = self.keys.write().expect("keys");
        match fetched {
            Ok(keys) => {
                set.keys = Arc::new(
                    keys.into_iter()
                        .filter_map(|jwk| {
                            let key = DecodingKey::from_jwk(&jwk).ok()?;
                            Some(PreparedKey { jwk, key })
                        })
                        .collect(),
                );
                set.fetched = Some(Instant::now());
                set.failed = None;
            }
            Err(err) => {
                set.failed = Some(Instant::now());
                // A key set that cannot be fetched now leaves the one fetched before.
                if set.fetched.is_some() {
                    tracing::warn!("cannot fetch {}: {err}", self.settings.jwks_uri);
                } else {
                    return Err(format!("the trusted issuer's keys: {err}"));
                }
            }
        }
        Self::answer(&set)
    }

    fn answer(set: &KeySet) -> Result<Arc<Vec<PreparedKey>>, String> {
        if set.fetched.is_none() {
            return Err("the trusted issuer's keys could not be fetched; try again later".into());
        }
        Ok(set.keys.clone())
    }
}

/// Whether `key` is a signing key of the kind `alg` needs.
fn fits(key: &Jwk, alg: Algorithm) -> bool {
    if matches!(key.common.public_key_use, Some(ref usage) if *usage != PublicKeyUse::Signature) {
        return false;
    }
    let named = match alg {
        Algorithm::RS256 => KeyAlgorithm::RS256,
        Algorithm::ES256 => KeyAlgorithm::ES256,
        Algorithm::EdDSA => KeyAlgorithm::EdDSA,
        _ => return false,
    };
    if matches!(key.common.key_algorithm, Some(given) if given != named) {
        return false;
    }
    match (&key.algorithm, alg) {
        (AlgorithmParameters::RSA(_), Algorithm::RS256) => true,
        (AlgorithmParameters::EllipticCurve(params), Algorithm::ES256) => {
            params.curve == EllipticCurve::P256
        }
        (AlgorithmParameters::OctetKeyPair(params), Algorithm::EdDSA) => {
            params.curve == EllipticCurve::Ed25519
        }
        _ => false,
    }
}

/// The public keys at `uri`. A key the server cannot read, or a secret key, is left out.
fn fetch_jwks(uri: &str) -> Result<Vec<Jwk>, String> {
    use std::io::Read;
    let response = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(FETCH_TIMEOUT)
        .build()
        .get(uri)
        .set("accept", "application/json")
        .call()
        .map_err(|err| err.to_string())?;
    let mut body = Vec::new();
    response
        .into_reader()
        .take(JWKS_MAX_BYTES + 1)
        .read_to_end(&mut body)
        .map_err(|err| err.to_string())?;
    if body.len() as u64 > JWKS_MAX_BYTES {
        return Err("the key set is larger than 1 MiB".into());
    }
    let set: Value = serde_json::from_slice(&body).map_err(|_| "the key set is not JSON")?;
    let keys = set
        .get("keys")
        .and_then(Value::as_array)
        .ok_or("the key set has no `keys`")?;
    Ok(keys
        .iter()
        .filter_map(|key| serde_json::from_value::<Jwk>(key.clone()).ok())
        .filter(|key| !matches!(key.algorithm, AlgorithmParameters::OctetKey(_)))
        .collect())
}

/// A verified token's claims as one of the server's own tokens. Each claim must be of its type.
fn token_of(claims: &Value) -> Result<Token, String> {
    let text = |name: &str| -> Result<Option<String>, String> {
        match claims.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(value)) if !value.is_empty() => Ok(Some(value.clone())),
            Some(_) => Err(format!("the token's `{name}` is not a string")),
        }
    };
    let whole = |name: &str| -> Result<Option<u64>, String> {
        match claims.get(name) {
            None => Ok(None),
            Some(value) => value
                .as_u64()
                .map(Some)
                .ok_or_else(|| format!("the token's `{name}` is not a whole number")),
        }
    };
    let exp = whole("exp")?.ok_or("the token has no `exp`")?;
    whole("nbf")?;
    whole("iat")?;
    match claims.get("aud") {
        Some(Value::String(_)) => {}
        Some(Value::Array(items)) if !items.is_empty() && items.iter().all(Value::is_string) => {}
        _ => return Err("the token's `aud` is not a string or a list of strings".into()),
    }
    let iss = text("iss")?.ok_or("the token has no `iss`")?;
    let sub = text("sub")?.ok_or("the token has no `sub`")?;
    let client_id = text("client_id")?.ok_or("the token has no `client_id`")?;
    let scope = text("scope")?.ok_or("the token has no `scope`")?;
    let patient = text("patient")?;
    let encounter = text("encounter")?;
    let fhir_user = text("fhirUser")?;
    let scopes: Vec<String> = scope.split_whitespace().map(str::to_string).collect();
    // A token from another server is a user's or a patient's: what a backend service may do is
    // for the server's own clients to be given.
    if scopes.iter().any(|scope| scope.starts_with("system/")) {
        return Err("a trusted token cannot carry system/ scopes".into());
    }
    if patient.is_none() && scopes.iter().any(|scope| scope.starts_with("patient/")) {
        return Err("a patient/ scope needs a `patient` claim".into());
    }
    Ok(Token {
        scopes,
        patient: patient.as_deref().map(normalize_patient_id),
        encounter,
        fhir_user,
        client_id,
        exp,
        sub: Some(sub),
        iss: Some(iss),
        need_patient_banner: None,
        smart_style_url: None,
    })
}

/// Whether `token` is shaped as a JWS: three base64url parts.
pub(crate) fn looks_like_jwt(token: &str) -> bool {
    let mut parts = token.split('.');
    let (Some(header), Some(payload), Some(signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let base64url = |part: &str| {
        part.len() % 4 != 1
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    };
    !header.is_empty()
        && !payload.is_empty()
        && base64url(header)
        && base64url(payload)
        && base64url(signature)
}

fn digest(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> SmartTrust {
        SmartTrust {
            issuer: "https://auth.example.com/api/auth".into(),
            jwks_uri: "https://auth.example.com/api/auth/jwks".into(),
            audience: None,
            authorization_endpoint: "https://auth.example.com/api/auth/oauth2/authorize".into(),
            token_endpoint: "https://auth.example.com/api/auth/oauth2/token".into(),
            revocation_endpoint: None,
            scopes_supported: vec!["openid".into(), "patient/*.rs".into()],
            capabilities: vec!["launch-standalone".into()],
        }
    }

    #[test]
    fn settings_are_checked() {
        assert!(settings().validate().is_ok());
        let local = SmartTrust {
            jwks_uri: "http://127.0.0.1:9000/jwks".into(),
            ..settings()
        };
        assert!(local.validate().is_ok());
        let plain = SmartTrust {
            jwks_uri: "http://auth.example.com/jwks".into(),
            ..settings()
        };
        assert!(plain.validate().unwrap_err().contains("https"));
        let blank = SmartTrust {
            issuer: " ".into(),
            ..settings()
        };
        assert!(blank.validate().is_err());
        let spaced = SmartTrust {
            capabilities: vec!["launch standalone".into()],
            ..settings()
        };
        assert!(spaced.validate().is_err());
    }

    #[test]
    fn claims_must_be_of_their_type() {
        let good = json!({
            "iss": "i", "aud": "a", "sub": "u", "client_id": "c", "exp": 10,
            "scope": "openid patient/*.rs", "patient": "123"
        });
        let token = token_of(&good).unwrap();
        assert_eq!(token.patient.as_deref(), Some("123"));
        assert_eq!(token.client_id, "c");
        for (name, value) in [
            ("aud", json!(5)),
            ("aud", json!([5])),
            ("aud", json!([])),
            ("exp", json!("10")),
            ("nbf", json!("1")),
            ("sub", json!(1)),
            ("client_id", json!(null)),
            ("scope", json!(["patient/*.rs"])),
            ("patient", json!(123)),
        ] {
            let mut claims = good.clone();
            claims[name] = value;
            assert!(token_of(&claims).is_err(), "{name}: {claims}");
        }
        let mut system = good.clone();
        system["scope"] = json!("system/*.rs");
        assert!(token_of(&system).err().unwrap().contains("system/"));
        let mut no_patient = good.clone();
        no_patient.as_object_mut().unwrap().remove("patient");
        assert!(token_of(&no_patient).err().unwrap().contains("patient"));
        no_patient["scope"] = json!("user/*.rs");
        assert!(token_of(&no_patient).is_ok());
    }

    #[test]
    fn only_three_part_tokens_look_like_jwts() {
        assert!(looks_like_jwt("eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ4In0.c2ln"));
        assert!(looks_like_jwt("eyJhbGciOiJub25lIn0.eyJzdWIiOiJ4In0."));
        assert!(!looks_like_jwt("tok-0123456789"));
        assert!(!looks_like_jwt("a.b"));
        assert!(!looks_like_jwt(".eyJzdWIiOiJ4In0.c2ln"));
    }

    #[test]
    fn a_key_set_that_cannot_be_fetched_is_not_fetched_again_at_once() {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let asked = Arc::new(AtomicUsize::new(0));
        let counted = asked.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                counted.fetch_add(1, Ordering::SeqCst);
                let mut request = [0u8; 1024];
                let _ = stream.read(&mut request);
                let _ = stream.write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                );
            }
        });
        let issuer = TrustedIssuer::new(SmartTrust {
            jwks_uri: format!("http://127.0.0.1:{port}/jwks"),
            ..settings()
        });
        assert!(issuer.keys_for(Some("k1")).is_err());
        for _ in 0..5 {
            assert!(issuer.keys_for(Some("k1")).is_err());
        }
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }
}
