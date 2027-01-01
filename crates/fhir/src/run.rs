//! Run a named operation with OCC retry.
//!
//! Handlers only touch `Transaction`, so retrying them after an OCC conflict is safe.

use std::cell::Cell;
use std::collections::BTreeMap;

use refhir_database::{CommitError, Database, DocumentWrite, ReadSet};
use refhir_types::Timestamp;
use refhir_validate::validate;
use serde_json::{json, Value};

use crate::bundle;
use crate::catalog::Catalog;
use crate::error::FhirError;
use crate::history;
use crate::ops;
use crate::resolve::TxHost;
use crate::search;

/// Arguments the server puts beside a caller's own to say what it knows about the caller: the
/// scopes of the token (`_readScopes`, read by the SDC operations and by stores that must not
/// read what the token may not), whether it is an archiver, and the compartment a patient-scoped
/// token is limited to (`_patientCompartment`, read by every search), and how a search is to treat a
/// value it cannot read (`_handling`, from the `Prefer` header of a `GET`). The assumptions a write
/// rests on (`_assumptions`) are here too: the client sends them, but the server puts them under
/// this name only once it has checked how many there are. They are not the client's, so a search
/// does not take them for search parameters, and the code that adds them (and the code that makes
/// sure a client did not) uses this same list.
///
/// The key de-identified answers make their pseudonyms with (`_pseudonymKey`) and the Provenance a
/// write made for an AI client records (`_provenance`) are the server's too: a client that set the
/// key could work pseudonyms back to names, and one that set the Provenance could name someone
/// else as the writer.
///
/// `_deliveryStatus` marks the server's own write of how a Subscription's delivery is going (see
/// [`DELIVERY_STATUS`]).
pub const CONTROL_ARGS: [&str; 9] = [
    "_readScopes",
    "_sdcArchiver",
    search::PATIENT_COMPARTMENT,
    search::HANDLING,
    search::DEFAULT_COUNT,
    crate::assume::ASSUMPTIONS,
    crate::deidentify::PSEUDONYM_KEY,
    PROVENANCE,
    DELIVERY_STATUS,
];

/// The argument the server puts on its own write of a Subscription's `status` and `error`. That
/// write is made whatever the criteria are: it may be the one that says the server cannot search
/// by them, which any other write of them is refused for.
pub const DELIVERY_STATUS: &str = "_deliveryStatus";

/// The argument the server puts on a write to have the engine record a Provenance for it in the
/// same transaction: a Provenance with its `agent` (and anything else the server knows) filled
/// in. The engine adds the `target`, `recorded` and `activity`.
pub const PROVENANCE: &str = "_provenance";

/// Retries after an OCC conflict. The first attempt is not counted.
pub const MAX_OCC_FAILURES: usize = 4;

/// How long a retry after an OCC conflict waits for the write it lost to be published.
const OCC_WAIT: std::time::Duration = std::time::Duration::from_millis(500);

const ENGINE: &str = "refhir_engine";

/// Target of the per-request work counts. Off unless `RUST_LOG` names it.
const WORK: &str = "refhir_work";

