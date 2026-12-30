//! A Bundle sent to `POST /` is let in by what its entries ask for, and nothing in it goes further
//! than the same requests sent one at a time.

use std::sync::Arc;

use axum::http::StatusCode;
use refhir_persistence::{AuditFilter, AuditRow, GovernanceStore, MemoryGovernanceStore};
use serde_json::{json, Value};

use crate::auth::{SmartStore, ACCESS_HEADER};
use crate::governance::{Governance, GovernanceConfig};
use crate::tests::{memory, patient, send_text};
use crate::{ServerConfig, SharedGovernanceStore};

/// A server with SMART on that holds the Patients `p1` and `p2` and an Observation of each.
pub(crate) struct Rig {
    app: axum::Router,
    governance: Arc<Governance>,
    rows: Arc<MemoryGovernanceStore>,
}

/// Each token is named for what it may do.
pub(crate) fn rig() -> Rig {
    let (db, catalog, store) = memory();
    {
        let loaded = catalog.read().unwrap();
        for (id, subject) in [("o1", "p1"), ("o2", "p2")] {
            for resource in [patient(subject), observation(id, subject)] {
                refhir_fhir::import_resource(&db, &loaded, &resource).unwrap();
            }
        }
    }
    let smart = SmartStore::with_defaults();
    for (token, scopes, patient) in [
        ("all", &["system/*.cruds"][..], None),
        ("reader", &["system/*.rs"], None),
        ("patients", &["system/Patient.cruds"], None),
        ("creator", &["system/*.c"], None),
        ("hidden", &["system/*.rs", "deidentified"], None),
        // May create only what a search finds, which no write is checked against.
        (
            "part",
            &["system/*.rs", "system/Patient.c?active=true"],
            None,
        ),
        ("p1-reader", &["patient/*.read"], Some("p1")),
        ("p1-writer", &["patient/Observation.cruds"], Some("p1")),
    ] {
        smart.install_token(token, scopes, patient);
    }
    let rows = Arc::new(MemoryGovernanceStore::default());
    let mut observing = GovernanceConfig::observing();
    observing.flush_interval = std::time::Duration::from_secs(3_600);
    let (app, governance) = crate::app_parts(
        db,
        catalog,
        store,
        ServerConfig {
            auth: true,
            smart_demo_login: true,
            smart: Some(Arc::new(smart)),
            governance: observing,
            governance_store: Some(SharedGovernanceStore::new(rows.clone())),
            ..Default::default()
        },
    );
    Rig {
        app,
        governance,
        rows,
    }
}

pub(crate) fn observation(id: &str, subject: &str) -> Value {
    json!({"resourceType": "Observation", "id": id, "status": "final",
           "code": {"text": "pulse"}, "subject": {"reference": format!("Patient/{subject}")}})
}

fn entry(method: &str, url: &str) -> Value {
    json!({"request": {"method": method, "url": url}})
}

fn with(method: &str, url: &str, resource: Value) -> Value {
    json!({"request": {"method": method, "url": url}, "resource": resource})
}

fn bundle(kind: &str, entries: &[Value]) -> Value {
    json!({"resourceType": "Bundle", "type": kind, "entry": entries})
}

const KINDS: [&str; 2] = ["batch", "transaction"];

impl Rig {
    pub(crate) async fn call(
        &self,
        method: &str,
        uri: &str,
        body: &str,
        token: &str,
        access: Option<&str>,
    ) -> (StatusCode, Value) {
        let bearer = format!("Bearer {token}");
        let mut headers = vec![
            ("authorization", bearer.as_str()),
            ("content-type", "application/fhir+json"),
        ];
        headers.extend(access.map(|access| (ACCESS_HEADER, access)));
        let (status, body) = send_text(&self.app, method, uri, body, &headers).await;
        (status, serde_json::from_str(&body).unwrap_or(Value::Null))
    }

    async fn post(&self, token: &str, bundle: &Value) -> (StatusCode, Value) {
        self.call("POST", "/", &bundle.to_string(), token, None)
            .await
    }

    /// Every version the server holds, whoever wrote it.
    pub(crate) async fn versions(&self) -> Value {
        let (status, history) = self.call("GET", "/_history", "", "all", None).await;
        assert_eq!(status, StatusCode::OK, "{history}");
        history["entry"].clone()
    }

    #[track_caller]
    fn assert_refused(answer: &(StatusCode, Value), what: &str) {
        assert_eq!(answer.0, StatusCode::FORBIDDEN, "{what}: {}", answer.1);
        assert_eq!(answer.1["issue"][0]["code"], "forbidden", "{what}");
    }

    pub(crate) async fn audit(&self) -> Vec<AuditRow> {
        self.governance.flush().await;
        self.rows
            .audit_query(&AuditFilter {
                limit: 1_000,
                ..Default::default()
            })
            .unwrap()
    }
}

