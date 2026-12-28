//! What a client is told when storage fails.

use axum::body::to_bytes;
use axum::http::StatusCode;
use refhir_database::CommitError;
use refhir_fhir::{FhirError, RunError};

use crate::http::{error_response, outcome_value, STORAGE_FAILED};

const DETAIL: &str = "db error: ERROR: duplicate key value violates unique constraint \
                      \"documents_pkey\" DETAIL: Key (ts, table_id, id)=(42, 7, \\x01) exists";

async fn body_of(response: axum::response::Response) -> String {
    String::from_utf8(
        to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}

#[tokio::test]
async fn a_storage_failure_tells_the_client_nothing_of_the_database() {
    for err in [
        RunError::Fhir(FhirError::Storage(DETAIL.into())),
        RunError::Commit(CommitError::Persist(DETAIL.into())),
    ] {
        let value = outcome_value(&err).to_string();
        assert!(!value.contains("documents_pkey"), "{value}");
        let response = error_response(err);
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = body_of(response).await;
        assert!(!body.contains("documents_pkey"), "{body}");
        assert!(!body.contains("table_id"), "{body}");
        assert!(body.contains("exception"), "{body}");
    }
    let body = body_of(error_response(RunError::Fhir(FhirError::Storage(
        DETAIL.into(),
    ))))
    .await;
    assert!(body.contains(STORAGE_FAILED), "{body}");
}

#[tokio::test]
async fn a_busy_database_is_a_503_the_client_may_retry() {
    let err = RunError::Fhir(FhirError::from(
        refhir_persistence::PersistError::Unavailable(
            "no database connection was free within 30000 ms".into(),
        ),
    ));
    let response = error_response(err);
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(response.headers().contains_key("retry-after"));
}