#[derive(Debug)]
pub enum RunError {
    Fhir(FhirError),
    Commit(CommitError),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::Fhir(err) => write!(f, "{err}"),
            RunError::Commit(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for RunError {}

#[derive(Debug)]
pub struct RunResult {
    pub value: Value,
    pub ts: Timestamp,
    pub reads: ReadSet,
    pub wrote: bool,
    /// Document creates, updates, and deletes from the committed transaction.
    pub writes: Vec<DocumentWrite>,
    /// HTTP status when the handler chooses one. `0` means the route default.
    pub status: u16,
}

thread_local! {
    static STATUS: Cell<u16> = const { Cell::new(0) };
}

fn set_status(status: u16) {
    STATUS.set(status);
}

fn take_status() -> u16 {
    STATUS.replace(0)
}

pub fn run(
    db: &Database,
    catalog: &Catalog,
    path: &str,
    args: &Value,
) -> Result<RunResult, RunError> {
    if path == "Bundle/batch" {
        if args.get(crate::assume::ASSUMPTIONS).is_some() {
            // Each entry of a batch commits by itself, so there is no one commit to guard.
            return Err(RunError::Fhir(FhirError::Invalid(
                "a batch has no single commit for assumptions to guard: send a transaction".into(),
            )));
        }
        return bundle::batch(db, catalog, args);
    }
    refuse_if_writes_refused(db, path, args)?;
    run_in_transaction(db, path, |tx| dispatch(tx, catalog, path, args))
}

/// Load a resource under the id it names, for code that embeds the server and has data with ids
/// of its own: fixtures, a restore, a migration.
///
/// This is not an interaction. The `create` a client can reach assigns the id whatever the body
/// says, and no operation name leads here, so `/sync`, GraphQL and REST cannot. The resource is
/// validated and indexed like any other; an id already in use is a conflict.
pub fn import_resource(
    db: &Database,
    catalog: &Catalog,
    resource: &Value,
) -> Result<RunResult, RunError> {
    let type_name = resource
        .get("resourceType")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    let path = format!("{type_name}/import");
    run_in_transaction(db, &path, |tx| {
        let value = import_into(tx, catalog, resource)?;
        set_status(201);
        Ok(value)
    })
}

fn import_into(
    tx: &mut refhir_database::Transaction,
    catalog: &Catalog,
    resource: &Value,
) -> Result<Value, FhirError> {
    let type_name = resource
        .get("resourceType")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    let model = catalog.get(type_name)?;
    ops::create_with(
        tx,
        catalog,
        model,
        resource.clone(),
        ops::IdPolicy::Keep,
        ops::Checks::Now,
    )
}

/// Stages a transaction Bundle in `tx` as `Bundle/transaction` does, without committing it. A
/// bulk load stages many in one transaction and commits them with `stamp_stored_json`. Each
/// Bundle sees what the Bundles staged before it wrote, as if they had been committed in turn.
pub fn stage_transaction(
    tx: &mut refhir_database::Transaction,
    catalog: &Catalog,
    bundle: &Value,
) -> Result<(), FhirError> {
    watched(|| bundle::transaction(tx, catalog, bundle, &json!({}))).map(|_| ())
}

/// Stages `import_resource` in `tx`, without committing it.
pub fn stage_import(
    tx: &mut refhir_database::Transaction,
    catalog: &Catalog,
    resource: &Value,
) -> Result<(), FhirError> {
    watched(|| import_into(tx, catalog, resource)).map(|_| ())
}

/// A failure to read a definition or a code system fails the write, as in `run_in_transaction`.
fn watched(body: impl FnOnce() -> Result<Value, FhirError>) -> Result<Value, FhirError> {
    match refhir_validate::watching_reads(body) {
        Ok(result) => result,
        Err(failure) => Err(FhirError::Storage(failure)),
    }
}

fn run_in_transaction(
    db: &Database,
    path: &str,
    mut body: impl FnMut(&mut refhir_database::Transaction) -> Result<Value, FhirError>,
) -> Result<RunResult, RunError> {
    let started = refhir_persistence::work::snapshot();
    for attempt in 0..=MAX_OCC_FAILURES {
        let mut tx = db.begin();
        if let Some(limits) = db.transaction_limits() {
            tx.set_limits(limits);
        }
        let snapshot_ts = tx.begin_timestamp();
        tracing::debug!(
            target: ENGINE,
            operation = path,
            attempt,
            snapshot_ts = snapshot_ts.as_u64(),
            "operation started"
        );
        set_status(0);
        search::take_search_work();
        // A definition or code system that could not be read from the store was answered as if it
        // were not there. That is not an answer to give, or to commit a write on: the request
        // fails, as any other failure of the store does.
        let ran = refhir_validate::watching_reads(|| body(&mut tx));
        if let Some(breach) = tx.limit_breach() {
            return Err(RunError::Fhir(FhirError::Unprocessable(
                bundle::operation_outcome("too-costly", &breach),
            )));
        }
        let mut value = match ran {
            Ok(Ok(value)) => value,
            Ok(Err(err)) => return Err(RunError::Fhir(err)),
            Err(failure) => return Err(RunError::Fhir(FhirError::Storage(failure))),
        };
        let status = take_status();
        let reads = tx.read_set().clone();
        let written = tx.written_ids();
        let wrote = tx.has_writes();
        tracing::debug!(
            target: ENGINE,
            operation = path,
            attempt,
            wrote,
            reads = reads.summary(),
            documents_written = tx.document_write_count(),
            "operation dispatched, committing"
        );
        match db.commit_writes(tx, stamp_stored_json) {
            Ok((ts, writes)) => {
                if wrote {
                    bundle::finalize(&mut value, &written, ts);
                    log_work(path, attempt, &written, started);
                }
                tracing::debug!(
                    target: ENGINE,
                    operation = path,
                    attempt,
                    commit_ts = ts.as_u64(),
                    wrote,
                    reads = reads.summary(),
                    "operation committed"
                );
                return Ok(RunResult {
                    value,
                    ts,
                    reads,
                    wrote,
                    writes,
                    status,
                });
            }
            Err(CommitError::Occ(_)) if refhir_persistence::cancel::cancelled() => {
                return Err(RunError::Commit(CommitError::Unavailable(
                    refhir_persistence::cancel::CANCELLED.into(),
                )));
            }
            Err(CommitError::Occ(conflict)) if wrote && attempt < MAX_OCC_FAILURES => {
                tracing::debug!(
                    target: ENGINE,
                    operation = path,
                    attempt,
                    next_attempt = attempt + 1,
                    index = conflict.index_id.as_str(),
                    write_ts = conflict.write_ts.as_u64(),
                    "occ conflict, retrying operation"
                );
                // The write this one lost to may still be persisting: it has its timestamp but is
                // not in the snapshot yet. A retry begun now would read what it read before and
                // lose to the same write again, every attempt in a few microseconds, so it waits
                // until that write is published (or the wait runs out, and it tries anyway).
                db.wait_for_ts(conflict.write_ts, OCC_WAIT);
                continue;
            }
            // An operation that wrote and that [`writes`] does not know.
            Err(CommitError::WritesRefused) => return Err(writes_refused()),
            Err(err) => return Err(RunError::Commit(err)),
        }
    }
    unreachable!("OCC retry loop returns on every attempt");
}

/// Refuses a write before anything of it is looked at, when the database takes none: what is wrong
/// with the write, or whether what it names is there, is beside the point. The commit refuses
/// whatever gets past this (see [`Database::refuse_writes`]). A batch answers for each entry.
pub(crate) fn refuse_if_writes_refused(
    db: &Database,
    path: &str,
    args: &Value,
) -> Result<(), RunError> {
    if db.writes_refused() && writes(path, args) {
        return Err(writes_refused());
    }
    Ok(())
}

fn writes_refused() -> RunError {
    RunError::Fhir(FhirError::Forbidden(
        refhir_database::WRITES_REFUSED.to_string(),
    ))
}

/// Whether the operation at `path` is one that writes. A batch is not: its entries are, or are not.
fn writes(path: &str, args: &Value) -> bool {
    match path {
        "Bundle/batch" => false,
        "Bundle/transaction" => bundle_writes(args).next().is_some(),
        _ => {
            let op = path.split_once('/').map_or("", |(_, op)| op);
            WRITES.contains(&op)
                || matches!(op, "$install" | "$submit" | "$meta-add" | "$meta-delete")
        }
    }
}

fn log_work(
    path: &str,
    attempt: usize,
    written: &[refhir_database::WrittenId],
    started: refhir_persistence::work::Work,
) {
    if !tracing::enabled!(target: WORK, tracing::Level::DEBUG) {
        return;
    }
    let work = refhir_persistence::work::snapshot() - started;
    tracing::debug!(
        target: WORK,
        operation = path,
        attempts = attempt + 1,
        resources = written.len(),
        calls = work.calls,
        documents_read = work.documents_read,
        index_rows_read = work.index_rows_read,
        index_rows_counted = work.index_rows_counted,
        documents_written = work.documents_written,
        index_rows_written = work.index_rows_written,
        read_intervals = work.read_intervals,
        keys_checked = work.keys_checked,
        enter_wait_ns = work.enter_wait_ns,
        check_ns = work.check_ns,
        precheck_ns = work.precheck_ns,
        persist_ns = work.persist_ns,
        publish_wait_ns = work.publish_wait_ns,
        pages_read = work.pages_read,
        pages_written = work.pages_written,
        "work"
    );
}

pub fn stamp_stored_json(json: &mut Value, ts: Timestamp) {
    if json.get("resourceType").is_some() {
        ops::set_version(json, ts);
    }
}

pub fn dispatch(
    tx: &mut refhir_database::Transaction,
    catalog: &Catalog,
    path: &str,
    args: &Value,
) -> Result<Value, FhirError> {
    if args.get(crate::assume::ASSUMPTIONS).is_some() {
        // Checked first, in this transaction, so the queries' reads guard the commit; then the
        // operation runs without them, and nothing it runs in turn checks them again.
        crate::assume::check(tx, catalog, args)?;
        let mut rest = args.clone();
        if let Some(object) = rest.as_object_mut() {
            object.remove(crate::assume::ASSUMPTIONS);
        }
        return dispatch(tx, catalog, path, &rest);
    }
    let scopes = crate::scopes::caller_scopes(args);
    let deidentifier = if crate::deidentify::requested(args, scopes.as_deref())? {
        Some(crate::deidentify::Deidentifier::new(catalog, args))
    } else {
        None
    };
    let (type_name, op) = path.split_once('/').unwrap_or((path, ""));
    if let Some(deidentifier) = &deidentifier {
        before_deidentified(tx, catalog, deidentifier, path, args)?;
    }
    let write = WRITES.contains(&op);
    if write {
        crate::basis::check(tx, catalog, args)?;
    }
    let provenance = if write { args.get(PROVENANCE) } else { None };
    // A deleted resource cannot be pointed at, so its Provenance is written while it is there.
    if op == "delete" {
        if let Some(template) = provenance {
            record_provenance(tx, catalog, template, type_name, &id_arg(args)?, "DELETE")?;
        }
    }
    let mut value = if write || matches!(op, "read" | "vread") {
        dispatch_inner(tx, catalog, path, args)?
    } else {
        crate::objects::with_content_budget(PAGE_CONTENT_BYTES, || {
            dispatch_inner(tx, catalog, path, args)
        })?
    };
    if let Some(template) = provenance.filter(|_| op != "delete") {
        if let (Some(written_type), Some(id)) = (
            value.get("resourceType").and_then(Value::as_str),
            value.get("id").and_then(Value::as_str),
        ) {
            let activity = if op == "create" || take_peek_status() == 201 {
                "CREATE"
            } else {
                "UPDATE"
            };
            let (written_type, id) = (written_type.to_string(), id.to_string());
            record_provenance(tx, catalog, template, &written_type, &id, activity)?;
        }
    }
    if let Some(deidentifier) = &deidentifier {
        deidentifier.apply(&mut value);
    }
    Ok(value)
}

/// The operations that write the resource they name, which a basis and a Provenance apply to.
const WRITES: [&str; 7] = [
    "create",
    "update",
    "patch",
    "delete",
    "conditional-create",
    "conditional-update",
    "conditional-delete",
];

/// Whether a replica hands this write to the primary without running it. What its snapshot says of
/// a resource can be out of date, so it does not judge an `ifMatch` or an `ifNoneMatch`: only the
/// process that commits can. A batch has no commit of its own to be refused: each entry fails by
/// itself, so a replica would answer its refusals one entry at a time inside a success.
pub(crate) fn left_to_primary(path: &str, args: &Value) -> bool {
    let conditional = |given: &Value| {
        ["ifMatch", "ifNoneMatch"]
            .iter()
            .any(|name| given.get(name).is_some_and(|value| !value.is_null()))
    };
    let mut writes = bundle_writes(args);
    match path {
        "Bundle/batch" => writes.next().is_some(),
        "Bundle/transaction" => writes.any(conditional),
        _ => {
            let op = path.split_once('/').map_or("", |(_, op)| op);
            WRITES.contains(&op) && conditional(args)
        }
    }
}

/// The `request` of each entry of a Bundle that is not a read.
fn bundle_writes(args: &Value) -> impl Iterator<Item = &Value> {
    let bundle = args.get("resource").unwrap_or(args);
    bundle
        .get("entry")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|entry| entry.get("request").unwrap_or(&Value::Null))
        .filter(|request| {
            request
                .get("method")
                .and_then(Value::as_str)
                .is_none_or(|method| {
                    !["GET", "HEAD"]
                        .iter()
                        .any(|read| method.eq_ignore_ascii_case(read))
                })
        })
}

/// The status the operation set so far, left in place for the route.
fn take_peek_status() -> u16 {
    STATUS.get()
}

/// Write the Provenance `template` describes for a write of `type_name/id`, in the write's own
/// transaction: whoever reads the resource can find who wrote it, and the two are stored together
/// or not at all.
fn record_provenance(
    tx: &mut refhir_database::Transaction,
    catalog: &Catalog,
    template: &Value,
    type_name: &str,
    id: &str,
    activity: &str,
) -> Result<(), FhirError> {
    let mut provenance = template.clone();
    let Some(object) = provenance.as_object_mut() else {
        return Err(FhirError::Invalid(format!("{PROVENANCE} is a Provenance")));
    };
    object.insert("resourceType".into(), json!("Provenance"));
    object.remove("id");
    object.insert(
        "target".into(),
        json!([{"reference": format!("{type_name}/{id}")}]),
    );
    object.insert(
        "recorded".into(),
        json!(crate::instant::format(crate::instant::now_ms())),
    );
    object.insert(
        "activity".into(),
        json!({"coding": [{
            "system": "http://terminology.hl7.org/CodeSystem/v3-DataOperation",
            "code": activity
        }]}),
    );
    let model = catalog.get("Provenance")?;
    ops::create(tx, catalog, model, provenance)?;
    Ok(())
}

/// Refuse what the de-identified view cannot answer: an operation that would find or hand out
/// what it hides, a search by what it hides, and a change to a resource it does not show whole.
fn before_deidentified(
    tx: &mut refhir_database::Transaction,
    catalog: &Catalog,
    deidentifier: &crate::deidentify::Deidentifier<'_>,
    path: &str,
    args: &Value,
) -> Result<(), FhirError> {
    use crate::deidentify::Gate;
    if path == "Bundle/transaction" {
        return Err(FhirError::Forbidden(
            "a transaction is not available in the de-identified view; send its entries one at \
             a time, or as a batch"
                .into(),
        ));
    }
    if path == "system/history" {
        return Ok(());
    }
    let (type_name, op) = path
        .split_once('/')
        .ok_or_else(|| FhirError::Invalid(format!("bad operation {path}")))?;
    match crate::deidentify::gate(type_name, op, args.get("resource").is_some()) {
        Gate::Refused(why) => return Err(FhirError::Forbidden(why)),
        Gate::Search => {
            let params = search_args(args)?;
            crate::deidentify::check_search(deidentifier, catalog, type_name, &params)?;
        }
        Gate::Answer => {}
    }
    if matches!(op, "update" | "patch") {
        let model = catalog.get(type_name)?;
        match ops::read(tx, model, &id_arg(args)?) {
            Ok(stored) => crate::deidentify::check_change(deidentifier, &stored, type_name)?,
            Err(FhirError::NotFound(_) | FhirError::Gone(_)) => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn dispatch_inner(
    tx: &mut refhir_database::Transaction,
    catalog: &Catalog,
    path: &str,
    args: &Value,
) -> Result<Value, FhirError> {
    let scopes = crate::scopes::caller_scopes(args);
    let patient = caller_patient(args, scopes.as_deref())?;
    let marked;
    let args = if patient.is_some() && writes_resource(path) {
        marked = crate::cards::mark_patient_written(path, args);
        &marked
    } else {
        args
    };
    if path == "Bundle/transaction" {
        let bundle = args.get("resource").unwrap_or(args);
        return bundle::transaction(tx, catalog, bundle, args);
    }
    let (type_name, op) = path
        .split_once('/')
        .ok_or_else(|| FhirError::Invalid(format!("bad operation {path}")))?;
    if matches!(
        op,
        "$expand" | "$expandability" | "$validate-code" | "$lookup" | "$translate" | "$subsumes"
    ) {
        let args = crate::terms::resolve_instance(tx, catalog, type_name, op, args)?;
        return crate::terms::operation(catalog, type_name, op, &args);
    }
    if path == "system/history" {
        if patient.is_some() {
            return Err(outside_patient());
        }
        if let Some(scopes) = &scopes {
            crate::scopes::require(scopes, "*", "search")?;
        }
        return history::system_history(
            tx,
            catalog,
            since_arg(args)?,
            optional_usize(args, "_count")?.map(|count| count.min(MAX_PAGE)),
            optional_usize(args, "_offset")?.unwrap_or(0),
        );
    }
    let model = catalog.get(type_name)?;
    let reach = match &scopes {
        Some(scopes) => authorize_operation(scopes, catalog, type_name, op, args)?,
        None => crate::scopes::Reach::All,
    };
    if type_name == "Binary" {
        if let Some(scopes) = &scopes {
            binary_within_scopes(tx, catalog, model, scopes, op, args)?;
        }
    }
    // An operation on one resource reads it, so it is held to the part of its type the caller's
    // scopes reach, as a read is. (`$summary` may find its patient by identifier, and checks the
    // one it finds.)
    let instance_read = matches!(
        op,
        "$meta" | "$everything" | "$document" | "$health-cards-issue"
    ) || (op == "$validate" && args.get("resource").is_none());
    if instance_read {
        if let Some(id) = args
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            within_reach(tx, catalog, model, id, &reach)?;
        }
    }
    if let Some(patient) = patient {
        patient_may(tx, catalog, model, op, args, patient, instance_read)?;
    }
    let value = match op {
        "create" => {
            let resource = crate::sdc::prepare_store(tx, catalog, args, resource_arg(args)?)?;
            let value = ops::create(tx, catalog, model, resource)?;
            set_status(201);
            Ok(value)
        }
        "read" => {
            catalog.deny_response_read(type_name)?;
            let id = id_arg(args)?;
            let value = ops::read(tx, model, &id)?;
            within_reach(tx, catalog, model, &id, &reach)?;
            if let Some(scopes) = &scopes {
                context_within_scopes(tx, catalog, scopes, &value, "read")?;
            }
            if let Some(patient) = patient {
                require_in_patient(tx, catalog, &value, patient)?;
            }
            Ok(value)
        }
        "update" => {
            let resource = crate::sdc::prepare_store(tx, catalog, args, resource_arg(args)?)?;
            let (value, status) = ops::update_status(
                tx,
                catalog,
                model,
                &id_arg(args)?,
                resource,
                &ops::Preconditions::of(args)?,
            )?;
            if status == 201 {
                set_status(201);
            }
            Ok(value)
        }
        "delete" => ops::delete(
            tx,
            catalog,
            model,
            &id_arg(args)?,
            &ops::Preconditions::of(args)?,
        ),
        "patch" => {
            let when = ops::Preconditions::of(args)?;
            let id = id_arg(args)?;
            let patch = args
                .get("patch")
                .ok_or_else(|| FhirError::Invalid("patch is required".into()))?;
            let resource = patched(tx, catalog, model, &id, patch, patient)?;
            // What the patch would store is judged as an update's body is.
            if let Some(scopes) = &scopes {
                context_within_scopes(tx, catalog, scopes, &resource, "update")?;
            }
            let resource = crate::sdc::prepare_store(tx, catalog, args, resource)?;
            ops::update(tx, catalog, model, &id, resource, &when)
        }
        "conditional-create" => {
            let resource = crate::sdc::prepare_store(tx, catalog, args, resource_arg(args)?)?;
            let limits = caller_limits(args, &reach);
            let (value, status) = ops::conditional_create_limited(
                tx,
                catalog,
                model,
                resource,
                args.get("ifNoneExist")
                    .and_then(|value| value.as_str())
                    .unwrap_or(""),
                &limits,
            )?;
            set_status(status);
            Ok(value)
        }
        "conditional-update" => {
            let when = ops::Preconditions::by_search(args)?;
            let resource = crate::sdc::prepare_store(tx, catalog, args, resource_arg(args)?)?;
            let limits = caller_limits(args, &reach);
            let (value, status) = ops::conditional_update_limited(
                tx,
                catalog,
                model,
                resource,
                args.get("query")
                    .and_then(|value| value.as_str())
                    .unwrap_or(""),
                &when,
                &limits,
            )?;
            set_status(status);
            Ok(value)
        }
        "conditional-delete" => {
            let when = ops::Preconditions::by_search(args)?;
            ops::conditional_delete_limited(
                tx,
                catalog,
                model,
                args.get("query")
                    .and_then(|value| value.as_str())
                    .unwrap_or(""),
                &when,
                &caller_limits(args, &reach),
            )?;
            Ok(Value::Null)
        }
        "vread" => {
            catalog.deny_response_read(type_name)?;
            let version = args
                .get("versionId")
                .and_then(|value| value.as_str())
                .ok_or_else(|| FhirError::Invalid("versionId is required".into()))?;
            let id = id_arg(args)?;
            let value = history::vread(tx, model, &id, version)?;
            within_reach(tx, catalog, model, &id, &reach)?;
            if let Some(scopes) = &scopes {
                context_within_scopes(tx, catalog, scopes, &value, "read")?;
            }
            if let Some(patient) = patient {
                require_in_patient(tx, catalog, &value, patient)?;
            }
            Ok(value)
        }
        "history" => {
            catalog.deny_response_read(type_name)?;
            if let Some(id) = args.get("id").and_then(|value| value.as_str()) {
                if !id.is_empty() {
                    within_reach(tx, catalog, model, id, &reach)?;
                    let bundle = history::history(
                        tx,
                        model,
                        id,
                        optional_usize(args, "_count")?,
                        optional_usize(args, "_offset")?.unwrap_or(0),
                    )?;
                    if let Some(patient) = patient {
                        for version in bundle
                            .get("entry")
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .filter_map(|entry| entry.get("resource"))
                        {
                            require_in_patient(tx, catalog, version, patient)?;
                        }
                    }
                    if let Some(scopes) = &scopes {
                        for entry in bundle
                            .get("entry")
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                        {
                            if let Some(version) = entry.get("resource") {
                                context_within_scopes(tx, catalog, scopes, version, "read")?;
                            }
                        }
                    }
                    return Ok(bundle);
                }
            }
            if patient.is_some() {
                return Err(outside_patient());
            }
            if reach != crate::scopes::Reach::All {
                return Err(FhirError::Forbidden(format!(
                    "scope allows only some {type_name} resources, so their history is read one \
                     resource at a time"
                )));
            }
            let mut bundle = history::type_history(
                tx,
                model,
                since_arg(args)?,
                optional_usize(args, "_count")?.map(|count| count.min(MAX_PAGE)),
                optional_usize(args, "_offset")?.unwrap_or(0),
            )?;
            if let Some(scopes) = &scopes {
                keep_within_scopes(tx, catalog, scopes, &reach, false, &mut bundle)?;
            }
            Ok(bundle)
        }
        "search" => {
            let mut params = search_args(args)?;
            page_by_default(&mut params, args)?;
            cap_page(&mut params);
            let Some(scopes) = &scopes else {
                return search::search_handling(tx, catalog, model, &params, handling_arg(args));
            };
            search::linked_within_scopes(catalog, model, &params, scopes)?;
            // A scope limited by one search is that search added to the caller's; with several,
            // what is found is checked against them one by one.
            let filter_matches = match &reach {
                crate::scopes::Reach::Matching(queries) if queries.len() == 1 => {
                    for (name, value) in crate::patch::parse_query(&queries[0]) {
                        search::add_param(&mut params, name, value);
                    }
                    false
                }
                crate::scopes::Reach::Matching(_) => true,
                crate::scopes::Reach::All => false,
            };
            let mut bundle =
                search::search_handling(tx, catalog, model, &params, handling_arg(args))?;
            keep_within_scopes(tx, catalog, scopes, &reach, filter_matches, &mut bundle)?;
            Ok(bundle)
        }
        "$populate" | "$assemble" | "$next-question" | "$behavior" | "$extract" => {
            crate::sdc::operation(tx, catalog, type_name, op, args)
        }
        "$validate" => {
            let resource = if args.get("resource").is_some() {
                resource_arg(args)?
            } else {
                catalog.deny_response_read(type_name)?;
                ops::read(tx, model, &id_arg(args)?)?
            };
            let profiles = profile_arg(args);
            let mut outcome = validation_with_profile(tx, catalog, &resource, &profiles);
            let issues = crate::sdc::store_issues(tx, catalog, args, &resource);
            merge_issues(&mut outcome, issues);
            Ok(outcome)
        }
        "$meta" => {
            catalog.deny_response_read(type_name)?;
            crate::meta::get(tx, model, &id_arg(args)?)
        }
        "$meta-add" => {
            catalog.deny_response_read(type_name)?;
            crate::meta::add(tx, catalog, model, &id_arg(args)?, &resource_arg(args)?)
        }
        "$meta-delete" => {
            catalog.deny_response_read(type_name)?;
            if patient.is_some() && crate::cards::names_mark(&resource_arg(args)?) {
                return Err(FhirError::Forbidden(
                    "a patient-scoped token cannot remove the patient-written tag".into(),
                ));
            }
            crate::meta::delete(tx, catalog, model, &id_arg(args)?, &resource_arg(args)?)
        }
        "$everything" => {
            catalog.deny_response_read(type_name)?;
            crate::meta::everything(tx, catalog, model, &id_arg(args)?, args)
        }
        "$document" => crate::meta::document(tx, catalog, model, &id_arg(args)?, args),
        "$health-cards-issue" => {
            catalog.deny_response_read(type_name)?;
            crate::cards::issue(tx, catalog, model, args)
        }
        "$summary" => {
            catalog.deny_response_read(type_name)?;
            crate::summary::summary(tx, catalog, model, args)
        }
        "$match" => {
            if reach != crate::scopes::Reach::All {
                return Err(FhirError::Forbidden(format!(
                    "scope allows search of only some {type_name} resources, and $match would \
                     compare every one"
                )));
            }
            crate::patient_match::operation(tx, catalog, type_name, args)
        }
        "$submit" => crate::submit::operation(tx, catalog, type_name, args),
        "$apply" => crate::apply::operation(tx, catalog, type_name, args),
        other => Err(FhirError::Unsupported(format!(
            "unsupported operation {type_name}/{other}"
        ))),
    }?;
    // What a write stores must be the patient's too.
    if let Some(patient) = patient {
        if matches!(
            op,
            "create" | "update" | "patch" | "conditional-create" | "conditional-update"
        ) && value.get("resourceType").is_some()
        {
            require_in_patient(tx, catalog, &value, patient)?;
        }
    }
    Ok(value)
}

/// The resource `id` as `patch` makes it, not stored yet. A caller limited to one patient may patch
/// what is theirs.
pub(crate) fn patched(
    tx: &mut refhir_database::Transaction,
    catalog: &Catalog,
    model: &crate::catalog::ResourceModel,
    id: &str,
    patch: &Value,
    patient: Option<&str>,
) -> Result<Value, FhirError> {
    catalog.deny_response_read(&model.name)?;
    let mut resource = ops::read(tx, model, id)?;
    if let Some(patient) = patient {
        require_in_patient(tx, catalog, &resource, patient)?;
    }
    crate::patch::apply(&mut resource, patch)?;
    if patient.is_some() {
        crate::cards::mark_resource(&mut resource);
    }
    Ok(resource)
}

/// Whether `path` stores a resource the request sends.
fn writes_resource(path: &str) -> bool {
    path == "Bundle/transaction"
        || path.rsplit_once('/').is_some_and(|(_, op)| {
            matches!(
                op,
                "create" | "update" | "conditional-create" | "conditional-update"
            )
        })
}

/// The patient the server limited the caller to (`_patientCompartment`), as an id. A token with a
/// `patient/` scope must have one.
pub(crate) fn caller_patient<'a>(
    args: &'a Value,
    scopes: Option<&[String]>,
) -> Result<Option<&'a str>, FhirError> {
    let patient = match args.get(search::PATIENT_COMPARTMENT) {
        None => None,
        Some(Value::String(text)) => Some(text.strip_prefix("Patient/").ok_or_else(|| {
            FhirError::Invalid(format!(
                "{} must be Patient/id",
                search::PATIENT_COMPARTMENT
            ))
        })?),
        Some(_) => {
            return Err(FhirError::Invalid(format!(
                "{} must be a string",
                search::PATIENT_COMPARTMENT
            )))
        }
    };
    let patient_scoped =
        scopes.is_some_and(|scopes| scopes.iter().any(|scope| scope.starts_with("patient/")));
    if patient.is_none() && patient_scoped {
        return Err(FhirError::Forbidden(
            "a patient/ scope needs the patient it is for, and this token names none".into(),
        ));
    }
    Ok(patient)
}

pub(crate) fn outside_patient() -> FhirError {
    FhirError::Forbidden("token is limited to a different patient".into())
}

/// Refuse what a caller limited to `patient` may not do before it runs: an operation that reads
/// across patients, or one on a stored resource that is not the patient's.
fn patient_may(
    tx: &mut refhir_database::Transaction,
    catalog: &Catalog,
    model: &crate::catalog::ResourceModel,
    op: &str,
    args: &Value,
    patient: &str,
    instance_read: bool,
) -> Result<(), FhirError> {
    let named = args
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    match op {
        "$match" | "$submit" | "$apply" => Err(outside_patient()),
        "$summary" => match named {
            Some(id) => stored_in_patient(tx, catalog, model, id, patient),
            None => Err(outside_patient()),
        },
        "update" | "delete" | "$meta-add" | "$meta-delete" => match named {
            Some(id) => stored_in_patient(tx, catalog, model, id, patient),
            None => Ok(()),
        },
        _ if instance_read => match named {
            Some(id) => stored_in_patient(tx, catalog, model, id, patient),
            None => Ok(()),
        },
        _ => Ok(()),
    }
}

/// Refuse the stored resource of `model` with `id` unless it is the patient's. One that is not
/// there is left to the operation.
fn stored_in_patient(
    tx: &mut refhir_database::Transaction,
    catalog: &Catalog,
    model: &crate::catalog::ResourceModel,
    id: &str,
    patient: &str,
) -> Result<(), FhirError> {
    match ops::read(tx, model, id) {
        Ok(stored) => require_in_patient(tx, catalog, &stored, patient),
        Err(FhirError::NotFound(_) | FhirError::Gone(_)) => Ok(()),
        Err(err) => Err(err),
    }
}

pub(crate) fn require_in_patient(
    tx: &mut refhir_database::Transaction,
    catalog: &Catalog,
    resource: &Value,
    patient: &str,
) -> Result<(), FhirError> {
    if in_patient_compartment(tx, catalog, resource, patient) {
        Ok(())
    } else {
        Err(outside_patient())
    }
}

/// Whether `resource` is the patient's: in their compartment, or, for a Binary with a
/// `securityContext`, when the resource that names is (R4 binary.html#security).
pub(crate) fn in_patient_compartment(
    tx: &mut refhir_database::Transaction,
    catalog: &Catalog,
    resource: &Value,
    patient: &str,
) -> bool {
    if resource.get("resourceType").and_then(Value::as_str) == Some("Binary") {
        let Some((type_name, id)) = resource
            .pointer("/securityContext/reference")
            .and_then(Value::as_str)
            .and_then(|reference| {
                let mut parts = reference.split('/');
                Some((parts.next()?, parts.next()?))
            })
        else {
            return false;
        };
        // A Binary's context is never another Binary: that would chain without end.
        if type_name == "Binary" {
            return false;
        }
        let Ok(model) = catalog.get(type_name) else {
            return false;
        };
        return match ops::read(tx, model, id) {
            Ok(context) => {
                search::resource_in_compartment(catalog, tx, &context, "Patient", patient)
            }
            Err(_) => false,
        };
    }
    search::resource_in_compartment(catalog, tx, resource, "Patient", patient)
}

/// Whether a resource of `type_name` belongs to the Patient compartment at all.
pub(crate) fn belongs_to_patient(catalog: &Catalog, type_name: &str) -> bool {
    type_name == "Patient"
        || catalog
            .compartment("Patient")
            .is_some_and(|compartment| compartment.params_for(type_name).is_some())
}

/// What a conditional operation's search is held to: the caller's compartment and the part of
/// the type their scopes reach.
pub(crate) fn caller_limits(args: &Value, reach: &crate::scopes::Reach) -> ops::Limits {
    ops::Limits {
        compartment: args
            .get(search::PATIENT_COMPARTMENT)
            .and_then(Value::as_str)
            .map(str::to_string),
        queries: match reach {
            crate::scopes::Reach::Matching(queries) => queries.clone(),
            crate::scopes::Reach::All => Vec::new(),
        },
    }
}

/// Refuse an operation the caller's scopes do not allow, and say how far they reach into its
/// type for what it reads.
fn authorize_operation(
    scopes: &[String],
    catalog: &Catalog,
    type_name: &str,
    op: &str,
    args: &Value,
) -> Result<crate::scopes::Reach, FhirError> {
    let mut reach = crate::scopes::Reach::All;
    for interaction in crate::scopes::operation_interactions(op, args, catalog.update_create()) {
        let found = crate::scopes::reach(scopes, type_name, interaction)?;
        if found == crate::scopes::Reach::All {
            continue;
        }
        if !matches!(interaction, "read" | "search") {
            // What a write would store is not checked against a scope's search, so a scope
            // limited by one does not let it write.
            return Err(FhirError::Forbidden(format!(
                "scope allows {interaction} of only some {type_name} resources, which this \
                 server does not check a write against"
            )));
        }
        reach = found;
    }
    // A conditional write runs a search too.
    let query = match op {
        "conditional-create" => args.get("ifNoneExist"),
        "conditional-update" | "conditional-delete" => args.get("query"),
        _ => None,
    };
    if let Some(query) = query.and_then(Value::as_str) {
        let params = crate::patch::parse_query(query);
        search::linked_within_scopes(catalog, catalog.get(type_name)?, &params, scopes)?;
    }
    Ok(reach)
}

/// Refuse a resource of `model` that the caller's scopes reach only in part, unless it is in
/// that part.
fn within_reach(
    tx: &mut refhir_database::Transaction,
    catalog: &Catalog,
    model: &crate::catalog::ResourceModel,
    id: &str,
    reach: &crate::scopes::Reach,
) -> Result<(), FhirError> {
    let crate::scopes::Reach::Matching(queries) = reach else {
        return Ok(());
    };
    if matches_any(tx, catalog, model, id, queries)? {
        Ok(())
    } else {
        Err(FhirError::Forbidden(format!(
            "scope does not allow read of this {}",
            model.name
        )))
    }
}

/// A Binary with a `securityContext` is reached as that resource is (R4 binary.html#security): a
/// token that may not read (or change) the resource it names may not read (or change) the Binary.
pub(crate) fn context_within_scopes(
    tx: &mut refhir_database::Transaction,
    catalog: &Catalog,
    scopes: &[String],
    resource: &Value,
    interaction: &str,
) -> Result<(), FhirError> {
    if resource.get("resourceType").and_then(Value::as_str) != Some("Binary") {
        return Ok(());
    }
    let Some(reference) = resource
        .pointer("/securityContext/reference")
        .and_then(Value::as_str)
    else {
        return Ok(());
    };
    // A relative `Type/id` (with or without `/_history/n`) names a resource here; anything else
    // names one this server cannot judge, and only a token that may read every type passes it.
    let mut parts = reference.split('/');
    let (Some(type_name), Some(id)) = (parts.next(), parts.next()) else {
        return crate::scopes::require(scopes, "*", interaction);
    };
    let Ok(model) = catalog.get(type_name) else {
        return crate::scopes::require(scopes, "*", interaction);
    };
    let refused = || {
        FhirError::Forbidden(format!(
            "access to this Binary is access to {type_name}/{id}, and scope does not allow \
             {interaction} of it"
        ))
    };
    match crate::scopes::reach(scopes, type_name, interaction).map_err(|_| refused())? {
        crate::scopes::Reach::All => Ok(()),
        crate::scopes::Reach::Matching(queries) => {
            if matches_any(tx, catalog, model, id, &queries)? {
                Ok(())
            } else {
                Err(refused())
            }
        }
    }
}

/// What an operation on a Binary with a `securityContext` reaches, checked before it runs, for
/// the operations that are not checked on what they return (read, vread, history and search are):
/// a change needs leave to change the resource the Binary names now and the one a new version
/// would name, and reading its tags or validating it needs leave to read it. A conditional
/// operation is judged on the Binary its query matches, when it matches the one it would act on.
pub(crate) fn binary_within_scopes(
    tx: &mut refhir_database::Transaction,
    catalog: &Catalog,
    model: &crate::catalog::ResourceModel,
    scopes: &[String],
    op: &str,
    args: &Value,
) -> Result<(), FhirError> {
    let named = || {
        args.get("id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .into_iter()
            .collect::<Vec<_>>()
    };
    let text = |name: &str| args.get(name).and_then(Value::as_str).unwrap_or("");
    let (stored, interaction) = match op {
        "create" => (Vec::new(), "update"),
        "update" | "patch" | "delete" | "$meta-add" | "$meta-delete" => (named(), "update"),
        "$meta" => (named(), "read"),
        "$validate" if args.get("resource").is_none() => (named(), "read"),
        "conditional-update" | "conditional-delete" => {
            (only_match(tx, catalog, model, text("query"))?, "update")
        }
        // A match is handed back instead of created: that is a read of it.
        "conditional-create" => (only_match(tx, catalog, model, text("ifNoneExist"))?, "read"),
        _ => return Ok(()),
    };
    for id in stored {
        match ops::read(tx, model, &id) {
            Ok(found) => context_within_scopes(tx, catalog, scopes, &found, interaction)?,
            Err(FhirError::NotFound(_) | FhirError::Gone(_)) => {}
            Err(err) => return Err(err),
        }
    }
    if matches!(
        op,
        "create" | "update" | "conditional-create" | "conditional-update"
    ) {
        if let Some(resource) = args.get("resource") {
            context_within_scopes(tx, catalog, scopes, resource, "update")?;
        }
    }
    Ok(())
}

/// The id a conditional operation with `query` acts on: its one match. With none or several, it
/// acts on no stored resource.
fn only_match(
    tx: &mut refhir_database::Transaction,
    catalog: &Catalog,
    model: &crate::catalog::ResourceModel,
    query: &str,
) -> Result<Vec<String>, FhirError> {
    let found = ops::search_ids(tx, catalog, model, query)?;
    Ok(if found.len() == 1 { found } else { Vec::new() })
}

/// Refuse `resource` to the caller whose scopes are on `args` where they may not read it, as far
/// as a Binary's `securityContext` goes. Without scopes on the arguments, nothing is refused.
pub(crate) fn context_readable(
    tx: &mut refhir_database::Transaction,
    catalog: &Catalog,
    args: &Value,
    resource: &Value,
) -> Result<(), FhirError> {
    match crate::scopes::caller_scopes(args) {
        Some(scopes) => context_within_scopes(tx, catalog, &scopes, resource, "read"),
        None => Ok(()),
    }
}

/// What a token's scopes let it read or find of a type: `None` where they reach none of it.
fn read_reach(scopes: &[String], type_name: &str) -> Option<crate::scopes::Reach> {
    use crate::scopes::Reach;
    match (
        crate::scopes::reach(scopes, type_name, "read"),
        crate::scopes::reach(scopes, type_name, "search"),
    ) {
        (Ok(Reach::All), _) | (_, Ok(Reach::All)) => Some(Reach::All),
        (Ok(Reach::Matching(mut read)), Ok(Reach::Matching(search))) => {
            read.extend(search);
            Some(Reach::Matching(read))
        }
        (Ok(found), Err(_)) | (Err(_), Ok(found)) => Some(found),
        (Err(_), Err(_)) => None,
    }
}

/// Whether `scopes` reach only part of a type: a scope for it is limited by a search.
pub(crate) fn reach_is_limited(scopes: &[String], type_name: &str) -> bool {
    matches!(
        read_reach(scopes, type_name),
        Some(crate::scopes::Reach::Matching(_))
    )
}

/// Whether `scopes` let their holder read `resource`, for what an operation gathers on its own
/// (a document, a summary, `$everything`, a form's reads) rather than through a read or a search:
/// its type, the part of the type a scope limited by a search reaches, and, for a Binary, the
/// resource its `securityContext` names.
pub(crate) fn readable(
    tx: &mut refhir_database::Transaction,
    catalog: &Catalog,
    scopes: &[String],
    resource: &Value,
) -> Result<bool, FhirError> {
    let Some(type_name) = resource.get("resourceType").and_then(Value::as_str) else {
        return Ok(false);
    };
    match read_reach(scopes, type_name) {
        None => return Ok(false),
        Some(crate::scopes::Reach::All) => {}
        Some(crate::scopes::Reach::Matching(queries)) => {
            let (Ok(model), Some(id)) = (
                catalog.get(type_name),
                resource.get("id").and_then(Value::as_str),
            ) else {
                return Ok(false);
            };
            if !matches_any(tx, catalog, model, id, &queries)? {
                return Ok(false);
            }
        }
    }
    binary_readable(tx, catalog, scopes, resource)
}

/// `resources` without those `scopes` do not let their holder read; all of them without scopes.
pub(crate) fn keep_readable(
    tx: &mut refhir_database::Transaction,
    catalog: &Catalog,
    scopes: Option<&[String]>,
    resources: Vec<Value>,
) -> Result<Vec<Value>, FhirError> {
    let Some(scopes) = scopes else {
        return Ok(resources);
    };
    let mut kept = Vec::with_capacity(resources.len());
    for resource in resources {
        if readable(tx, catalog, scopes, &resource)? {
            kept.push(resource);
        }
    }
    Ok(kept)
}

/// Whether `scopes` let their holder read `resource`, as far as a Binary's `securityContext`
/// goes (R4 binary.html#security): for what reads stored resources outside an operation, such as
/// an export.
pub fn binary_readable(
    tx: &mut refhir_database::Transaction,
    catalog: &Catalog,
    scopes: &[String],
    resource: &Value,
) -> Result<bool, FhirError> {
    match context_within_scopes(tx, catalog, scopes, resource, "read") {
        Ok(()) => Ok(true),
        Err(FhirError::Forbidden(_)) => Ok(false),
        Err(err) => Err(err),
    }
}

/// Whether the resource of `model` with `id` is found by one of `queries`.
pub(crate) fn matches_any(
    tx: &mut refhir_database::Transaction,
    catalog: &Catalog,
    model: &crate::catalog::ResourceModel,
    id: &str,
    queries: &[String],
) -> Result<bool, FhirError> {
    for query in queries {
        let mut params = crate::patch::parse_query(query);
        params.retain(|name, _| !name.starts_with("_include") && !name.starts_with("_revinclude"));
        // A query that names ids finds this one only if it is among them: putting this id in its
        // place would find it whatever the query named.
        if let Some(named) = params.get("_id") {
            if !named.split(',').any(|named| named.trim() == id) {
                continue;
            }
        }
        params.insert("_id".into(), id.to_string());
        let bundle = search::search(tx, catalog, model, &params)?;
        let found = bundle
            .get("entry")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .any(|entry| {
                entry.pointer("/search/mode").and_then(Value::as_str) != Some("include")
                    && entry.pointer("/resource/id").and_then(Value::as_str) == Some(id)
            });
        if found {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Take out of a search's page what the caller may not read: included resources of a type their
/// scopes do not reach (or outside the part they reach), and, where `filter_matches`, matches
/// outside the part of the searched type they reach. A page that lost a match no longer says how
/// many there are in all, since that count would tell of the ones taken out.
pub(crate) fn keep_within_scopes(
    tx: &mut refhir_database::Transaction,
    catalog: &Catalog,
    scopes: &[String],
    reach: &crate::scopes::Reach,
    filter_matches: bool,
    bundle: &mut Value,
) -> Result<(), FhirError> {
    let Some(entries) = bundle.get_mut("entry").and_then(Value::as_array_mut) else {
        return Ok(());
    };
    let mut kept = Vec::with_capacity(entries.len());
    let mut dropped_match = false;
    for entry in entries.drain(..) {
        let mode = entry.pointer("/search/mode").and_then(Value::as_str);
        // What the server says of the search is no record.
        if mode == Some("outcome") {
            kept.push(entry);
            continue;
        }
        let included = mode == Some("include");
        let type_name = entry
            .pointer("/resource/resourceType")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let id = entry
            .pointer("/resource/id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let entry_reach = if included {
            match crate::scopes::reach(scopes, &type_name, "read") {
                Ok(found) => found,
                Err(_) => continue,
            }
        } else if filter_matches {
            reach.clone()
        } else {
            crate::scopes::Reach::All
        };
        if let crate::scopes::Reach::Matching(queries) = &entry_reach {
            let Ok(model) = catalog.get(&type_name) else {
                continue;
            };
            if !matches_any(tx, catalog, model, &id, queries)? {
                if !included {
                    dropped_match = true;
                }
                continue;
            }
        }
        if let Some(resource) = entry.get("resource") {
            if context_within_scopes(tx, catalog, scopes, resource, "read").is_err() {
                if !included {
                    dropped_match = true;
                }
                continue;
            }
        }
        kept.push(entry);
    }
    *entries = kept;
    if dropped_match {
        if let Some(object) = bundle.as_object_mut() {
            object.remove("total");
        }
    }
    Ok(())
}

fn resource_arg(args: &Value) -> Result<Value, FhirError> {
    args.get("resource")
        .cloned()
        .ok_or_else(|| FhirError::Invalid("resource is required".into()))
}

fn id_arg(args: &Value) -> Result<String, FhirError> {
    args.get("id")
        .and_then(|value| value.as_str())
        .map(|id| id.to_string())
        .ok_or_else(|| FhirError::Invalid("id is required".into()))
}

fn search_args(args: &Value) -> Result<BTreeMap<String, String>, FhirError> {
    let object = args
        .as_object()
        .ok_or_else(|| FhirError::Invalid("search args must be an object".into()))?;
    let mut params = BTreeMap::new();
    for (key, value) in object {
        if CONTROL_ARGS.contains(&key.as_str()) {
            continue;
        }
        match value {
            Value::String(text) => {
                params.insert(key.clone(), text.clone());
            }
            Value::Array(_) if search::is_single_valued_control(key) => {
                return Err(FhirError::Invalid(format!(
                    "search parameter {key} takes one value, not an array"
                )));
            }
            // A JSON object has one value for a name, so a parameter given more than once, which
            // FHIR reads as AND, is an array: `"schedule.actor": ["HealthcareService/h1",
            // "Location/l1"]` is what `schedule.actor=..&schedule.actor=..` says in a URL.
            Value::Array(items) if !items.is_empty() => {
                for item in items {
                    let Some(text) = item.as_str() else {
                        return Err(FhirError::Invalid(format!(
                            "search parameter {key} must be a string or an array of strings"
                        )));
                    };
                    search::add_param(&mut params, key.clone(), text.to_string());
                }
            }
            _ => {
                return Err(FhirError::Invalid(format!(
                    "search parameter {key} must be a string or a non-empty array of strings"
                )));
            }
        }
    }
    limit_to_caller(&mut params, args)?;
    Ok(params)
}

/// How the request asked a search to treat a value it cannot read. Only the server puts
/// `_handling` in the arguments of a search, so this is not a client's say beyond the header.
fn handling_arg(args: &Value) -> search::Handling {
    match args.get(search::HANDLING).and_then(Value::as_str) {
        Some("lenient") => search::Handling::Lenient,
        _ => search::Handling::Strict,
    }
}

/// A search that names no `_count` gets the page size the server asked for (`_defaultCount`), if
/// it did. Only the server puts that argument in a search, so this is its word, not a client's.
/// The REST handlers say it (`ask_for_default_page` in the server crate); this is where it applies.
/// The most matches one page of a search or history holds, whatever `_count` asks for. A larger
/// `_count` gets this many and a `next` link, as FHIR lets a server do (search.html#count), so
/// one request cannot make the server build a response of every resource at once.
pub const MAX_PAGE: usize = 1000;

/// About the most `Binary` content one page reads from the object store.
const PAGE_CONTENT_BYTES: u64 = 32 * 1024 * 1024;

fn cap_page(params: &mut BTreeMap<String, String>) {
    if let Some(count) = params.get_mut("_count") {
        if count.parse::<usize>().is_ok_and(|asked| asked > MAX_PAGE) {
            *count = MAX_PAGE.to_string();
        }
    }
}

fn page_by_default(params: &mut BTreeMap<String, String>, args: &Value) -> Result<(), FhirError> {
    let Some(size) = args.get(search::DEFAULT_COUNT) else {
        return Ok(());
    };
    // `_summary=count` returns no matches, so there is no page to size.
    if params.get("_summary").map(String::as_str) == Some("count") {
        return Ok(());
    }
    let size = size
        .as_str()
        .and_then(|text| text.parse::<usize>().ok())
        .ok_or_else(|| FhirError::Invalid(format!("{} must be a number", search::DEFAULT_COUNT)))?;
    if size > 0 {
        params
            .entry("_count".to_string())
            .or_insert_with(|| size.to_string());
    }
    Ok(())
}

/// Put the server's limit on the caller, if it set one, on the parameters of a search that was
/// built from a request. Whatever the request had under that name is replaced, never kept: it is
/// not the client's to set.
pub(crate) fn limit_to_caller(
    params: &mut BTreeMap<String, String>,
    controls: &Value,
) -> Result<(), FhirError> {
    params.remove(search::PATIENT_COMPARTMENT);
    match controls.get(search::PATIENT_COMPARTMENT) {
        None => Ok(()),
        Some(Value::String(compartment)) => {
            params.insert(search::PATIENT_COMPARTMENT.into(), compartment.clone());
            Ok(())
        }
        Some(_) => Err(FhirError::Invalid(format!(
            "{} must be a string",
            search::PATIENT_COMPARTMENT
        ))),
    }
}

fn profile_arg(args: &Value) -> Vec<String> {
    let mut profiles = Vec::new();
    if let Some(profile) = args.get("profile").and_then(|value| value.as_str()) {
        profiles.push(profile.to_string());
    }
    if let Some(items) = args.get("profile").and_then(|value| value.as_array()) {
        for item in items {
            if let Some(profile) = item.as_str() {
                profiles.push(profile.to_string());
            }
        }
    }
    profiles
}

fn validation_with_profile(
    tx: &mut refhir_database::Transaction,
    catalog: &Catalog,
    resource: &Value,
    profiles: &[String],
) -> Value {
    let host = TxHost::new(tx, catalog);
    validate(resource, profiles, catalog.schema(), catalog.terms(), &host).operation_outcome()
}

/// Add `issues` to an OperationOutcome, in place of its lone "validation succeeded".
fn merge_issues(outcome: &mut Value, issues: Vec<Value>) {
    if issues.is_empty() {
        return;
    }
    let Some(list) = outcome.get_mut("issue").and_then(Value::as_array_mut) else {
        outcome["issue"] = Value::Array(issues);
        return;
    };
    list.retain(|issue| {
        issue.get("diagnostics").and_then(Value::as_str) != Some("validation succeeded")
    });
    list.extend(issues);
}

/// A history's `_since`: a moment (`2026-01-01T00:00:00Z`, as FHIR has it), or, as the server's
/// own clients give it, a version id, which is all digits.
fn since_arg(args: &Value) -> Result<Option<history::Since>, FhirError> {
    let Some(text) = args.get("_since").and_then(|value| value.as_str()) else {
        return Ok(None);
    };
    let refused = || {
        FhirError::Invalid(
            "invalid _since: use a date and time such as 2026-01-01T00:00:00Z, or a version id"
                .into(),
        )
    };
    if !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Timestamp::from_version_id(text)
            .map(|ts| Some(history::Since::Version(ts)))
            .map_err(|_| refused());
    }
    crate::instant::parse(text)
        .map(|ms| Some(history::Since::Instant(ms)))
        .ok_or_else(refused)
}

fn optional_usize(args: &Value, name: &str) -> Result<Option<usize>, FhirError> {
    match args.get(name).and_then(|value| value.as_str()) {
        None => Ok(None),
        Some(text) => text
            .parse()
            .map(Some)
            .map_err(|_| FhirError::Invalid(format!("{name} must be an integer"))),
    }
}
