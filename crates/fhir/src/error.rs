use refhir_persistence::PersistError;
use serde_json::Value;

#[derive(Debug)]
pub enum FhirError {
    NotFound(String),
    Gone(String),
    Conflict(String),
    Precondition(String),
    Invalid(String),
    Outcome(Value),
    UnknownResource(String),
    Unsupported(String),
    Storage(String),
    /// A service the server depends on, such as the object store, did not answer (HTTP 503).
    Unavailable(String),
    /// The caller is not allowed to perform the interaction.
    Forbidden(String),
    /// The request is well formed but the server cannot act on it (HTTP 422). The value is the
    /// OperationOutcome that says why, with one issue per cause.
    Unprocessable(Value),
    /// The interaction is not supported for this request (HTTP 405).
    MethodNotAllowed(String),
}

impl std::fmt::Display for FhirError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FhirError::NotFound(message)
            | FhirError::Gone(message)
            | FhirError::Conflict(message)
            | FhirError::Precondition(message)
            | FhirError::Invalid(message)
            | FhirError::UnknownResource(message)
            | FhirError::Unsupported(message)
            | FhirError::Storage(message)
            | FhirError::Unavailable(message)
            | FhirError::Forbidden(message)
            | FhirError::MethodNotAllowed(message) => write!(f, "{message}"),
            FhirError::Outcome(value) | FhirError::Unprocessable(value) => {
                let diagnostics = value
                    .pointer("/issue/0/diagnostics")
                    .and_then(|item| item.as_str())
                    .unwrap_or("validation failed");
                write!(f, "{diagnostics}")
            }
        }
    }
}

impl std::error::Error for FhirError {}

impl From<PersistError> for FhirError {
    fn from(err: PersistError) -> Self {
        let message = err.to_string();
        if matches!(err, PersistError::Unavailable(_))
            || message.starts_with(crate::objects::UNAVAILABLE)
        {
            return FhirError::Unavailable(message);
        }
        FhirError::Storage(message)
    }
}

pub fn outcome_code(err: &FhirError) -> &'static str {
    match err {
        FhirError::NotFound(_) | FhirError::UnknownResource(_) => "not-found",
        FhirError::Gone(_) => "deleted",
        FhirError::Conflict(_) | FhirError::Precondition(_) => "conflict",
        FhirError::Invalid(_) | FhirError::Outcome(_) | FhirError::Unsupported(_) => "invalid",
        FhirError::Storage(_) => "exception",
        FhirError::Unavailable(_) => "transient",
        FhirError::Forbidden(_) => "forbidden",
        FhirError::Unprocessable(_) => "not-supported",
        FhirError::MethodNotAllowed(_) => "not-supported",
    }
}
