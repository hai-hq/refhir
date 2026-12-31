use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use refhir_database::Transaction;
use refhir_types::{valid_id, Timestamp};
use serde_json::{json, Value};

use crate::catalog::Catalog;
use crate::error::{outcome_code, FhirError};
use crate::ops;

/// One FHIR transaction Bundle is one engine transaction: one begin timestamp, one commit.
///
/// What comes of it does not depend on the order its entries are listed in: they are processed in
/// the order R4 gives (see [`apply_order`]). The response entries stay in request order.
pub fn transaction(
    tx: &mut Transaction,
    catalog: &Catalog,
    bundle: &Value,
    args: &Value,
) -> Result<Value, FhirError> {
    if bundle.get("resourceType").and_then(|value| value.as_str()) != Some("Bundle") {
        return Err(FhirError::Invalid("resourceType Bundle is required".into()));
    }
    if bundle.get("type").and_then(|value| value.as_str()) != Some("transaction") {
        return Err(FhirError::Invalid("Bundle.type must be transaction".into()));
    }
    process(tx, catalog, bundle, args, Repeats::Refused)
}

/// Whether two entries may write one resource.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Repeats {
    /// R4's rule for a transaction: when the resources that its entries write overlap, it fails.
    Refused,
    /// For what is not one client's transaction but several Bundles stored as one, which may each
    /// bring the same Patient. The one listed last is what is stored.
    Allowed,
}

/// Processes the entries of `bundle` as those of a transaction.
pub(crate) fn process(
    tx: &mut Transaction,
    catalog: &Catalog,
    bundle: &Value,
    args: &Value,
    repeats: Repeats,
) -> Result<Value, FhirError> {
    let mut entries = bundle
        .get("entry")
        .and_then(|value| value.as_array())
        .cloned()
        .unwrap_or_default();
    assign_ids(&mut entries);
    let mut writers = Writers::new(repeats);
    for (index, entry) in entries.iter().enumerate() {
        if let Some(resource) = written_resource(entry) {
            writers.add(resource, index)?;
        }
    }
    let mut resolved = HashMap::new();
    let later = resolve_settled_references(tx, catalog, args, &mut resolved, &mut entries)?;
    let references: Vec<Vec<(String, String)>> = entries
        .iter()
        .map(|entry| referenced_resources(catalog, entry))
        .collect();
    prefetch(tx, catalog, &entries, &references)?;
    hold_to_patient(tx, catalog, args, &entries, &writers)?;
    let mut response_entries = vec![Value::Null; entries.len()];
    // What was stored before all that it refers to was, and the resources that conditional entries
    // found in place of those they would have made.
    let mut unsettled = Vec::new();
    let mut moved = BTreeMap::new();
    for (index, refers_ahead) in write_order(&entries, &writers, &references) {
        let checks = match refers_ahead || later[index] {
            true => ops::Checks::Later,
            false => ops::Checks::Now,
        };
        let (response, written) = apply_entry(tx, catalog, args, &entries[index], checks)
            .map_err(|err| annotate(index, err))?;
        if let Some(resource) = written {
            if checks == ops::Checks::Later {
                unsettled.push((index, resource.clone()));
            }
            writers.add(resource, index)?;
        }
        // A conditional entry that matched an existing resource did not create the id it was
        // given up front; what refers to it must now refer to the one it matched.
        if let Some(matched) = matched_instead(&entries[index], &response) {
            for entry in entries.iter_mut() {
                replace_urns(entry, &matched);
            }
            moved.extend(matched);
        }
        response_entries[index] = response;
    }
    settle(
        tx,
        catalog,
        args,
        &mut resolved,
        &moved,
        &unsettled,
        &mut response_entries,
    )?;
    // The reads answer what the transaction leaves.
    for (index, entry) in entries.iter().enumerate().filter(|(_, entry)| reads(entry)) {
        let (response, _) = apply_entry(tx, catalog, args, entry, ops::Checks::Now)
            .map_err(|err| annotate(index, err))?;
        response_entries[index] = response;
    }
    Ok(json!({
        "resourceType": "Bundle",
        "type": "transaction-response",
        "entry": response_entries
    }))
}

/// The entry that writes or deletes each resource, by type and id.
struct Writers {
    entries: HashMap<(String, String), usize>,
    repeats: Repeats,
}

impl Writers {
    fn new(repeats: Repeats) -> Self {
        Self {
            entries: HashMap::new(),
            repeats,
        }
    }

    /// Notes that the entry at `index` writes `resource`. What a URL names is known before anything
    /// is applied, and what a conditional update or delete finds when it has.
    fn add(&mut self, resource: (String, String), index: usize) -> Result<(), FhirError> {
        match self.entries.entry(resource) {
            Entry::Vacant(free) => {
                free.insert(index);
                Ok(())
            }
            Entry::Occupied(taken) if *taken.get() != index && self.repeats == Repeats::Refused => {
                let (type_name, id) = taken.key();
                let (first, second) = (index.min(*taken.get()), index.max(*taken.get()));
                Err(annotate(
                    second,
                    FhirError::Invalid(format!(
                        "{type_name}/{id} is what entry {first} writes or deletes too, and a \
                         transaction may do that to a resource once"
                    )),
                ))
            }
            Entry::Occupied(_) => Ok(()),
        }
    }
}

/// Finishes the resources that were stored before all that they refer to was: `unsettled` holds the
/// entry that wrote each, with its type and id. Their conditional references are resolved, they are
/// checked, and their search keys are worked out, as those can depend on what they refer to.
///
/// `moved` holds the addresses that no resource has, as a conditional entry found another. The
/// answers in `responses` get the resources as they are stored.
fn settle(
    tx: &mut Transaction,
    catalog: &Catalog,
    args: &Value,
    resolved: &mut HashMap<String, String>,
    moved: &BTreeMap<String, String>,
    unsettled: &[(usize, (String, String))],
    responses: &mut [Value],
) -> Result<(), FhirError> {
    // All the searches run before any resource changes, so that none depends on which is first.
    let mut resources = Vec::with_capacity(unsettled.len());
    for (index, (type_name, id)) in unsettled {
        let model = catalog.get(type_name)?;
        let mut resource = ops::read(tx, model, id)?;
        replace_urns(&mut resource, moved);
        resolve_in(tx, catalog, args, resolved, &mut resource)
            .map_err(|err| annotate(*index, err))?;
        resources.push((*index, model, resource));
    }
    for (_, model, resource) in &resources {
        ops::store_again(tx, catalog, model, resource.clone(), ops::Checks::Later)?;
    }
    let scopes = crate::scopes::caller_scopes(args);
    let mut settled = HashMap::new();
    for (index, model, resource) in resources {
        let stored = (|| {
            if let Some(scopes) = &scopes {
                crate::run::context_within_scopes(tx, catalog, scopes, &resource, "update")?;
            }
            let resource = crate::sdc::prepare_store(tx, catalog, args, resource)?;
            let stored = ops::store_again(tx, catalog, model, resource, ops::Checks::Now)?;
            answer_in_patient(tx, catalog, args, &stored, ops::Checks::Now)?;
            Ok(stored)
        })()
        .map_err(|err| annotate(index, err))?;
        settled.insert(address(&stored), stored);
    }
    for response in responses {
        if let Some(resource) = response.get_mut("resource") {
            if let Some(stored) = settled.get(&address(resource)) {
                *resource = stored.clone();
            }
        }
    }
    Ok(())
}