/// The status of each entry of an answer.
fn statuses(body: &Value) -> Vec<&str> {
    body["entry"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| &entry["response"]["status"].as_str().unwrap()[..3])
        .collect()
}

#[tokio::test]
async fn a_bundle_of_reads_needs_only_the_scope_to_read() {
    let rig = rig();
    let reads = [
        entry("GET", "Patient/p1"),
        entry("GET", "Observation?_id=o2"),
    ];
    // Held to reads by its token, or by the gateway in front of it.
    for (token, access) in [("reader", None), ("all", Some("system/*.rs"))] {
        for kind in KINDS {
            let sent = bundle(kind, &reads).to_string();
            let (status, body) = rig.call("POST", "/", &sent, token, access).await;
            assert_eq!(status, StatusCode::OK, "{token} {kind}: {body}");
            assert_eq!(statuses(&body), ["200", "200"], "{token} {kind}: {body}");
            assert_eq!(body["entry"][0]["resource"]["id"], "p1", "{body}");
            let found = &body["entry"][1]["resource"]["entry"];
            assert_eq!(found[0]["resource"]["id"], "o2", "{body}");
        }
    }
    // The view a token is held to holds for each entry, and a transaction has no such view.
    let (status, body) = rig.post("hidden", &bundle("batch", &reads)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(statuses(&body), ["200", "200"], "{body}");
    assert!(body["entry"][0]["resource"]["name"].is_null(), "{body}");
    let whole = rig.post("hidden", &bundle("transaction", &reads)).await;
    Rig::assert_refused(&whole, "a de-identified transaction");
}

#[tokio::test]
async fn a_bundle_that_writes_is_refused_whole_where_the_scopes_only_read() {
    let rig = rig();
    let before = rig.versions().await;
    let read = entry("GET", "Patient/p1");
    let active = json!([{"op": "replace", "path": "/active", "value": false}]);
    let mut once = with("POST", "Patient", patient("n"));
    once["request"]["ifNoneExist"] = json!("family=Nobody");
    let writes = [
        with("POST", "Patient", patient("n")),
        once,
        with("PUT", "Patient/p1", patient("p1")),
        with("PUT", "Patient?family=Nobody", patient("n")),
        with("PATCH", "Patient/p1", active),
        entry("DELETE", "Patient/p1"),
        entry("DELETE", "Patient?family=Ann"),
        // An operation that reads, named where it is only the value of a search.
        entry("DELETE", "Patient?family=/$expand"),
        // Writes that are not spelled as one.
        with("post", "Patient", patient("n")),
        json!({"resource": patient("n")}),
    ];
    for (token, access) in [("reader", None), ("all", Some("system/*.rs"))] {
        for kind in KINDS {
            for write in &writes {
                let sent = bundle(kind, &[read.clone(), write.clone(), read.clone()]);
                let answer = rig
                    .call("POST", "/", &sent.to_string(), token, access)
                    .await;
                Rig::assert_refused(&answer, &format!("{token} {kind} {write}"));
            }
        }
        // What has no entries to be judged by is not let in.
        let mut hidden = bundle("batch", &[writes[0].clone()]);
        hidden["resource"] = bundle("batch", std::slice::from_ref(&read));
        for sent in [
            patient("n"),
            bundle("batch", &[]),
            bundle("transaction", &[]),
            json!({"resourceType": "Bundle", "type": "batch", "entry": read}),
            bundle("collection", std::slice::from_ref(&read)),
            json!({"resourceType": "Bundle", "entry": [read]}),
            json!({"resourceType": "Parameters", "type": "batch", "entry": [read]}),
            // Entries where the server does not look for them do not stand for those it runs.
            hidden,
        ] {
            let answer = rig
                .call("POST", "/", &sent.to_string(), token, access)
                .await;
            Rig::assert_refused(&answer, &format!("{token} {sent}"));
        }
    }
    assert_eq!(rig.versions().await, before, "a refused write was stored");
}

#[tokio::test]
async fn a_token_for_one_type_sends_entries_of_that_type_and_no_other() {
    let rig = rig();
    for kind in KINDS {
        let entries = [
            with("POST", "Patient", patient("n")),
            with("PUT", "Patient/p1", patient("p1")),
            entry("GET", "Patient/p2"),
        ];
        let (status, body) = rig.post("patients", &bundle(kind, &entries)).await;
        assert_eq!(status, StatusCode::OK, "{kind}: {body}");
        assert_eq!(statuses(&body), ["201", "200", "200"], "{kind}: {body}");
    }
    // What a patch sends is the patch, and not a resource of the type it changes.
    let patch = json!({"resourceType": "Parameters", "parameter": [{"name": "operation", "part": [
        {"name": "type", "valueCode": "replace"},
        {"name": "path", "valueString": "Patient.active"},
        {"name": "value", "valueBoolean": false}]}]});
    let sent = bundle("batch", &[with("PATCH", "Patient/p2", patch)]);
    let (status, body) = rig.post("patients", &sent).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["entry"][0]["resource"]["active"], false, "{body}");

    let before = rig.versions().await;
    for kind in KINDS {
        for other in [
            entry("GET", "Observation/o1"),
            entry("GET", "Observation"),
            with("POST", "Observation", observation("n", "p1")),
            entry("DELETE", "Observation/o1"),
            // One type in the URL and another in the resource.
            with("POST", "Patient", observation("n", "p1")),
        ] {
            let sent = bundle(
                kind,
                &[with("POST", "Patient", patient("n")), other.clone()],
            );
            let answer = rig.post("patients", &sent).await;
            Rig::assert_refused(&answer, &format!("{kind} {other}"));
        }
    }
    assert_eq!(rig.versions().await, before, "a refused write was stored");

    // A search of the type that reaches another is held to it by the engine.
    let reaching = [
        entry("GET", "Patient?_has:Observation:subject:code=pulse"),
        entry("GET", "Patient?_id=p1&_revinclude=Observation:subject"),
    ];
    let (status, body) = rig.post("patients", &bundle("batch", &reaching)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(statuses(&body), ["403", "200"], "{body}");
    assert!(!body.to_string().contains("pulse"), "{body}");
}

#[tokio::test]
async fn a_patient_token_stays_within_its_patient_in_a_bundle() {
    let rig = rig();
    for kind in KINDS {
        let own = [
            entry("GET", "Patient/p1"),
            entry("GET", "Observation/o1"),
            entry("GET", "Observation?_count=100"),
        ];
        let (status, body) = rig.post("p1-reader", &bundle(kind, &own)).await;
        assert_eq!(status, StatusCode::OK, "{kind}: {body}");
        assert_eq!(statuses(&body), ["200"; 3], "{kind}: {body}");
        let found = &body["entry"][2]["resource"];
        assert_eq!(found["total"], 1, "{kind}: {body}");
        assert!(!body.to_string().contains("Patient/p2"), "{kind}: {body}");
    }
    for kind in KINDS {
        let mine = with("POST", "Observation", observation("n", "p1"));
        let (status, body) = rig.post("p1-writer", &bundle(kind, &[mine])).await;
        assert_eq!(status, StatusCode::OK, "{kind}: {body}");
        assert_eq!(statuses(&body), ["201"], "{kind}: {body}");
    }
    let before = rig.versions().await;
    for kind in KINDS {
        for (token, other) in [
            ("p1-reader", entry("GET", "Observation/o2")),
            ("p1-reader", entry("GET", "Patient/p2")),
            // The answer does not say which Patients there are.
            ("p1-reader", entry("GET", "Patient/nobody")),
            (
                "p1-reader",
                with("POST", "Observation", observation("n", "p1")),
            ),
            (
                "p1-writer",
                with("POST", "Observation", observation("n", "p2")),
            ),
            (
                "p1-writer",
                with("PUT", "Observation/o2", observation("o2", "p1")),
            ),
            ("p1-writer", entry("DELETE", "Observation/o2")),
            ("p1-writer", entry("GET", "Patient/p1")),
        ] {
            let answer = rig
                .post(token, &bundle(kind, std::slice::from_ref(&other)))
                .await;
            Rig::assert_refused(&answer, &format!("{token} {kind} {other}"));
        }
    }
    assert_eq!(rig.versions().await, before, "a refused write was stored");
}

#[tokio::test]
async fn a_refused_entry_is_in_the_audit_trail() {
    let rig = rig();
    let read = entry("GET", "Patient/p1");
    let write = with("POST", "Patient", patient("n"));
    // Refused at the door: one row, which says who asked and what was refused.
    let sent = bundle("batch", &[read.clone(), write.clone()]);
    Rig::assert_refused(&rig.post("reader", &sent).await, "a write among reads");
    let rows = rig.audit().await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!((rows[0].status, rows[0].subtype.as_str()), (403, "batch"));
    assert!(rows[0].client_id.is_some(), "{rows:?}");
    let detail = rows[0].detail.as_deref().unwrap_or_default();
    assert!(detail.contains("POST Patient"), "{rows:?}");

    // Let in, and refused by the engine: the batch is answered, and the write that was not made
    // is recorded beside the read that was.
    let (status, body) = rig.post("part", &sent).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(statuses(&body), ["200", "403"], "{body}");
    let rows = rig.audit().await;
    let of_entry = |number: usize| {
        let detail = format!("bundle entry {number}");
        rows.iter()
            .find(|row| row.detail.as_deref() == Some(&detail))
            .unwrap_or_else(|| panic!("no row for entry {number}: {rows:?}"))
    };
    assert_eq!((of_entry(1).status, &*of_entry(1).subtype), (200, "read"));
    assert_eq!((of_entry(2).status, &*of_entry(2).subtype), (403, "create"));
    assert_eq!(of_entry(2).resource_type.as_deref(), Some("Patient"));
}
