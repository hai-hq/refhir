use refhir_database::{Delete, Put, Stored, Transaction};
use refhir_types::{valid_id, Timestamp};
use serde_json::{json, Value};
use uuid::Uuid;

use refhir_validate::validate;

use crate::catalog::{document_keys, Catalog, ReferencePolicy, ResourceModel};
use crate::error::FhirError;
use crate::resolve::TxHost;

/// What `create` does with an `id` in the request body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IdPolicy {
    /// Ignore it and assign a new one. This is the FHIR create interaction: a client cannot
    /// choose the id of a resource it creates (R4: "the server SHALL ignore it").
    Assign,
    /// The id was chosen by the server already: a transaction assigns ids up front so that its
    /// entries can refer to each other, and fixtures need stable ones. It is kept.
    Keep,
}

/// What a write requires of the resource as it is now: HTTP's `If-Match` and `If-None-Match` (RFC
/// 9110, section 13.1). They are checked in the write's own transaction, on what it read there, so
/// nothing can change between the check and the commit: a commit that gets in first makes the
/// write run again, checks included.
#[derive(Debug, Default)]
pub struct Preconditions {
    /// The version the caller last read: the write needs it to be the one that is there.
    if_match: Option<String>,
    if_none_match: Option<NoneMatch>,
}

/// An `If-None-Match`: what must not be there for the write to be made.
#[derive(Debug)]
enum NoneMatch {
    /// `*`: any version at all. The write is only to create.
    Any,
    /// These versions.
    Versions(Vec<Timestamp>),
}

impl Preconditions {
    /// The `ifMatch` and `ifNoneMatch` of an operation's arguments, or of a Bundle entry's
    /// `request`, which names them the same. One that cannot be read is refused: a client that sends
    /// one relies on it to keep what is there from being written over. That does not depend on what
    /// is there, so it is read here, before anything is looked up.
    pub(crate) fn of(given: &Value) -> Result<Self, FhirError> {
        let if_match = match given.get("ifMatch") {
            None | Some(Value::Null) => None,
            Some(Value::String(tag)) => {
                parse_if_match(tag)?;
                Some(tag.clone())
            }
            Some(other) => {
                return Err(FhirError::Invalid(format!(
                    "invalid If-Match {other}: it is the ETag of a version, such as W/\"3\""
                )))
            }
        };
        let if_none_match = match given.get("ifNoneMatch") {
            None | Some(Value::Null) => None,
            Some(value) => Some(NoneMatch::parse(value)?),
        };
        if if_match.is_some() && if_none_match.is_some() {
            return Err(FhirError::Invalid(
                "a write takes If-Match or If-None-Match, not both: the first needs a version to \
                 be there and the second needs it not to be"
                    .into(),
            ));
        }
        Ok(Self {
            if_match,
            if_none_match,
        })
    }

    /// The preconditions of an update or a delete that finds its resource by a search. An `ifMatch`
    /// is about the one it finds. An `ifNoneMatch` is refused: it is about the resource a URL names,
    /// and here none is named.
    pub(crate) fn by_search(given: &Value) -> Result<Self, FhirError> {
        if given.get("ifNoneMatch").is_none_or(Value::is_null) {
            return Self::of(given);
        }
        Err(FhirError::Invalid(
            "If-None-Match goes with the id of a resource, not with a search: to create a resource \
             only when a search finds none, send a create with If-None-Exist"
                .into(),
        ))
    }

    /// Refuses a write with an `If-Match` when there is no resource to be at its version. `missing`
    /// says what is not there.
    fn check_absent(&self, missing: &str) -> Result<(), FhirError> {
        if self.if_match.is_none() {
            return Ok(());
        }
        Err(FhirError::Precondition(format!(
            "If-Match was given but {missing}"
        )))
    }

    /// Whether the resource the write names may be there, as `current`: `None` for the version of
    /// one this transaction staged itself.
    fn check_none_match(
        &self,
        model: &ResourceModel,
        id: &str,
        current: Option<Timestamp>,
    ) -> Result<(), FhirError> {
        let name = &model.name;
        match (&self.if_none_match, current) {
            (None, _) => Ok(()),
            (Some(NoneMatch::Any), _) => Err(FhirError::Precondition(format!(
                "If-None-Match * was given but {name}/{id} exists"
            ))),
            (Some(NoneMatch::Versions(_)), None) => Err(FhirError::Invalid(
                "cannot check a version on a resource staged in this transaction".into(),
            )),
            (Some(NoneMatch::Versions(versions)), Some(current)) => {
                if versions.contains(&current) {
                    return Err(FhirError::Precondition(format!(
                        "If-None-Match names version {current}, which {name}/{id} is at"
                    )));
                }
                Ok(())
            }
        }
    }
}