/// The type and the id in `resource` itself.
fn address(resource: &Value) -> (String, String) {
    let text = |name: &str| resource[name].as_str().unwrap_or_default().to_string();
    (text("resourceType"), text("id"))
}

/// R4 resolves the conditional references (`Practitioner?identifier=...`) of a transaction after it
/// has processed the entries, so their searches see what the transaction leaves: what it created or
/// changed, and not what it deleted. A search that finds nothing, or more than one resource, fails
/// the transaction.
///
/// Where no entry writes a type that the search reads, it finds the same at any time, and it runs
/// here. This says of each entry whether it has other conditional references, which [`settle`]
/// resolves. It says so of a PATCH too: what that stores is not known before it is applied.
fn resolve_settled_references(
    tx: &mut Transaction,
    catalog: &Catalog,
    args: &Value,
    resolved: &mut HashMap<String, String>,
    entries: &mut [Value],
) -> Result<Vec<bool>, FhirError> {
    let written: BTreeSet<String> = entries.iter().filter_map(written_type).collect();
    // Many entries name the same few resources.
    let mut known = HashMap::new();
    let mut later = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter_mut().enumerate() {
        let waits = request_method(entry) == Some("PATCH")
            || stored_resource(entry)
                .is_some_and(|resource| searches_any(catalog, &written, &mut known, resource));
        if !waits && stored_resource(entry).is_some() {
            resolve_in(tx, catalog, args, resolved, &mut entry["resource"])
                .map_err(|err| annotate(index, err))?;
        }
        later.push(waits);
    }
    Ok(later)
}

/// Whether a conditional reference in `value` searches one of the types in `written`, at any link
/// of a chain or behind a `_has` too. `known` holds the answer for each reference seen.
fn searches_any(
    catalog: &Catalog,
    written: &BTreeSet<String>,
    known: &mut HashMap<String, bool>,
    value: &Value,
) -> bool {
    match value {
        Value::Array(items) => items
            .iter()
            .any(|item| searches_any(catalog, written, known, item)),
        Value::Object(map) => map.iter().any(|(key, item)| {
            let Value::String(text) = item else {
                return searches_any(catalog, written, known, item);
            };
            let Some((type_name, query)) = conditional_reference(key, text) else {
                return false;
            };
            *known.entry(text.clone()).or_insert_with(|| {
                // A search that cannot be run is refused when it is.
                let read = catalog.get(type_name).and_then(|model| {
                    let params = crate::patch::parse_query(query);
                    crate::search::reached_types(catalog, model, &params)
                });
                written.contains(type_name)
                    || read.is_ok_and(|read| read.iter().any(|name| written.contains(name)))
            })
        }),
        _ => false,
    }
}

/// Points every conditional reference in `value` at the one resource its search finds, among what
/// is stored and what the transaction has written so far. `resolved` holds what each search found:
/// many entries name the same few resources, so each runs once.
///
/// A reference tells the caller whether something matches, so it needs what the search itself
/// would: a scope that reaches all of the type. A caller limited to one patient, or to the
/// de-identified view, is refused, as it is for the other conditional requests of a transaction.
fn resolve_in(
    tx: &mut Transaction,
    catalog: &Catalog,
    args: &Value,
    resolved: &mut HashMap<String, String>,
    value: &mut Value,
) -> Result<(), FhirError> {
    match value {
        Value::Array(items) => {
            for item in items {
                resolve_in(tx, catalog, args, resolved, item)?;
            }
        }
        Value::Object(map) => {
            for (key, item) in map.iter_mut() {
                let Value::String(text) = item else {
                    resolve_in(tx, catalog, args, resolved, item)?;
                    continue;
                };
                let Some((type_name, query)) = conditional_reference(key, text) else {
                    continue;
                };
                let found = match resolved.get(text.as_str()) {
                    Some(found) => found.clone(),
                    None => {
                        let found = find_referenced(tx, catalog, args, type_name, query)?;
                        resolved.insert(text.clone(), found.clone());
                        found
                    }
                };
                *text = found;
            }
        }
        _ => {}
    }
    Ok(())
}

/// The type and the search of `text`, when it is the `reference` of a Reference and a relative
/// search URI rather than the address of a resource.
fn conditional_reference<'a>(key: &str, text: &'a str) -> Option<(&'a str, &'a str)> {
    if key != "reference" {
        return None;
    }
    let (type_name, query) = text.split_once('?')?;
    let named =
        !type_name.is_empty() && type_name.chars().all(|letter| letter.is_ascii_alphabetic());
    named.then_some((type_name, query))
}

fn find_referenced(
    tx: &mut Transaction,
    catalog: &Catalog,
    args: &Value,
    type_name: &str,
    query: &str,
) -> Result<String, FhirError> {
    let limited = [
        crate::search::PATIENT_COMPARTMENT,
        crate::deidentify::DEIDENTIFY,
    ];
    if limited.iter().any(|name| args.get(name).is_some()) {
        return Err(FhirError::Forbidden(
            "a conditional reference searches the whole server, which this token may not do".into(),
        ));
    }
    let scopes = crate::scopes::caller_scopes(args);
    if let Some(scopes) = &scopes {
        let reach = crate::scopes::reach(scopes, type_name, "search")?;
        if type_name == "Binary" || reach != crate::scopes::Reach::All {
            return Err(FhirError::Forbidden(format!(
                "a conditional reference needs a scope that may search every {type_name}"
            )));
        }
    }
    if query.trim().is_empty() {
        return Err(FhirError::Invalid(format!(
            "the conditional reference {type_name}? names no search parameter"
        )));
    }
    let model = catalog.get(type_name)?;
    if let Some(scopes) = &scopes {
        let params = crate::patch::parse_query(query);
        crate::search::linked_within_scopes(catalog, model, &params, scopes)?;
    }
    let found = ops::search_ids(tx, catalog, model, query)?;
    match found.as_slice() {
        [id] => Ok(format!("{type_name}/{id}")),
        _ => Err(FhirError::Precondition(format!(
            "the conditional reference {type_name}?{query} matched {} resources, and it must \
             match one",
            found.len()
        ))),
    }
}

/// Reads every resource the entries write or name by id, in one request to storage, as each entry
/// will read it: whether the id a PUT names is in use, whether a reference resolves. A bundle of a
/// thousand entries otherwise made a round trip or two to storage for each before its commit. What
/// the entries go on to read is recorded as they read it, as before.
fn prefetch(
    tx: &mut Transaction,
    catalog: &Catalog,
    entries: &[Value],
    references: &[Vec<(String, String)>],
) -> Result<(), FhirError> {
    let named = entries
        .iter()
        .filter_map(written_resource)
        .chain(references.iter().flatten().cloned());
    let mut ids = Vec::new();
    for (type_name, id) in named {
        // An entry of a type the server does not know fails when it is applied.
        if let Ok(model) = catalog.get(&type_name) {
            ids.push((model.tablet(), id));
        }
    }
    tx.prefetch(&ids)?;
    Ok(())
}

