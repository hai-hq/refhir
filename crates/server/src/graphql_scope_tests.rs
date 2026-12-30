//! A GraphQL request is let in by what its fields ask for, and nothing in it goes further than the
//! same requests sent one at a time.

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::bundle_scope_tests::{observation, rig, Rig};
use crate::tests::patient;

impl Rig {
    async fn ask(&self, token: &str, query: &str) -> (StatusCode, Value) {
        self.graphql(token, None, json!({"query": query})).await
    }

    async fn graphql(
        &self,
        token: &str,
        access: Option<&str>,
        request: Value,
    ) -> (StatusCode, Value) {
        self.call("POST", "/graphql", &request.to_string(), token, access)
            .await
    }
}

/// `Name(resource: …)`, with the resource as a field takes it.
fn sends(field: &str, id: &str, resource: &Value) -> String {
    format!("{field}(id: \"{id}\", resource: '{resource}') {{ id }}")
}

#[track_caller]
fn assert_answered(answer: &(StatusCode, Value), what: &str) {
    assert_eq!(answer.0, StatusCode::OK, "{what}: {}", answer.1);
    assert!(answer.1.get("errors").is_none(), "{what}: {}", answer.1);
}

/// Refused as a whole: no field has an answer.
#[track_caller]
fn assert_refused(answer: &(StatusCode, Value), what: &str) {
    assert_eq!(answer.0, StatusCode::FORBIDDEN, "{what}: {}", answer.1);
    assert!(answer.1.get("data").is_none(), "{what}: {}", answer.1);
}