impl NoneMatch {
    fn parse(given: &Value) -> Result<Self, FhirError> {
        let invalid = || {
            FhirError::Invalid(format!(
                "invalid If-None-Match {}: it is * or the ETags of versions, such as W/\"3\"",
                given.as_str().map_or(given.to_string(), str::to_string)
            ))
        };
        let tags = given.as_str().ok_or_else(invalid)?.trim();
        if tags == "*" {
            return Ok(Self::Any);
        }
        // A version is digits, so a comma only ever separates two tags.
        tags.split(',')
            .map(|tag| tag_version(tag).ok_or_else(invalid))
            .collect::<Result<_, _>>()
            .map(Self::Versions)
    }
}

/// The version an entity tag names: `W/"3"`, `"3"` or a bare `3`.
fn tag_version(tag: &str) -> Option<Timestamp> {
    let trimmed = tag.trim();
    let trimmed = trimmed.strip_prefix("W/").unwrap_or(trimmed).trim();
    Timestamp::from_version_id(trimmed.trim_matches('"')).ok()
}

/// The FHIR create interaction. The server assigns the id and the version, whatever the body
/// says.
pub fn create(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    resource: Value,
) -> Result<Value, FhirError> {
    create_with(tx, catalog, model, resource, IdPolicy::Assign, Checks::Now)
}

/// When a resource is held to what its content must be: that its references name resources that are
/// there, and that it is valid.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Checks {
    Now,
    /// For an entry of a transaction that refers to what the transaction has not stored yet. The
    /// caller stores the resource again with [`store_again`], which checks it, before the commit.
    /// Its search keys can depend on what it refers to, so they are worked out then too, or when a
    /// search needs them before (see [`index_waiting`]).
    Later,
}

pub(crate) fn create_with(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    mut resource: Value,
    policy: IdPolicy,
    checks: Checks,
) -> Result<Value, FhirError> {
    expect_type(model, &resource)?;
    strip_server_meta(&mut resource);
    stamp_last_updated(&mut resource);
    let id = match (policy, resource.get("id").and_then(|value| value.as_str())) {
        (IdPolicy::Keep, Some(id)) => {
            if !valid_id(id) {
                return Err(FhirError::Invalid(format!("invalid id {id}")));
            }
            id.to_string()
        }
        _ => {
            let id = Uuid::new_v4().to_string();
            resource["id"] = json!(id);
            id
        }
    };
    if tx.get(&model.tablet(), &id, &model.by_id())?.is_some() {
        return Err(FhirError::Conflict(format!(
            "{}/{} already exists",
            model.name, id
        )));
    }
    check(tx, catalog, model, &resource, checks)?;
    let put = Put {
        tablet: model.tablet(),
        id,
        json: resource.clone(),
        new_keys: Vec::new(),
        old_keys: Vec::new(),
        prev_ts: None,
    };
    stage(tx, catalog, model, put, checks)?;
    Ok(resource)
}

/// Stages `put` with the search keys of its resource, or without them yet for [`Checks::Later`].
fn stage(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    mut put: Put,
    checks: Checks,
) -> Result<(), FhirError> {
    if checks == Checks::Later {
        return Ok(tx.stage_unindexed(put)?);
    }
    put.new_keys = {
        let host = TxHost::new(tx, catalog);
        document_keys(catalog, model, &put.json, &host)?
    };
    Ok(tx.stage_put(put)?)
}

/// Works out the search keys of what was stored with [`Checks::Later`] and has none yet, so that a
/// search of the transaction finds it.
pub(crate) fn index_waiting(tx: &mut Transaction, catalog: &Catalog) -> Result<(), FhirError> {
    for resource in tx.unindexed() {
        let model = catalog.get(resource["resourceType"].as_str().unwrap_or_default())?;
        stage(tx, catalog, model, put_again(model, resource), Checks::Now)?;
    }
    Ok(())
}