/// Refuses the transaction of a caller limited to one patient when an entry names, by its id, a
/// resource that is not that patient's. The server judges this too before it runs the transaction,
/// but in an earlier snapshot: a resource moved to another patient since then is caught only here,
/// where it is read in the snapshot the entries run in.
///
/// Every entry is judged before any is applied. A Binary is the patient's while the resource that
/// its `securityContext` names is, and one transaction may delete both.
///
/// An id with nothing under it is refused as another patient's resource is, in the words the server
/// uses and with no entry number, so that the answer does not say which of the two it was. Left to
/// the entry are an id that another entry writes, and one that a PUT may create: that it succeeds
/// says the id was free, which nothing here can hide.
fn hold_to_patient(
    tx: &mut Transaction,
    catalog: &Catalog,
    args: &Value,
    entries: &[Value],
    writers: &Writers,
) -> Result<(), FhirError> {
    let Some(patient) = crate::run::caller_patient(args, None)? else {
        return Ok(());
    };
    for entry in entries {
        let (Some(method), Some(url)) = (request_method(entry), request_url(entry)) else {
            continue;
        };
        // A search is held to the patient as it runs.
        if url.contains('?') {
            continue;
        }
        // A read of one version is judged on that version, when it is read. Any other URL that
        // `parse_url` does not take is refused when its entry is applied.
        let Ok((type_name, Some(id))) = parse_url(url) else {
            continue;
        };
        let Ok(model) = catalog.get(&type_name) else {
            continue;
        };
        match ops::read(tx, model, &id) {
            Ok(stored) => crate::run::require_in_patient(tx, catalog, &stored, patient)?,
            Err(FhirError::NotFound(_) | FhirError::Gone(_)) => {
                let may_be_written = match answered_as(method) {
                    "PUT" => catalog.update_create(),
                    "GET" => writers.entries.contains_key(&(type_name, id)),
                    _ => false,
                };
                if !may_be_written {
                    return Err(crate::run::outside_patient());
                }
            }
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Refuses the transaction of a caller limited to one patient when what an entry stored, or found in
/// place of it, is not that patient's. It is judged as it is stored, with the id the server gave it
/// and the references to other entries resolved: the body may name the patient's own id, which a
/// create does not keep. With [`ops::Checks::Later`] it is not yet what will be stored, and what it
/// refers to may not be there: [`settle`] judges it.
fn answer_in_patient(
    tx: &mut Transaction,
    catalog: &Catalog,
    args: &Value,
    resource: &Value,
    checks: ops::Checks,
) -> Result<(), FhirError> {
    if checks == ops::Checks::Later {
        return Ok(());
    }
    match crate::run::caller_patient(args, None)? {
        Some(patient) => crate::run::require_in_patient(tx, catalog, resource, patient),
        None => Ok(()),
    }
}

/// Where R4 has a transaction process an entry that writes (http.html#trules): deletes, then
/// creates, then updates and patches.
///
/// Of one method, an entry whose search says what it writes is on its own side of those whose URL
/// does, so that what it finds does not depend on which is listed first. A conditional delete comes
/// before the plain ones, as it would otherwise take the one match they leave of several. A
/// conditional create or update comes after them, and finds what they wrote.
fn step(entry: &Value) -> u8 {
    let by_search = request_url(entry).is_some_and(|url| url.contains('?'))
        || entry
            .pointer("/request/ifNoneExist")
            .is_some_and(|query| !query.is_null());
    match (request_method(entry), by_search) {
        (Some("DELETE"), true) => 0,
        (Some("DELETE"), false) => 1,
        (Some("POST"), false) => 2,
        (Some("POST"), true) => 3,
        (_, false) => 4,
        (_, true) => 5,
    }
}

/// Whether an entry reads: R4 processes those after all that write.
fn reads(entry: &Value) -> bool {
    matches!(request_method(entry), Some("GET" | "HEAD"))
}

/// The order in which the entries that write are applied: that of their [`step`], and in one step
/// the order they are listed in. But a resource is written before the entries that refer to it,
/// whatever their methods. `references` holds what each entry refers to, as `referenced_resources`
/// reads it.
///
/// Entries may refer to one another in a circle, or to themselves. Where only those are left, the
/// first of them goes ahead, and this says of it that it refers to what is not written yet.
fn write_order(
    entries: &[Value],
    writers: &Writers,
    references: &[Vec<(String, String)>],
) -> Vec<(usize, bool)> {
    // How many references each entry has to what is not written yet, and which entries those that
    // each writes are in.
    let mut waiting = vec![0usize; entries.len()];
    let mut referrers: Vec<Vec<usize>> = vec![Vec::new(); entries.len()];
    let writes = || (0..entries.len()).filter(|&index| !reads(&entries[index]));
    for index in writes() {
        for dependency in &references[index] {
            if let Some(&writer) = writers.entries.get(dependency) {
                referrers[writer].push(index);
                waiting[index] += 1;
            }
        }
    }
    let place = |index: usize, waiting: usize| (waiting > 0, step(&entries[index]), index);
    let mut queue: BTreeSet<_> = writes().map(|index| place(index, waiting[index])).collect();
    let mut order = Vec::with_capacity(entries.len());
    while let Some((refers_ahead, _, index)) = queue.pop_first() {
        order.push((index, refers_ahead));
        for &referrer in &referrers[index] {
            waiting[referrer] -= 1;
            if waiting[referrer] == 0 && queue.remove(&place(referrer, 1)) {
                queue.insert(place(referrer, 0));
            }
        }
    }
    order
}

/// The type an entry writes or deletes a resource of.
fn written_type(entry: &Value) -> Option<String> {
    if !matches!(request_method(entry)?, "POST" | "PUT" | "PATCH" | "DELETE") {
        return None;
    }
    let (type_name, _) = parse_url(request_url(entry)?.split('?').next()?).ok()?;
    Some(type_name)
}

/// The resource that `entry` asks to be stored. The body of a read or a delete means nothing, and
/// that of a PATCH is what to change.
fn stored_resource(entry: &Value) -> Option<&Value> {
    if matches!(
        request_method(entry),
        Some("GET" | "HEAD" | "DELETE" | "PATCH")
    ) {
        return None;
    }
    entry.get("resource")
}

/// The resource an entry writes or deletes, when its URL names it or it was assigned an id.
fn written_resource(entry: &Value) -> Option<(String, String)> {
    let type_name = written_type(entry)?;
    let (_, id) = parse_url(request_url(entry)?.split('?').next()?).ok()?;
    if let Some(id) = id {
        return Some((type_name, id));
    }
    // A create has no id of its own: the one the server assigned is what others refer to.
    let id = entry.get(ASSIGNED).and_then(|value| value.as_str())?;
    Some((type_name, id.to_string()))
}

fn referenced_resources(catalog: &Catalog, entry: &Value) -> Vec<(String, String)> {
    let mut keys = Vec::new();
    if reads(entry) {
        if let Some(url) = request_url(entry) {
            if let Ok((type_name, Some(id))) = parse_url(url) {
                keys.push((type_name, id));
            }
        }
        return keys;
    }
    let Some(resource) = stored_resource(entry) else {
        return keys;
    };
    let contained = resource.get("contained").and_then(Value::as_array);
    for holder in std::iter::once(resource).chain(contained.into_iter().flatten()) {
        let type_name = holder.get("resourceType").and_then(Value::as_str);
        let Some(model) = type_name.and_then(|name| catalog.get(name).ok()) else {
            continue;
        };
        for element in &model.references {
            // The path may go through repeating elements (`participant.individual`), which is why
            // it is followed rather than read as a single key.
            for reference in ops::reference_strings(holder, &element.path) {
                let Some((target_type, id)) = reference.split_once('/') else {
                    continue;
                };
                if reference.contains("://") || !valid_id(id) {
                    continue;
                }
                keys.push((target_type.to_string(), id.to_string()));
            }
        }
    }
    keys
}

fn request_method(entry: &Value) -> Option<&str> {
    entry
        .pointer("/request/method")
        .and_then(|value| value.as_str())
}

fn request_url(entry: &Value) -> Option<&str> {
    entry
        .pointer("/request/url")
        .and_then(|value| value.as_str())
}

/// An entry of the response, and the type and id of the resource that was written or deleted.
type Applied = (Value, Option<(String, String)>);

/// Applies one entry. With [`ops::Checks::Later`], what it stores is held to nothing yet, as it
/// refers to what is not there: [`settle`] does that.
fn apply_entry(
    tx: &mut Transaction,
    catalog: &Catalog,
    args: &Value,
    entry: &Value,
    checks: ops::Checks,
) -> Result<Applied, FhirError> {
    let request = entry
        .get("request")
        .ok_or_else(|| FhirError::Invalid("entry.request is required".into()))?;
    let method = request
        .get("method")
        .and_then(|value| value.as_str())
        .ok_or_else(|| FhirError::Invalid("entry.request.method is required".into()))?;
    let method = answered_as(method);
    let url = request
        .get("url")
        .and_then(|value| value.as_str())
        .ok_or_else(|| FhirError::Invalid("entry.request.url is required".into()))?;
    if method == "GET" && version_url(url).is_some() {
        // Nothing the other entries write changes a stored version, so this is the read a client
        // would send by itself, run as that one is and held to all that it is held to.
        let (path, mut call) = batch_call(method, url, entry)?;
        as_caller(&mut call, args);
        let resource = crate::run::dispatch(tx, catalog, &path, &call)?;
        let response = json!({
            "response": {"status": "200 OK", "etag": etag_of(&resource)},
            "resource": resource
        });
        return Ok((response, None));
    }
    if let Some(scopes) = crate::scopes::caller_scopes(args) {
        authorize_entry(catalog, &scopes, entry, method, url)?;
        let (path, query) = match url.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (url, None),
        };
        if let Ok((type_name, id)) = parse_url(path) {
            if type_name == "Binary" {
                // The operation the entry stands for; a GET is checked on what it returns.
                let if_none_exist = request.get("ifNoneExist").and_then(Value::as_str);
                let mut call = serde_json::json!({});
                let op = match (method, query) {
                    ("POST", _) => match if_none_exist {
                        Some(found) => {
                            call["ifNoneExist"] = json!(found);
                            "conditional-create"
                        }
                        None => "create",
                    },
                    ("PUT", Some(found)) => {
                        call["query"] = json!(found);
                        "conditional-update"
                    }
                    ("DELETE", Some(found)) => {
                        call["query"] = json!(found);
                        "conditional-delete"
                    }
                    ("PUT", None) => "update",
                    ("PATCH", _) => "patch",
                    ("DELETE", None) => "delete",
                    _ => "read",
                };
                if let Some(id) = id {
                    call["id"] = Value::String(id);
                }
                if let Some(resource) = entry.get("resource") {
                    if checks == ops::Checks::Now {
                        call["resource"] = resource.clone();
                    }
                }
                let model = catalog.get("Binary")?;
                crate::run::binary_within_scopes(tx, catalog, model, &scopes, op, &call)?;
            }
        }
    }
    if let Some((path, query)) = url.split_once('?') {
        return conditional_entry(tx, catalog, args, entry, method, path, query, checks);
    }
    let (type_name, id) = parse_url(url)?;
    let model = catalog.get(&type_name)?;
    match method {
        "POST" => {
            if id.is_some() {
                return Err(FhirError::Invalid(
                    "POST url names a type, not an id: the server assigns the id".into(),
                ));
            }
            let assigned = entry.get(ASSIGNED).and_then(|value| value.as_str());
            if let Some(query) = if_none_exist(request)? {
                let resource = entry.get("resource").cloned().unwrap_or(Value::Null);
                let resource = with_assigned_id(resource, assigned);
                let resource = prepare(tx, catalog, args, resource, checks)?;
                // `authorize_entry` let the entry through, so its scopes reach all of the type.
                let limits = crate::run::caller_limits(args, &crate::scopes::Reach::All);
                let (created, status) = ops::conditional_create_with(
                    tx,
                    catalog,
                    model,
                    resource,
                    query,
                    ops::IdPolicy::Keep,
                    &limits,
                    checks,
                )?;
                // `settle` does not see one that was found.
                let judged = match status {
                    201 => checks,
                    _ => ops::Checks::Now,
                };
                answer_in_patient(tx, catalog, args, &created, judged)?;
                let code = if status == 201 {
                    "201 Created"
                } else {
                    "200 OK"
                };
                let id = created["id"].as_str().unwrap_or("").to_string();
                // One that was found is at the version it is stored at, and not at that of this
                // commit, unless this transaction wrote it.
                let version = match status {
                    201 => None,
                    _ => ops::read_at(tx, model, &id)?.1,
                }
                .unwrap_or(Timestamp::ZERO);
                let response = json!({
                    "response": {
                        "status": code,
                        "location": format!("{}/{id}/_history/{version}", model.name),
                        "etag": format!("W/\"{version}\"")
                    },
                    "resource": created
                });
                return Ok((response, (status == 201).then_some((type_name, id))));
            }
            let resource = entry
                .get("resource")
                .cloned()
                .ok_or_else(|| FhirError::Invalid("POST entry requires a resource".into()))?;
            // Whatever id the client put in the resource is not the id it gets.
            let resource = with_assigned_id(resource, assigned);
            let resource = prepare(tx, catalog, args, resource, checks)?;
            let keep = ops::IdPolicy::Keep;
            let created = ops::create_with(tx, catalog, model, resource, keep, checks)?;
            answer_in_patient(tx, catalog, args, &created, checks)?;
            let id = created["id"].as_str().unwrap_or("").to_string();
            let response = json!({
                "response": {
                    "status": "201 Created",
                    "location": format!("{}/{id}/_history/0", model.name),
                    "etag": UNCOMMITTED
                },
                "resource": created
            });
            Ok((response, Some((type_name, id))))
        }
        "PUT" => {
            let id = id.ok_or_else(|| FhirError::Invalid("PUT url requires an id".into()))?;
            let resource = entry
                .get("resource")
                .cloned()
                .ok_or_else(|| FhirError::Invalid("PUT entry requires a resource".into()))?;
            let resource = prepare(tx, catalog, args, resource, checks)?;
            let when = ops::Preconditions::of(request)?;
            let (updated, status) =
                ops::update_with(tx, catalog, model, &id, resource, &when, checks)?;
            answer_in_patient(tx, catalog, args, &updated, checks)?;
            let response = json!({
                "response": {
                    "status": if status == 201 { "201 Created" } else { "200 OK" },
                    "location": format!("{}/{id}/_history/0", model.name),
                    "etag": UNCOMMITTED
                },
                "resource": updated
            });
            Ok((response, Some((type_name, id))))
        }
        // `settle` holds what this stores to all that the same request by itself is held to.
        "PATCH" => {
            let id = id.ok_or_else(|| FhirError::Invalid("PATCH url requires an id".into()))?;
            let patch = entry
                .get("resource")
                .ok_or_else(|| FhirError::Invalid("PATCH entry requires a resource".into()))?;
            let scopes = crate::scopes::caller_scopes(args);
            let patient = crate::run::caller_patient(args, scopes.as_deref())?;
            let resource = crate::run::patched(tx, catalog, model, &id, patch, patient)?;
            if let Some(patient) = patient {
                crate::run::require_in_patient(tx, catalog, &resource, patient)?;
            }
            let when = ops::Preconditions::of(request)?;
            let later = ops::Checks::Later;
            let (updated, _) = ops::update_with(tx, catalog, model, &id, resource, &when, later)?;
            let response = json!({
                "response": {
                    "status": "200 OK",
                    "location": format!("{}/{id}/_history/0", model.name),
                    "etag": UNCOMMITTED
                },
                "resource": updated
            });
            Ok((response, Some((type_name, id))))
        }
        "DELETE" => {
            let id = id.ok_or_else(|| FhirError::Invalid("DELETE url requires an id".into()))?;
            ops::delete(tx, catalog, model, &id, &ops::Preconditions::of(request)?)?;
            Ok((deleted(), Some((type_name, id))))
        }
        "GET" => {
            let id = id.ok_or_else(|| FhirError::Invalid("GET url requires an id".into()))?;
            catalog.deny_response_read(&model.name)?;
            let (resource, version) = ops::read_at(tx, model, &id)?;
            crate::run::context_readable(tx, catalog, args, &resource)?;
            // What this transaction wrote gets its version when it commits (see `finalize`).
            let version = version.unwrap_or(Timestamp::ZERO);
            let response = json!({
                "response": {
                    "status": "200 OK",
                    "etag": format!("W/\"{version}\"")
                },
                "resource": resource
            });
            Ok((response, None))
        }
        other => Err(FhirError::Unsupported(format!(
            "bundle method {other} is not supported"
        ))),
    }
}

/// The method that says what an entry does. A HEAD is answered as the GET is (R4 http.html#head),
/// and what serves the Bundle leaves out the body, as it does for a HEAD request by itself: it has
/// first to record whose resource was read (see [`head_entries`]).
fn answered_as(method: &str) -> &str {
    match method {
        "HEAD" => "GET",
        other => other,
    }
}

/// The entries of the Bundle that the operation at `path` takes in `args` which are a HEAD, by
/// index. [`drop_bodies`] takes them out of the answer.
pub fn head_entries(path: &str, args: &Value) -> Vec<usize> {
    if !matches!(path, "Bundle/transaction" | "Bundle/batch") {
        return Vec::new();
    }
    let bundle = args.get("resource").unwrap_or(args);
    let entries = bundle.get("entry").and_then(Value::as_array);
    let entries = entries.into_iter().flatten().enumerate();
    entries
        .filter(|(_, entry)| request_method(entry) == Some("HEAD"))
        .map(|(index, _)| index)
        .collect()
}

/// Takes the resources out of the `entries` of a response Bundle, and leaves the status and etag.
pub fn drop_bodies(response: &mut Value, entries: &[usize]) {
    for &index in entries {
        let entry = response.pointer_mut(&format!("/entry/{index}"));
        if let Some(entry) = entry.and_then(Value::as_object_mut) {
            entry.remove("resource");
        }
    }
}

/// What an entry stores of `resource`, when it can be judged (see [`crate::sdc::prepare_store`]).
fn prepare(
    tx: &mut Transaction,
    catalog: &Catalog,
    args: &Value,
    resource: Value,
    checks: ops::Checks,
) -> Result<Value, FhirError> {
    match checks {
        ops::Checks::Now => crate::sdc::prepare_store(tx, catalog, args, resource),
        ops::Checks::Later => Ok(resource),
    }
}

/// The entry of the response for a resource that was deleted.
fn deleted() -> Value {
    json!({"response": {"status": "204 No Content"}})
}

/// Refuse a transaction entry the caller's scopes do not allow. The type is the one the URL
/// names, which is what the entry acts on; a scope limited by a search does not let an entry
/// through, since an entry is not checked against one.
fn authorize_entry(
    catalog: &Catalog,
    scopes: &[String],
    entry: &Value,
    method: &str,
    url: &str,
) -> Result<(), FhirError> {
    let (path, query) = match url.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (url, None),
    };
    let (type_name, id) = parse_url(path)?;
    let if_none_exist = entry
        .pointer("/request/ifNoneExist")
        .and_then(|value| value.as_str())
        .filter(|query| !query.trim().is_empty());
    for interaction in crate::scopes::entry_interactions(
        method,
        query,
        if_none_exist.is_some(),
        id.is_some(),
        catalog.update_create(),
    ) {
        if crate::scopes::reach(scopes, &type_name, interaction)? != crate::scopes::Reach::All {
            return Err(FhirError::Forbidden(format!(
                "scope allows {interaction} of only some {type_name} resources, which a \
                 transaction entry is not checked against"
            )));
        }
    }
    // What the entry searches by can read other types.
    if let Ok(model) = catalog.get(&type_name) {
        for query in [query, if_none_exist].into_iter().flatten() {
            let params = crate::patch::parse_query(query);
            crate::search::linked_within_scopes(catalog, model, &params, scopes)?;
        }
    }
    Ok(())
}

/// The `ifNoneExist` of a Bundle entry's `request`. One that is not a string is refused, not left
/// out: without it, the entry would create a second of what the client asked to have once.
fn if_none_exist(request: &Value) -> Result<Option<&str>, FhirError> {
    match request.get("ifNoneExist") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(query)) => Ok(Some(query)),
        Some(_) => Err(FhirError::Invalid(
            "invalid ifNoneExist: it is a search, such as identifier=http://example.org|1".into(),
        )),
    }
}

