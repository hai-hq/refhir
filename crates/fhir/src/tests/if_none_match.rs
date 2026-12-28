//! `If-None-Match: *` on an update creates only where nothing is, and the check and the write are
//! one step: of two at once for one new id, one creates it and the other is refused.

use serde_json::{json, Value};

use super::{patient, ready, run_op};
use crate::error::FhirError;
use crate::run::{dispatch, RunError};

fn create_only(id: &str, family: &str) -> Value {
    json!({"id": id, "resource": patient(id, true, family), "ifNoneMatch": "*"})
}

#[test]
fn of_two_creates_of_one_new_id_one_is_made_and_the_other_refused() {
    let harness = ready();
    harness.catalog.write().unwrap().set_update_create(true);

    // Both look and find nothing, then both commit. The second cannot: what it looked at has been
    // written since. That is what makes the server run it again, and then it finds the first.
    let catalog = harness.catalog.read().unwrap();
    let mut first = harness.db.begin();
    let mut second = harness.db.begin();
    let path = "Patient/update";
    dispatch(&mut first, &catalog, path, &create_only("p1", "First")).unwrap();
    dispatch(&mut second, &catalog, path, &create_only("p1", "Second")).unwrap();
    harness.db.commit(first).unwrap();
    let lost = harness.db.commit(second).unwrap_err();
    assert!(lost.is_occ(), "{lost}");
    drop(catalog);
    let again = run_op(&harness, path, &create_only("p1", "Second")).unwrap_err();
    assert!(
        matches!(again, RunError::Fhir(FhirError::Precondition(_))),
        "{again}"
    );
    let kept = run_op(&harness, "Patient/read", &json!({"id": "p1"})).unwrap();
    assert_eq!(kept.value["name"][0]["family"], "First");

    // The same through the whole of `run`, from many callers at once.
    const CALLERS: usize = 6;
    for round in 0..5 {
        let id = format!("race-{round}");
        let barrier = std::sync::Barrier::new(CALLERS);
        let outcomes: Vec<_> = std::thread::scope(|scope| {
            let callers: Vec<_> = (0..CALLERS)
                .map(|caller| {
                    let (harness, barrier, id) = (&harness, &barrier, &id);
                    scope.spawn(move || {
                        let args = create_only(id, &format!("Caller{caller}"));
                        barrier.wait();
                        run_op(harness, path, &args)
                    })
                })
                .collect();
            callers.into_iter().map(|one| one.join().unwrap()).collect()
        });
        let mut made = Vec::new();
        for outcome in &outcomes {
            match outcome {
                Ok(result) => {
                    assert_eq!(result.status, 201);
                    made.push(&result.value["name"][0]["family"]);
                }
                Err(RunError::Fhir(FhirError::Precondition(_))) => {}
                Err(err) => panic!("{id}: {err}"),
            }
        }
        assert_eq!(made.len(), 1, "{id}: {outcomes:?}");
        let stored = run_op(&harness, "Patient/read", &json!({"id": id})).unwrap();
        assert_eq!(&stored.value["name"][0]["family"], made[0], "{id}");
    }
}