/// A write of `resource` in place of what this transaction has staged for it. The transaction keeps
/// the search keys and the version from before its first write of a resource.
fn put_again(model: &ResourceModel, resource: Value) -> Put {
    Put {
        tablet: model.tablet(),
        id: resource["id"].as_str().unwrap_or_default().to_string(),
        json: resource,
        new_keys: Vec::new(),
        old_keys: Vec::new(),
        prev_ts: None,
    }
}

/// Stores `resource` in place of what this transaction has stored for it so far, as one write: the
/// same version, with the search keys that it has now that what it refers to is there.
pub(crate) fn store_again(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    resource: Value,
    checks: Checks,
) -> Result<Value, FhirError> {
    check(tx, catalog, model, &resource, checks)?;
    let put = put_again(model, resource.clone());
    stage(tx, catalog, model, put, checks)?;
    Ok(resource)
}

fn check(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    resource: &Value,
    checks: Checks,
) -> Result<(), FhirError> {
    if checks == Checks::Later {
        return Ok(());
    }
    require_references(tx, catalog, model, resource)?;
    check_instance(tx, catalog, resource)
}

/// `meta.lastUpdated` says when this version was written: the time the server saw the write, kept
/// with the version and indexed, so it can be searched on and listed by in history. A value the
/// client sent is replaced, on a create and on an update alike.
fn stamp_last_updated(resource: &mut Value) {
    let now = crate::instant::format(crate::instant::now_ms());
    let Some(object) = resource.as_object_mut() else {
        return;
    };
    let meta = object.entry("meta").or_insert_with(|| json!({}));
    if let Some(meta) = meta.as_object_mut() {
        meta.insert("lastUpdated".into(), json!(now));
    }
}

/// `meta.versionId` and `meta.lastUpdated` belong to the server; a create ignores the client's.
fn strip_server_meta(resource: &mut Value) {
    let Some(meta) = resource
        .get_mut("meta")
        .and_then(|value| value.as_object_mut())
    else {
        return;
    };
    meta.remove("versionId");
    meta.remove("lastUpdated");
    if meta.is_empty() {
        if let Some(object) = resource.as_object_mut() {
            object.remove("meta");
        }
    }
}

pub fn read(tx: &mut Transaction, model: &ResourceModel, id: &str) -> Result<Value, FhirError> {
    read_at(tx, model, id).map(|(resource, _)| resource)
}

/// [`read`], and the version the resource was stored at: `None` for one this transaction wrote,
/// whose version is its commit.
pub(crate) fn read_at(
    tx: &mut Transaction,
    model: &ResourceModel,
    id: &str,
) -> Result<(Value, Option<Timestamp>), FhirError> {
    let stored = load(tx, model, id)?;
    Ok((decorate(stored.json, id, stored.ts), stored.ts))
}

pub fn update(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    id: &str,
    resource: Value,
    when: &Preconditions,
) -> Result<Value, FhirError> {
    update_status(tx, catalog, model, id, resource, when).map(|(value, _)| value)
}

/// The update interaction and the HTTP status it ends in: 200, or 201 when the deployment allows
/// update-as-create and `id` was not in use.
pub fn update_status(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    id: &str,
    resource: Value,
    when: &Preconditions,
) -> Result<(Value, u16), FhirError> {
    update_with(tx, catalog, model, id, resource, when, Checks::Now)
}

pub(crate) fn update_with(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    id: &str,
    mut resource: Value,
    when: &Preconditions,
    checks: Checks,
) -> Result<(Value, u16), FhirError> {
    if !valid_id(id) {
        return Err(FhirError::Invalid(format!("invalid id {id}")));
    }
    expect_type(model, &resource)?;
    if let Some(body_id) = resource.get("id").and_then(|value| value.as_str()) {
        if body_id != id {
            return Err(FhirError::Invalid(format!(
                "resource id {body_id} does not match URL {id}"
            )));
        }
    }
    resource["id"] = json!(id);
    let current = match load(tx, model, id) {
        // Nothing is there, or what was there is deleted: an If-None-Match holds.
        Err(FhirError::NotFound(_)) if catalog.update_create() => {
            when.check_absent(&format!("{}/{id} does not exist", model.name))?;
            let created = create_with(tx, catalog, model, resource, IdPolicy::Keep, checks)?;
            return Ok((created, 201));
        }
        Err(FhirError::NotFound(_)) => return Err(update_as_create(model, id)),
        other => other?,
    };
    when.check_none_match(model, id, current.ts)?;
    check_version(current.ts, when.if_match.as_deref(), &resource)?;
    stamp_last_updated(&mut resource);
    check(tx, catalog, model, &resource, checks)?;
    let old_keys = {
        let host = TxHost::new(tx, catalog);
        document_keys(catalog, model, &current.json, &host)?
    };
    let put = Put {
        tablet: model.tablet(),
        id: id.to_string(),
        json: resource.clone(),
        new_keys: Vec::new(),
        old_keys,
        prev_ts: current.ts,
    };
    stage(tx, catalog, model, put, checks)?;
    Ok((resource, 200))
}