/// The type, the id and the version that `Type/id/_history/version` names, for a `GET` entry that
/// reads one version (FHIR R4 http.html#vread). `None` for any other URL. A query is left aside, as
/// it is when the read is sent by itself.
///
/// Only a read may name a version. A write is left to [`parse_url`], which refuses the URL.
pub fn version_url(url: &str) -> Option<(&str, &str, &str)> {
    let path = url.split_once('?').map_or(url, |(path, _)| path);
    let mut parts = path.trim_start_matches('/').split('/');
    let (type_name, id) = (parts.next()?, parts.next()?);
    let (history, version) = (parts.next()?, parts.next()?);
    let named = history == "_history"
        && !type_name.is_empty()
        && valid_id(id)
        && !version.is_empty()
        && parts.next().is_none();
    named.then_some((type_name, id, version))
}

fn parse_url(url: &str) -> Result<(String, Option<String>), FhirError> {
    let url = url.trim_start_matches('/');
    let mut parts = url.split('/');
    let type_name = parts
        .next()
        .filter(|part| !part.is_empty())
        .ok_or_else(|| FhirError::Invalid(format!("bad request url {url}")))?
        .to_string();
    let id = match parts.next() {
        Some(id) if !id.is_empty() => {
            if !valid_id(id) {
                return Err(FhirError::Invalid(format!("invalid id {id}")));
            }
            Some(id.to_string())
        }
        Some(_) => {
            return Err(FhirError::Invalid(format!("bad request url {url}")));
        }
        None => None,
    };
    if parts.next().is_some() {
        return Err(FhirError::Unsupported(format!(
            "unsupported request url {url}"
        )));
    }
    Ok((type_name, id))
}

