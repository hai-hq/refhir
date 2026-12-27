//! What a gateway in front of the server says a caller may do (`X-Refhir-Access`).
//!
//! A gateway that knows its own callers can run the server without SMART, and then has no token to
//! give it. To hold a caller to less than everything it would have to read each request, and each
//! `/sync` message, exactly as the server does. It says what the caller may do instead, as SMART
//! scopes, and the server holds the request, or the connection for as long as it is open, to that
//! with the checks a token's scopes go through.
//!
//! The header only ever takes away: from everything where SMART is off, and from what the token
//! allows where it is on.

use axum::http::HeaderMap;
use refhir_fhir::ResourceScope;

/// Request header: the scopes the caller is held to, separated by spaces.
pub const ACCESS_HEADER: &str = "x-refhir-access";

/// The scopes a request is held to, or `None` when it does not carry the header. One that carries
/// it in a form that is not understood is refused, and never served as if it were not there.
pub(super) fn limits(headers: &HeaderMap) -> Result<Option<Vec<String>>, String> {
    let mut values = headers.get_all(ACCESS_HEADER).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    // A client's own header beside the gateway's: which of the two holds is not for us to guess.
    if values.next().is_some() {
        return Err("X-Refhir-Access is sent once, with every scope in it".into());
    }
    let value = value
        .to_str()
        .map_err(|_| "X-Refhir-Access must be ASCII".to_string())?;
    let scopes = value
        .split_ascii_whitespace()
        .map(|scope| {
            if is_limit(scope) {
                Ok(scope.to_string())
            } else {
                Err(format!(
                    "X-Refhir-Access does not take {scope:?}: it is a list of scopes such as \
                     system/*.rs or user/Patient.rs, separated by spaces"
                ))
            }
        })
        .collect::<Result<Vec<_>, _>>()?;
    if scopes.is_empty() {
        return Err("X-Refhir-Access names no scope".into());
    }
    Ok(Some(scopes))
}

/// Whether a scope is one the header takes: `system/` or `user/`, a type or `*`, and a permission
/// written out. A `patient/` scope needs a patient, which the header does not name, and a scope
/// with a query would limit a search and not a write.
fn is_limit(scope: &str) -> bool {
    scope.contains('.')
        && ResourceScope::parse(scope).is_some_and(|scope| {
            scope.context != "patient"
                && scope.query.is_none()
                && !scope.letters.is_empty()
                && (scope.resource_type == "*"
                    || (!scope.resource_type.is_empty()
                        && scope
                            .resource_type
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric())))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(values: &[&str]) -> Result<Option<Vec<String>>, String> {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(ACCESS_HEADER, value.parse().unwrap());
        }
        limits(&headers)
    }

    #[test]
    fn a_header_that_is_not_a_list_of_scopes_is_refused() {
        assert_eq!(read(&[]), Ok(None));
        assert_eq!(
            read(&["system/*.rs  user/Patient.write"]),
            Ok(Some(vec![
                "system/*.rs".into(),
                "user/Patient.write".into()
            ]))
        );
        for refused in [
            &[""][..],
            &["read"],
            &["*"],
            &["system/*"],
            &["system/Patient."],
            &["system/Patient.sr"],
            &["system/Patient.rsx"],
            &["system/.rs"],
            &["system/Patient/x.rs"],
            &["System/*.rs"],
            &["patient/*.rs"],
            &["deidentified"],
            &["system/*.rs?_id=p1"],
            // One good scope does not carry a bad one in with it.
            &["system/*.rs read"],
            // As a proxy may join two headers, and as they arrive when it does not.
            &["system/*.rs, system/*.cruds"],
            &["system/*.rs", "system/*.cruds"],
            &["system/*.rs", "system/*.rs"],
        ] {
            assert!(read(refused).is_err(), "{refused:?}");
        }
    }
}