/// The delete interaction. A resource that is not as `when` needs it (one that has changed since
/// the version of its `If-Match`) is not deleted (412).
pub fn delete(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    id: &str,
    when: &Preconditions,
) -> Result<Value, FhirError> {
    let current = load(tx, model, id)?;
    when.check_none_match(model, id, current.ts)?;
    check_version(current.ts, when.if_match.as_deref(), &Value::Null)?;
    let old_keys = {
        let host = TxHost::new(tx, catalog);
        document_keys(catalog, model, &current.json, &host)?
    };
    let prev_ts = current.ts.unwrap_or(Timestamp::ZERO);
    tx.stage_delete(Delete {
        tablet: model.tablet(),
        id: id.to_string(),
        old_keys,
        prev_ts,
    })?;
    Ok(Value::Null)
}

pub fn decorate(mut json: Value, id: &str, ts: Option<Timestamp>) -> Value {
    let Some(object) = json.as_object_mut() else {
        return json;
    };
    object.insert("id".into(), json!(id));
    if let Some(ts) = ts {
        set_version_id(object, ts);
    }
    json
}

pub fn set_version(value: &mut Value, ts: Timestamp) {
    if let Some(object) = value.as_object_mut() {
        set_version_id(object, ts);
    }
}

fn set_version_id(object: &mut serde_json::Map<String, Value>, ts: Timestamp) {
    let meta = object.entry("meta").or_insert_with(|| json!({}));
    if let Some(meta) = meta.as_object_mut() {
        meta.insert("versionId".into(), json!(ts.to_string()));
    }
}

fn load(tx: &mut Transaction, model: &ResourceModel, id: &str) -> Result<Stored, FhirError> {
    tx.get(&model.tablet(), id, &model.by_id())?
        .ok_or_else(|| FhirError::NotFound(format!("{}/{} not found", model.name, id)))
}

fn check_instance(
    tx: &mut Transaction,
    catalog: &Catalog,
    resource: &Value,
) -> Result<(), FhirError> {
    let host = TxHost::new(tx, catalog);
    let outcome = validate(resource, &[], catalog.schema(), catalog.terms(), &host);
    if outcome.has_errors() {
        return Err(FhirError::Outcome(outcome.operation_outcome()));
    }
    Ok(())
}

fn expect_type(model: &ResourceModel, resource: &Value) -> Result<(), FhirError> {
    match resource
        .get("resourceType")
        .and_then(|value| value.as_str())
    {
        Some(name) if name == model.name => Ok(()),
        Some(name) => Err(FhirError::Invalid(format!(
            "resourceType {name} does not match {}",
            model.name
        ))),
        None => Err(FhirError::Invalid("resourceType is required".into())),
    }
}

pub fn require_references(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    resource: &Value,
) -> Result<(), FhirError> {
    let contained = contained_items(model, resource)?;
    references_of(tx, catalog, model, resource, (resource, &contained))?;
    // A contained resource's own references are checked as they would be if it were written by
    // itself, so `strict` holds inside it too; a `#` from it names the container (R4 dom-3).
    for (local, item) in &contained {
        // A type the server has no model of is the validator's to refuse.
        let Ok(inner) = catalog.get(item_type(item)) else {
            continue;
        };
        references_of(tx, catalog, inner, item, (resource, &contained)).map_err(
            |err| match err {
                FhirError::Invalid(text) => {
                    FhirError::Invalid(format!("{}.contained #{local}: {text}", model.name))
                }
                other => other,
            },
        )?;
    }
    Ok(())
}

/// Most resources one resource may contain.
const MAX_CONTAINED: usize = 1000;