#[allow(clippy::too_many_arguments)]
fn conditional_entry(
    tx: &mut Transaction,
    catalog: &Catalog,
    args: &Value,
    entry: &Value,
    method: &str,
    path: &str,
    query: &str,
    checks: ops::Checks,
) -> Result<Applied, FhirError> {
    let (type_name, _) = parse_url(path)?;
    let model = catalog.get(&type_name)?;
    let resource = entry.get("resource").cloned().unwrap_or(Value::Null);
    match method {
        "POST" | "PUT" => {
            let when = ops::Preconditions::by_search(&entry["request"])?;
            let assigned = entry.get(ASSIGNED).and_then(|value| value.as_str());
            let resource = prepare(tx, catalog, args, resource, checks)?;
            let (updated, status) = ops::conditional_update_with(
                tx, catalog, model, resource, query, &when, assigned, checks,
            )?;
            let code = if status == 201 {
                "201 Created"
            } else {
                "200 OK"
            };
            let id = updated["id"].as_str().unwrap_or("").to_string();
            let response = json!({
                "response": {
                    "status": code,
                    "location": format!("{type_name}/{id}/_history/0"),
                    "etag": UNCOMMITTED
                },
                "resource": updated
            });
            Ok((response, Some((type_name, id))))
        }
        "DELETE" => {
            let when = ops::Preconditions::by_search(&entry["request"])?;
            let id = ops::conditional_delete(tx, catalog, model, query, &when)?;
            Ok((deleted(), Some((type_name, id))))
        }
        "GET" => {
            let mut params = crate::patch::parse_query(query);
            crate::run::limit_to_caller(&mut params, args)?;
            let mut bundle = crate::search::search(tx, catalog, model, &params)?;
            // The entry's scopes reach all of its type (see `authorize_entry`); what it includes
            // and the Binaries it finds are held to them as a search on its own is.
            if let Some(scopes) = crate::scopes::caller_scopes(args) {
                crate::run::keep_within_scopes(
                    tx,
                    catalog,
                    &scopes,
                    &crate::scopes::Reach::All,
                    false,
                    &mut bundle,
                )?;
            }
            let response = json!({
                "response": {"status": "200 OK"},
                "resource": bundle
            });
            Ok((response, None))
        }
        "PATCH" => Err(conditional_patch()),
        other => Err(FhirError::Unsupported(format!(
            "bundle method {other} is not supported"
        ))),
    }
}