#[tokio::test]
async fn a_query_needs_only_the_scope_to_read() {
    let rig = rig();
    let query = "{ Patient(id: \"p1\") { id } found: ObservationList(_id: \"o2\") { id } }";
    // Held to reads by its token, or by the gateway in front of it.
    for (token, access) in [("reader", None), ("all", Some("system/*.rs"))] {
        let answer = rig.graphql(token, access, json!({"query": query})).await;
        assert_answered(&answer, token);
        assert_eq!(answer.1["data"]["Patient"]["id"], "p1", "{}", answer.1);
        assert_eq!(answer.1["data"]["found"][0]["id"], "o2", "{}", answer.1);
    }
    // Only the operation that is asked for runs, so only it is judged.
    let both = "query Look { Patient(id: \"p1\") { id } }
        mutation Remove { PatientDelete(id: \"p1\") { id } }";
    let named = |name: &str| json!({"query": both, "operationName": name});
    let answer = rig.graphql("reader", None, named("Look")).await;
    assert_answered(&answer, "the query of two operations");
    let answer = rig.graphql("reader", None, named("Remove")).await;
    assert_refused(&answer, "the mutation of two operations");
    // The view a token is held to holds for each field, whatever its arguments say.
    let query = "{ Patient(id: \"p1\") { id name { family } }
        PatientList(_deidentify: \"false\") { id name { family } } }";
    let answer = rig.ask("hidden", query).await;
    assert_answered(&answer, "a de-identified query");
    assert_eq!(answer.1["data"]["PatientList"].as_array().unwrap().len(), 2);
    assert!(!answer.1.to_string().contains("Ann"), "{}", answer.1);
}

#[tokio::test]
async fn a_request_with_a_field_the_scopes_do_not_allow_runs_none_of_it() {
    let rig = rig();
    let before = rig.versions().await;
    let sent = patient("p1");
    let writes = [
        format!("PatientCreate(resource: '{sent}') {{ id }}"),
        // In a mutation, a name that says no action creates.
        format!("Patient(resource: '{sent}') {{ id }}"),
        sends("PatientUpdate", "p1", &sent),
        "PatientPatch(id: \"p1\", patch: \"[]\") { id }".into(),
        "PatientDelete(id: \"p1\") { id }".into(),
    ];
    for (token, access) in [("reader", None), ("all", Some("system/*.rs"))] {
        for write in &writes {
            for query in [
                format!("mutation {{ {write} }}"),
                format!("mutation {{ first: PatientDelete(id: \"p2\") {{ id }} {write} }}"),
            ] {
                let answer = rig.graphql(token, access, json!({"query": query})).await;
                assert_refused(&answer, &format!("{token} {query}"));
            }
        }
        // A field that writes does so in a query too, and is not run beside one that reads.
        let mixed = "{ Patient(id: \"p1\") { id } gone: PatientDelete(id: \"p1\") { id } }";
        let answer = rig.graphql(token, access, json!({"query": mixed})).await;
        assert_refused(&answer, &format!("{token} {mixed}"));
        assert_eq!(answer.1["errors"][0]["path"], json!(["gone"]));
        // What asks for nothing has no fields to be judged by.
        for empty in [json!({}), json!({"query": " "})] {
            let answer = rig.graphql(token, access, empty).await;
            assert_refused(&answer, token);
        }
    }
    // The other way about: what may only create is not answered a read, and creates nothing by
    // the request that asks for one.
    let mixed = format!(
        "mutation {{ {} PatientDelete(id: \"p1\") {{ id }} }}",
        writes[0]
    );
    assert_refused(&rig.ask("creator", &mixed).await, "a create and a delete");
    let read = "{ Patient(id: \"p1\") { id } }";
    assert_refused(&rig.ask("creator", read).await, "a read");
    assert_eq!(rig.versions().await, before, "a refused write was stored");
}

#[tokio::test]
async fn a_token_for_one_type_reaches_no_other_through_graphql() {
    let rig = rig();
    let sent = patient("p1");
    let own = format!(
        "mutation {{ PatientCreate(resource: '{sent}') {{ id }} {} }}",
        sends("PatientUpdate", "p1", &sent)
    );
    assert_answered(&rig.ask("patients", &own).await, "a create and an update");
    let answer = rig.ask("patients", "{ PatientList { id } }").await;
    assert_answered(&answer, "a search");

    let before = rig.versions().await;
    let other = observation("n", "p1");
    for query in [
        "{ ObservationList { id } }".to_string(),
        "{ Patient(id: \"p1\") { id } Observation(id: \"o1\") { id } }".into(),
        format!(
            "mutation {{ PatientDelete(id: \"p2\") {{ id }} ObservationCreate(resource: '{other}') {{ id }} }}"
        ),
    ] {
        assert_refused(&rig.ask("patients", &query).await, &query);
    }
    assert_eq!(rig.versions().await, before, "a refused write was stored");
    // A search of the type that brings in another is held to it by the engine.
    let including = "{ PatientList(_revinclude: \"Observation:subject\") { id code { text } } }";
    let answer = rig.ask("patients", including).await;
    assert_answered(&answer, including);
    assert!(!answer.1.to_string().contains("o1"), "{}", answer.1);
}

#[tokio::test]
async fn a_patient_token_stays_within_its_patient_in_graphql() {
    let rig = rig();
    let own = "{ Patient(id: \"p1\") { id } Observation(id: \"o1\") { id }
        ObservationList { id } PatientList { id } }";
    let answer = rig.ask("p1-reader", own).await;
    assert_answered(&answer, "its own records");
    let data = &answer.1["data"];
    assert_eq!(data["ObservationList"], json!([{"id": "o1"}]), "{data}");
    assert_eq!(data["PatientList"], json!([{"id": "p1"}]), "{data}");
    let mine = observation("n", "p1");
    let create = format!("mutation {{ ObservationCreate(resource: '{mine}') {{ id }} }}");
    assert_answered(&rig.ask("p1-writer", &create).await, "its own Observation");

    let before = rig.versions().await;
    let theirs = observation("o2", "p2");
    let taken = observation("o2", "p1");
    for (token, field) in [
        ("p1-reader", "Observation(id: \"o2\") { id }".to_string()),
        ("p1-reader", sends("ObservationCreate", "n", &mine)),
        ("p1-writer", "Patient(id: \"p1\") { id }".into()),
        // A search of its own type by what another type holds.
        (
            "p1-writer",
            "ObservationList(subject.name: \"Ann\") { id }".into(),
        ),
        ("p1-writer", sends("ObservationCreate", "n", &theirs)),
        ("p1-writer", sends("ObservationUpdate", "o2", &taken)),
        ("p1-writer", "ObservationDelete(id: \"o2\") { id }".into()),
        // Over REST and `/sync` it may patch nothing, its own records included.
        (
            "p1-writer",
            "ObservationPatch(id: \"o1\", patch: \"[]\") { id }".into(),
        ),
    ] {
        let kind = if field.contains("resource") {
            "mutation"
        } else {
            "query"
        };
        let query = format!("{kind} {{ {field} }}");
        assert_refused(&rig.ask(token, &query).await, &format!("{token} {query}"));
    }
    // The answer does not say which Patients there are.
    let other = |id: &str| format!("{{ Patient(id: \"{id}\") {{ id }} }}");
    let there = rig.ask("p1-reader", &other("p2")).await;
    assert_refused(&there, "another Patient");
    assert_eq!(rig.ask("p1-reader", &other("nobody")).await, there);
    assert_eq!(rig.versions().await, before, "a refused write was stored");
}

#[tokio::test]
async fn a_refused_field_is_in_the_audit_trail() {
    let rig = rig();
    // Refused at the door: one row, for the field that was refused, and none for the other.
    let mixed = "{ Patient(id: \"p1\") { id } PatientDelete(id: \"p2\") { id } }";
    assert_refused(&rig.ask("reader", mixed).await, "a delete beside a read");
    let rows = rig.audit().await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!((rows[0].status, rows[0].subtype.as_str()), (403, "delete"));
    assert_eq!(rows[0].resource_type.as_deref(), Some("Patient"));
    assert_eq!(rows[0].resource_id.as_deref(), Some("p2"));
    assert!(rows[0].client_id.is_some(), "{rows:?}");

    // Let in, and refused by the engine: a row for the field that ran and for the one that did not.
    let sent = patient("n");
    let mixed =
        format!("{{ Patient(id: \"p1\") {{ id }} PatientCreate(resource: '{sent}') {{ id }} }}");
    let (status, body) = rig.ask("part", &mixed).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["Patient"]["id"], "p1", "{body}");
    assert!(body["data"]["PatientCreate"].is_null(), "{body}");
    let rows = rig.audit().await;
    let mut seen: Vec<_> = rows
        .iter()
        .map(|row| (row.subtype.as_str(), row.status))
        .collect();
    seen.sort_unstable();
    assert_eq!(seen, [("create", 403), ("delete", 403), ("read", 200)]);
}