/// The resources in `resource`'s `contained`, by id. Each names its type, and no two have the
/// same id, so a `#id` names one of them and only one.
fn contained_items<'a>(
    model: &ResourceModel,
    resource: &'a Value,
) -> Result<Vec<(&'a str, &'a Value)>, FhirError> {
    let mut items = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let list = resource.get("contained").and_then(Value::as_array);
    if list.is_some_and(|list| list.len() > MAX_CONTAINED) {
        return Err(FhirError::Invalid(format!(
            "{}.contained holds more than {MAX_CONTAINED} resources",
            model.name
        )));
    }
    for (index, item) in list.into_iter().flatten().enumerate() {
        let id = item.get("id").and_then(Value::as_str);
        let named = id.map_or_else(|| format!("[{index}]"), |id| format!(" #{id}"));
        if item.get("resourceType").and_then(Value::as_str).is_none() {
            return Err(FhirError::Invalid(format!(
                "{}.contained{named} has no resourceType",
                model.name
            )));
        }
        if item.get("contained").is_some() {
            return Err(FhirError::Invalid(format!(
                "{}.contained{named} has contained resources of its own, which R4 does not allow (dom-2)",
                model.name
            )));
        }
        let Some(id) = id else {
            continue;
        };
        if !seen.insert(id) {
            return Err(FhirError::Invalid(format!(
                "{}.contained has more than one resource with the id {id}",
                model.name
            )));
        }
        items.push((id, item));
    }
    Ok(items)
}

fn item_type(item: &Value) -> &str {
    item.get("resourceType")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// The container and its contained resources by id, which a `#` reference is checked against.
type Container<'a> = (&'a Value, &'a [(&'a str, &'a Value)]);

/// Checks the references of `resource`, the container itself or one of the resources in it.
fn references_of(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    resource: &Value,
    container: Container<'_>,
) -> Result<(), FhirError> {
    for element in &model.references {
        // A required element needs a Reference, not a `reference` in it: R4 `Reference.reference`
        // is 0..1, so `{"display": "Dr Ann"}` or an `identifier` alone meets `Composition.author`.
        if element.min >= 1 && element_values(resource, &element.path).is_empty() {
            return Err(FhirError::Invalid(format!(
                "{}.{} is required",
                model.name, element.path
            )));
        }
        for reference in reference_strings(resource, &element.path) {
            check_reference(tx, catalog, model, element, resource, container, &reference)?;
        }
    }
    Ok(())
}

fn check_reference(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    element: &crate::catalog::ReferenceElement,
    resource: &Value,
    container: Container<'_>,
    reference: &str,
) -> Result<(), FhirError> {
    let relative = format!(
        "{}.{} must be a relative reference {}/{{id}}",
        model.name,
        element.path,
        element
            .targets
            .first()
            .map(String::as_str)
            .unwrap_or("Resource")
    );
    // A resource contained in this one is there whatever the policy, so `#id` is checked the same
    // way under both: it has to name one of them, of a type the element allows (R4 ref-1).
    if let Some(local) = reference.strip_prefix('#') {
        return check_contained(model, element, resource, container, local);
    }
    if reference.contains("://") {
        return match catalog.reference_policy() {
            ReferencePolicy::Strict => Err(FhirError::Invalid(relative)),
            ReferencePolicy::Fhir => {
                if let Some(type_name) = absolute_type(reference) {
                    reject_target(element, type_name, &relative)?;
                }
                Ok(())
            }
        };
    }
    let Some((type_name, id)) = reference.split_once('/') else {
        return Err(FhirError::Invalid(relative));
    };
    if type_name.is_empty() || reference.matches('/').count() != 1 || !valid_id(id) {
        return Err(FhirError::Invalid(relative));
    }
    reject_target(element, type_name, &relative)?;
    let target = catalog.get(type_name)?;
    if tx.get(&target.tablet(), id, &target.by_id())?.is_none() {
        if catalog.reference_policy() == ReferencePolicy::Fhir {
            return Ok(());
        }
        return Err(FhirError::Invalid(format!(
            "{} {type_name}/{id} does not exist",
            element.path
        )));
    }
    Ok(())
}

/// `#local` in `element` of `resource`: one of the container's `contained` resources has the id
/// `local`, or, from inside one of them, a bare `#` names the container; and what it names is of a
/// type the element may point at.
fn check_contained(
    model: &ResourceModel,
    element: &crate::catalog::ReferenceElement,
    resource: &Value,
    (container, contained): Container<'_>,
    local: &str,
) -> Result<(), FhirError> {
    let inside = !std::ptr::eq(resource, container);
    let found = if local.is_empty() && inside {
        Some(container)
    } else {
        contained
            .iter()
            .find(|(id, _)| *id == local)
            .map(|(_, item)| *item)
    };
    let Some(found) = found else {
        return Err(FhirError::Invalid(format!(
            "{}.{} #{local} names no resource in the contained resources",
            model.name, element.path
        )));
    };
    let type_name = item_type(found);
    reject_target(
        element,
        type_name,
        &format!(
            "{}.{} #{local} is a {type_name}, which it cannot point at",
            model.name, element.path
        ),
    )
}

fn reject_target(
    element: &crate::catalog::ReferenceElement,
    type_name: &str,
    relative: &str,
) -> Result<(), FhirError> {
    if !element.targets.is_empty()
        && !element
            .targets
            .iter()
            .any(|target| target == "Resource" || target == type_name)
    {
        return Err(FhirError::Invalid(relative.to_string()));
    }
    Ok(())
}

fn absolute_type(reference: &str) -> Option<&str> {
    let path = reference.split(['?', '#']).next().unwrap_or(reference);
    let segments: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    let type_name = segments.get(segments.len().checked_sub(2)?)?;
    if type_name.chars().next()?.is_ascii_uppercase() {
        Some(*type_name)
    } else {
        None
    }
}

pub(crate) fn reference_strings(resource: &Value, path: &str) -> Vec<String> {
    let mut references = Vec::new();
    for value in element_values(resource, path) {
        push_reference(&mut references, value);
    }
    references
}

/// Every value of the element at `path`, an array's items one by one. JSON `null`s are none.
fn element_values<'a>(resource: &'a Value, path: &str) -> Vec<&'a Value> {
    let mut current = vec![resource];
    for segment in path.split('.') {
        let mut next = Vec::new();
        for value in current {
            match value {
                Value::Array(items) => {
                    for item in items {
                        if let Some(child) = item.get(segment) {
                            next.push(child);
                        }
                    }
                }
                other => {
                    if let Some(child) = other.get(segment) {
                        next.push(child);
                    }
                }
            }
        }
        current = next;
    }
    let mut values = Vec::new();
    for value in current {
        match value {
            Value::Array(items) => values.extend(items.iter().filter(|item| !item.is_null())),
            Value::Null => {}
            other => values.push(other),
        }
    }
    values
}