/// Entry key holding the id the server chose for an entry that creates a resource. It is set
/// here, never read from the request.
const ASSIGNED: &str = "_assignedId";

/// Give every entry that creates a resource its id before anything is applied, and point the
/// references at it.
///
/// A client cannot choose the id of a resource it creates, so entries that refer to one another
/// do it the way FHIR defines: each names itself by `fullUrl` (`urn:uuid:...`) and the others
/// use that. The id the server picks for the entry replaces the `urn:uuid:` wherever it appears,
/// and the same id is what the create then uses, so the references resolve.
fn assign_ids(entries: &mut [Value]) {
    let mut assigned = BTreeMap::new();
    for entry in entries.iter_mut() {
        if let Some(object) = entry.as_object_mut() {
            object.remove(ASSIGNED);
        }
        let Some(method) = request_method(entry).map(str::to_string) else {
            continue;
        };
        let Some(url) = request_url(entry).map(str::to_string) else {
            continue;
        };
        let (path, query) = match url.split_once('?') {
            Some((path, query)) => (path.to_string(), Some(query.to_string())),
            None => (url.clone(), None),
        };
        let Ok((type_name, url_id)) = parse_url(&path) else {
            continue;
        };
        // A create, or a conditional update that creates when nothing matches.
        let creates = method == "POST" || (method == "PUT" && query.is_some());
        let id = if creates {
            let id = uuid::Uuid::new_v4().to_string();
            entry[ASSIGNED] = json!(id);
            Some(id)
        } else if method == "PUT" || method == "PATCH" {
            url_id
        } else {
            None
        };
        let Some(full) = entry
            .get("fullUrl")
            .and_then(|value| value.as_str())
            .filter(|full| full.starts_with("urn:uuid:"))
            .map(|full| full.to_string())
        else {
            continue;
        };
        let Some(id) = id else {
            continue;
        };
        // The body of a PATCH is a patch, and not a resource of the type.
        if let Some(Value::Object(resource)) =
            entry.get_mut("resource").filter(|_| method != "PATCH")
        {
            resource
                .entry("resourceType")
                .or_insert_with(|| json!(type_name));
        }
        assigned.insert(full, format!("{type_name}/{id}"));
    }
    if assigned.is_empty() {
        return;
    }
    for entry in entries.iter_mut() {
        replace_urns(entry, &assigned);
    }
}

/// `Type/assigned` to `Type/actual`, when the entry's result is a resource other than the one
/// whose id the server assigned to it.
fn matched_instead(entry: &Value, response: &Value) -> Option<BTreeMap<String, String>> {
    let assigned = entry.get(ASSIGNED).and_then(|value| value.as_str())?;
    let type_name = response.pointer("/resource/resourceType")?.as_str()?;
    let actual = response.pointer("/resource/id")?.as_str()?;
    (actual != assigned).then(|| {
        BTreeMap::from([(
            format!("{type_name}/{assigned}"),
            format!("{type_name}/{actual}"),
        )])
    })
}

fn with_assigned_id(mut resource: Value, assigned: Option<&str>) -> Value {
    if let (Some(id), Some(object)) = (assigned, resource.as_object_mut()) {
        object.insert("id".into(), json!(id));
    }
    resource
}

fn replace_urns(value: &mut Value, assigned: &BTreeMap<String, String>) {
    match value {
        Value::String(text) => {
            if let Some(resolved) = assigned.get(text) {
                *text = resolved.clone();
            }
        }
        Value::Array(items) => {
            for item in items {
                replace_urns(item, assigned);
            }
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                replace_urns(item, assigned);
            }
        }
        _ => {}
    }
}

/// The most bytes of response entries one batch holds. The entries after that are not run.
pub const MAX_BATCH_RESPONSE: usize = 64 * 1024 * 1024;

/// Counts what is written to it.
struct Counter(usize);

impl std::io::Write for Counter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub fn batch(
    db: &refhir_database::Database,
    catalog: &Catalog,
    args: &Value,
) -> Result<crate::run::RunResult, crate::run::RunError> {
    let bundle = args.get("resource").unwrap_or(args);
    if bundle.get("type").and_then(|value| value.as_str()) != Some("batch") {
        return Err(crate::run::RunError::Fhir(FhirError::Invalid(
            "Bundle.type must be batch".into(),
        )));
    }
    let entries = bundle
        .get("entry")
        .and_then(|value| value.as_array())
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut response = Vec::new();
    let mut last = db.latest_ts();
    let mut wrote = false;
    let mut writes = Vec::new();
    let mut size = Counter(0);
    for entry in entries {
        if size.0 > MAX_BATCH_RESPONSE {
            response.push(json!({
                "response": {
                    "status": "400 Bad Request",
                    "outcome": operation_outcome(
                        "too-costly",
                        &format!("not run: the response is past {MAX_BATCH_RESPONSE} bytes"),
                    )
                }
            }));
            continue;
        }
        let value = match batch_entry(db, catalog, args, entry) {
            Ok(result) => {
                wrote |= result.wrote;
                last = result.ts;
                writes.extend(result.writes);
                result.value
            }
            Err(err) => batch_failure(&err),
        };
        let _ = serde_json::to_writer(&mut size, &value);
        response.push(value);
    }
    Ok(crate::run::RunResult {
        value: json!({
            "resourceType": "Bundle",
            "type": "batch-response",
            "entry": response
        }),
        ts: last,
        reads: refhir_database::ReadSet::default(),
        wrote,
        writes,
        status: 200,
    })
}

fn batch_entry(
    db: &refhir_database::Database,
    catalog: &Catalog,
    controls: &Value,
    entry: &Value,
) -> Result<crate::run::RunResult, crate::run::RunError> {
    let method = request_method(entry).unwrap_or("");
    let url = request_url(entry).unwrap_or("");
    let (path, mut args) = batch_call(method, url, entry).map_err(crate::run::RunError::Fhir)?;
    as_caller(&mut args, controls);
    let result = crate::run::run(db, catalog, &path, &args)?;
    let value = bundle_response(&result);
    Ok(crate::run::RunResult { value, ..result })
}

/// Makes the operation of an entry the caller's: what the server said of who asks for the Bundle
/// (`controls`) is said of the entry too.
fn as_caller(args: &mut Value, controls: &Value) {
    let Some(object) = args.as_object_mut() else {
        return;
    };
    // What the URL put under a control argument's name is not the server's word, so it is
    // dropped before the server's own are copied in.
    for name in crate::run::CONTROL_ARGS {
        object.remove(name);
    }
    for name in [
        "_readScopes",
        crate::search::PATIENT_COMPARTMENT,
        crate::deidentify::DEIDENTIFY,
        crate::deidentify::PSEUDONYM_KEY,
    ] {
        if let Some(value) = controls.get(name) {
            object.insert(name.into(), value.clone());
        }
    }
}

fn batch_failure(err: &crate::run::RunError) -> Value {
    let (status, outcome) = match err {
        crate::run::RunError::Fhir(FhirError::Outcome(value)) => ("400 Bad Request", value.clone()),
        crate::run::RunError::Fhir(FhirError::Unprocessable(value)) => {
            ("422 Unprocessable Entity", value.clone())
        }
        crate::run::RunError::Fhir(fhir) => (
            entry_status(fhir),
            operation_outcome(outcome_code(fhir), &fhir.to_string()),
        ),
        crate::run::RunError::Commit(refhir_database::CommitError::Occ(_)) => (
            "503 Service Unavailable",
            operation_outcome(
                "transient",
                "OCC retries exhausted under write contention. Retry the request.",
            ),
        ),
        crate::run::RunError::Commit(refhir_database::CommitError::Unavailable(message)) => (
            "503 Service Unavailable",
            operation_outcome("transient", message),
        ),
        crate::run::RunError::Commit(other) => (
            "500 Internal Server Error",
            operation_outcome("exception", &other.to_string()),
        ),
    };
    json!({
        "response": {
            "status": status,
            "outcome": outcome
        }
    })
}

fn entry_status(err: &FhirError) -> &'static str {
    match err {
        FhirError::NotFound(_) | FhirError::UnknownResource(_) => "404 Not Found",
        FhirError::Gone(_) => "410 Gone",
        FhirError::Conflict(_) => "409 Conflict",
        FhirError::Precondition(_) => "412 Precondition Failed",
        FhirError::Storage(_) => "500 Internal Server Error",
        FhirError::Unavailable(_) => "503 Service Unavailable",
        FhirError::Forbidden(_) => "403 Forbidden",
        FhirError::Unprocessable(_) => "422 Unprocessable Entity",
        FhirError::MethodNotAllowed(_) => "405 Method Not Allowed",
        FhirError::Invalid(_) | FhirError::Outcome(_) | FhirError::Unsupported(_) => {
            "400 Bad Request"
        }
    }
}

pub(crate) fn operation_outcome(code: &str, diagnostics: &str) -> Value {
    json!({
        "resourceType": "OperationOutcome",
        "issue": [{
            "severity": "error",
            "code": code,
            "diagnostics": diagnostics
        }]
    })
}

fn bundle_response(result: &crate::run::RunResult) -> Value {
    let status = if result.status == 201 {
        "201 Created"
    } else if result.status == 204 || result.value.is_null() {
        "204 No Content"
    } else {
        "200 OK"
    };
    let mut entry = json!({"response": {"status": status}});
    if let Some(etag) = etag_of(&result.value) {
        entry["response"]["etag"] = json!(etag);
    }
    if !result.value.is_null() {
        entry["resource"] = result.value.clone();
    }
    entry
}

/// The ETag of a resource at a version. What has no version, such as the page of a search, has none.
fn etag_of(resource: &Value) -> Option<String> {
    let version = resource.pointer("/meta/versionId")?.as_str()?;
    Some(format!("W/\"{version}\""))
}

fn conditional_patch() -> FhirError {
    FhirError::Unsupported(
        "a PATCH names its resource by id, and a conditional PATCH is not supported".into(),
    )
}