fn push_reference(references: &mut Vec<String>, value: &Value) {
    if let Some(reference) = value.get("reference").and_then(|item| item.as_str()) {
        if !reference.is_empty() {
            references.push(reference.to_string());
        }
    }
}

fn check_version(
    current: Option<Timestamp>,
    if_match: Option<&str>,
    body: &Value,
) -> Result<(), FhirError> {
    let body_version = body
        .pointer("/meta/versionId")
        .and_then(|value| value.as_str());
    let Some(current) = current else {
        if if_match.is_some() || body_version.is_some() {
            return Err(FhirError::Invalid(
                "cannot check a version on a resource staged in this transaction".into(),
            ));
        }
        return Ok(());
    };
    if let Some(tag) = if_match {
        let expected = parse_if_match(tag)?;
        // R4: a version-aware write whose If-Match no longer matches is 412 Precondition Failed.
        if expected != current {
            return Err(FhirError::Precondition(format!(
                "If-Match {tag} does not match version {current}"
            )));
        }
    }
    if let Some(version) = body_version {
        let expected = Timestamp::from_version_id(version)
            .map_err(|_| FhirError::Invalid(format!("invalid meta.versionId {version}")))?;
        if expected != current {
            return Err(FhirError::Conflict(format!(
                "meta.versionId {version} does not match version {current}"
            )));
        }
    }
    Ok(())
}

/// Update-as-create is the one optional part of `PUT` this server leaves out: a client cannot
/// pick the id of a resource that does not exist yet. FHIR R4 gives the answer to a server in
/// that position: 405. The capability statement says `updateCreate: false`.
fn update_as_create(model: &ResourceModel, id: &str) -> FhirError {
    FhirError::MethodNotAllowed(format!(
        "{}/{id} does not exist and this server does not support update-as-create \
         (client-defined ids); POST to {} to create a resource, and the server assigns its id",
        model.name, model.name
    ))
}