fn batch_call(method: &str, url: &str, entry: &Value) -> Result<(String, Value), FhirError> {
    let method = answered_as(method);
    if let Some((type_name, id, version)) = version_url(url).filter(|_| method == "GET") {
        return Ok((
            format!("{type_name}/vread"),
            json!({"id": id, "versionId": version}),
        ));
    }
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    let (type_name, id) = parse_url(path)?;
    let resource = entry.get("resource").cloned();
    // Passed on for a PUT, PATCH or DELETE as the headers are; null when absent.
    let given = |name: &str| entry["request"][name].clone();
    match method {
        "POST" => {
            let condition = if query.is_empty() {
                if_none_exist(&entry["request"])?
            } else {
                Some(query)
            };
            let resource = resource.unwrap_or(Value::Null);
            Ok(match condition {
                Some(query) => (
                    format!("{type_name}/conditional-create"),
                    json!({"resource": resource, "ifNoneExist": query}),
                ),
                None => (format!("{type_name}/create"), json!({"resource": resource})),
            })
        }
        "PUT" if !query.is_empty() => Ok((
            format!("{type_name}/conditional-update"),
            json!({
                "resource": resource.unwrap_or(Value::Null),
                "query": query,
                "ifMatch": given("ifMatch"),
                "ifNoneMatch": given("ifNoneMatch")
            }),
        )),
        "PUT" => Ok((
            format!("{type_name}/update"),
            json!({
                "id": id.unwrap_or_default(),
                "resource": resource.unwrap_or(Value::Null),
                "ifMatch": given("ifMatch"),
                "ifNoneMatch": given("ifNoneMatch")
            }),
        )),
        "DELETE" if !query.is_empty() => Ok((
            format!("{type_name}/conditional-delete"),
            json!({
                "query": query,
                "ifMatch": given("ifMatch"),
                "ifNoneMatch": given("ifNoneMatch")
            }),
        )),
        "DELETE" => Ok((
            format!("{type_name}/delete"),
            json!({
                "id": id.unwrap_or_default(),
                "ifMatch": given("ifMatch"),
                "ifNoneMatch": given("ifNoneMatch")
            }),
        )),
        "GET" if id.is_some() => Ok((
            format!("{type_name}/read"),
            json!({"id": id.unwrap_or_default()}),
        )),
        "GET" => {
            let mut args = serde_json::Map::new();
            for (key, value) in crate::patch::parse_query(query) {
                args.insert(key, Value::String(value));
            }
            Ok((format!("{type_name}/search"), Value::Object(args)))
        }
        "PATCH" if id.is_none() => Err(conditional_patch()),
        "PATCH" => Ok((
            format!("{type_name}/patch"),
            json!({
                "id": id.unwrap_or_default(),
                "patch": resource.unwrap_or(Value::Null),
                "ifMatch": given("ifMatch"),
                "ifNoneMatch": given("ifNoneMatch")
            }),
        )),
        other => Err(FhirError::Unsupported(format!(
            "bundle method {other} is not supported"
        ))),
    }
}

/// The ETag of what a transaction wrote, until its commit gives the version.
const UNCOMMITTED: &str = "W/\"0\"";

pub fn finalize(value: &mut Value, written: &[refhir_database::WrittenId], ts: Timestamp) {
    let written: HashSet<(&str, &str)> = written
        .iter()
        .map(|item| (item.tablet.as_str(), item.id.as_str()))
        .collect();
    stamp_tree(value, &written, ts);
    rewrite_placeholders(value, ts);
}

fn stamp_tree(value: &mut Value, written: &HashSet<(&str, &str)>, ts: Timestamp) {
    let resource_type = value
        .get("resourceType")
        .and_then(|item| item.as_str())
        .map(|item| item.to_string());
    let id = value
        .get("id")
        .and_then(|item| item.as_str())
        .map(|item| item.to_string());
    if let (Some(resource_type), Some(id)) = (resource_type, id) {
        if written.contains(&(resource_type.as_str(), id.as_str())) {
            ops::set_version(value, ts);
        }
    }
    if let Some(entries) = value
        .get_mut("entry")
        .and_then(|entry| entry.as_array_mut())
    {
        for entry in entries {
            // An entry that already says which version it holds read it from what was stored
            // before: the version this commit made of that resource is another.
            let etag = entry.pointer("/response/etag").and_then(Value::as_str);
            if etag.is_some_and(|etag| etag != UNCOMMITTED) {
                continue;
            }
            if let Some(resource) = entry.get_mut("resource") {
                stamp_tree(resource, written, ts);
            }
        }
    }
}

fn rewrite_placeholders(value: &mut Value, ts: Timestamp) {
    match value {
        Value::Array(items) => {
            for item in items {
                rewrite_placeholders(item, ts);
            }
        }
        Value::Object(map) => {
            if let Some(Value::String(location)) = map.get_mut("location") {
                let placeholder = "/_history/0";
                if let Some(stripped) = location.strip_suffix(placeholder) {
                    *location = format!("{stripped}/_history/{ts}");
                }
            }
            if let Some(Value::String(etag)) = map.get_mut("etag") {
                if etag == UNCOMMITTED {
                    *etag = format!("W/\"{ts}\"");
                }
            }
            for child in map.values_mut() {
                rewrite_placeholders(child, ts);
            }
        }
        _ => {}
    }
}

fn prefix_outcome(index: usize, mut value: Value) -> Value {
    let Some(issues) = value.get_mut("issue").and_then(|item| item.as_array_mut()) else {
        return value;
    };
    for issue in issues {
        let Some(object) = issue.as_object_mut() else {
            continue;
        };
        let diagnostics = object
            .get("diagnostics")
            .and_then(|item| item.as_str())
            .unwrap_or("validation failed")
            .to_string();
        object.insert(
            "diagnostics".to_string(),
            Value::String(format!("entry {index}: {diagnostics}")),
        );
    }
    value
}

fn annotate(index: usize, err: FhirError) -> FhirError {
    let message = format!("entry {index}: {err}");
    match err {
        FhirError::NotFound(_) => FhirError::NotFound(message),
        FhirError::Gone(_) => FhirError::Gone(message),
        FhirError::Conflict(_) => FhirError::Conflict(message),
        FhirError::Precondition(_) => FhirError::Precondition(message),
        FhirError::Invalid(_) => FhirError::Invalid(message),
        FhirError::Outcome(value) => FhirError::Outcome(prefix_outcome(index, value)),
        FhirError::UnknownResource(_) => FhirError::UnknownResource(message),
        FhirError::Unsupported(_) => FhirError::Unsupported(message),
        FhirError::Forbidden(_) => FhirError::Forbidden(message),
        FhirError::Unprocessable(value) => FhirError::Unprocessable(prefix_outcome(index, value)),
        FhirError::MethodNotAllowed(_) => FhirError::MethodNotAllowed(message),
        FhirError::Storage(_) => FhirError::Storage(message),
        FhirError::Unavailable(_) => FhirError::Unavailable(message),
    }
}