pub(crate) fn conditional_create_with(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    resource: Value,
    if_none_exist: &str,
    policy: IdPolicy,
    checks: Checks,
) -> Result<(Value, u16), FhirError> {
    conditional_create_in(
        tx,
        catalog,
        model,
        resource,
        if_none_exist,
        policy,
        &Limits::default(),
        checks,
    )
}

/// What a conditional operation's search may find: what the caller's own search would.
#[derive(Default)]
pub(crate) struct Limits {
    /// The compartment the server limited the caller to (`Patient/id`).
    pub compartment: Option<String>,
    /// The searches a scope limited by a query reaches; empty where it reaches the whole type.
    pub queries: Vec<String>,
}

pub(crate) fn conditional_create_limited(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    resource: Value,
    if_none_exist: &str,
    limits: &Limits,
) -> Result<(Value, u16), FhirError> {
    conditional_create_in(
        tx,
        catalog,
        model,
        resource,
        if_none_exist,
        IdPolicy::Assign,
        limits,
        Checks::Now,
    )
}

#[allow(clippy::too_many_arguments)]
fn conditional_create_in(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    resource: Value,
    if_none_exist: &str,
    policy: IdPolicy,
    limits: &Limits,
    checks: Checks,
) -> Result<(Value, u16), FhirError> {
    let found = search_ids_limited(tx, catalog, model, if_none_exist, limits)?;
    match found.len() {
        0 => Ok((
            create_with(tx, catalog, model, resource, policy, checks)?,
            201,
        )),
        1 => {
            let existing = read(tx, model, &found[0])?;
            Ok((existing, 200))
        }
        _ => Err(FhirError::Precondition(format!(
            "{} conditional create matched {} resources",
            model.name,
            found.len()
        ))),
    }
}

/// With no match this creates the resource, as the create interaction does. A body that names an
/// id is asking for update-as-create instead, which is not supported. `assigned` is the id a
/// transaction already gave the entry, so that other entries can refer to it. With an
/// `If-Match` in `when`, no match is a failed precondition instead, and creates nothing.
#[allow(clippy::too_many_arguments)]
pub(crate) fn conditional_update_with(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    resource: Value,
    query: &str,
    when: &Preconditions,
    assigned: Option<&str>,
    checks: Checks,
) -> Result<(Value, u16), FhirError> {
    conditional_update_in(
        tx,
        catalog,
        model,
        resource,
        query,
        when,
        assigned,
        &Limits::default(),
        checks,
    )
}

pub(crate) fn conditional_update_limited(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    resource: Value,
    query: &str,
    when: &Preconditions,
    limits: &Limits,
) -> Result<(Value, u16), FhirError> {
    conditional_update_in(
        tx,
        catalog,
        model,
        resource,
        query,
        when,
        None,
        limits,
        Checks::Now,
    )
}

#[allow(clippy::too_many_arguments)]
fn conditional_update_in(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    mut resource: Value,
    query: &str,
    when: &Preconditions,
    assigned: Option<&str>,
    limits: &Limits,
    checks: Checks,
) -> Result<(Value, u16), FhirError> {
    let found = search_ids_limited(tx, catalog, model, query, limits)?;
    match found.len() {
        0 => {
            when.check_absent(&format!(
                "the {} conditional update matched nothing",
                model.name
            ))?;
            if let Some(id) = resource.get("id").and_then(|value| value.as_str()) {
                if !catalog.update_create() {
                    return Err(update_as_create(model, id));
                }
                // The id is the client's to name, but only if nothing is using it: a resource
                // with that id that the query did not match is someone else's.
                let id = id.to_string();
                if tx.get(&model.tablet(), &id, &model.by_id())?.is_some() {
                    return Err(FhirError::Conflict(format!(
                        "{}/{id} exists but does not match the conditional update query",
                        model.name
                    )));
                }
                return update_with(tx, catalog, model, &id, resource, when, checks);
            }
            match assigned {
                Some(id) => {
                    resource["id"] = json!(id);
                    Ok((
                        create_with(tx, catalog, model, resource, IdPolicy::Keep, checks)?,
                        201,
                    ))
                }
                None => Ok((
                    create_with(tx, catalog, model, resource, IdPolicy::Assign, checks)?,
                    201,
                )),
            }
        }
        1 => update_with(tx, catalog, model, &found[0], resource, when, checks),
        _ => Err(FhirError::Precondition(format!(
            "{} conditional update matched {} resources",
            model.name,
            found.len()
        ))),
    }
}

/// Deletes the one resource that `query` finds, and says which it was.
pub(crate) fn conditional_delete(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    query: &str,
    when: &Preconditions,
) -> Result<String, FhirError> {
    conditional_delete_limited(tx, catalog, model, query, when, &Limits::default())
}

pub(crate) fn conditional_delete_limited(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    query: &str,
    when: &Preconditions,
    limits: &Limits,
) -> Result<String, FhirError> {
    let mut found = search_ids_limited(tx, catalog, model, query, limits)?;
    match found.len() {
        0 => {
            let missing = format!("{} conditional delete matched nothing", model.name);
            when.check_absent(&format!("the {missing}"))?;
            Err(FhirError::NotFound(missing))
        }
        1 => {
            let id = found.remove(0);
            delete(tx, catalog, model, &id, when)?;
            Ok(id)
        }
        _ => Err(FhirError::Precondition(format!(
            "{} conditional delete matched {} resources",
            model.name,
            found.len()
        ))),
    }
}

pub(crate) fn search_ids(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    query: &str,
) -> Result<Vec<String>, FhirError> {
    search_ids_limited(tx, catalog, model, query, &Limits::default())
}

/// The ids `query` matches among what `limits` let the caller find. A `query` with no search in it is
/// refused, and one that cannot be read: it would match every resource, or none, and the write that
/// rests on it would change the only one there is or make a second of one that is there.
pub(crate) fn search_ids_limited(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    query: &str,
    limits: &Limits,
) -> Result<Vec<String>, FhirError> {
    let mut params = crate::patch::parse_query(query);
    params.remove(crate::search::PATIENT_COMPARTMENT);
    if params.is_empty() {
        return Err(FhirError::Invalid(format!(
            "a conditional operation on {} needs a search, such as identifier=http://example.org|1",
            model.name
        )));
    }
    let unreadable = |text: &String| text.contains(char::REPLACEMENT_CHARACTER);
    if params
        .iter()
        .any(|(name, value)| unreadable(name) || unreadable(value))
    {
        return Err(FhirError::Invalid(format!(
            "the search of a conditional operation on {} is not UTF-8",
            model.name
        )));
    }
    if let Some(compartment) = &limits.compartment {
        params.insert(
            crate::search::PATIENT_COMPARTMENT.into(),
            compartment.clone(),
        );
    }
    let mut ids = matched_ids(&crate::search::search(tx, catalog, model, &params)?);
    if !limits.queries.is_empty() {
        let mut kept = Vec::with_capacity(ids.len());
        for id in ids {
            if crate::run::matches_any(tx, catalog, model, &id, &limits.queries)? {
                kept.push(id);
            }
        }
        ids = kept;
    }
    Ok(ids)
}

fn matched_ids(bundle: &Value) -> Vec<String> {
    let mut ids = Vec::new();
    for entry in bundle
        .get("entry")
        .and_then(|value| value.as_array())
        .into_iter()
        .flatten()
    {
        if entry
            .pointer("/search/mode")
            .and_then(|value| value.as_str())
            == Some("include")
        {
            continue;
        }
        if let Some(id) = entry
            .pointer("/resource/id")
            .and_then(|value| value.as_str())
        {
            ids.push(id.to_string());
        }
    }
    ids
}

fn parse_if_match(tag: &str) -> Result<Timestamp, FhirError> {
    tag_version(tag).ok_or_else(|| FhirError::Invalid(format!("invalid If-Match {tag}")))
}

#[cfg(test)]
mod reference_target_tests {
    use super::reject_target;
    use crate::catalog::ReferenceElement;

    #[test]
    fn generic_resource_target_accepts_concrete_fhir_types() {
        let generic = ReferenceElement {
            path: "subject".into(),
            min: 0,
            targets: vec!["Resource".into()],
        };
        assert!(reject_target(&generic, "Organization", "invalid reference").is_ok());
        assert!(reject_target(&generic, "Appointment", "invalid reference").is_ok());
        let patient = ReferenceElement {
            path: "subject".into(),
            min: 0,
            targets: vec!["Patient".into()],
        };
        assert!(reject_target(&patient, "Organization", "invalid reference").is_err());
    }
}
