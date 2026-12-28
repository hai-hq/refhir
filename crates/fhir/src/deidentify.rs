//! De-identified reads: a resource, a search or a live query answered with what identifies a
//! person taken out, and the clinical content kept.
//!
//! A [`DeidentifyPolicy`] decides, per resource type and element path, what is removed, masked
//! (replaced by a pseudonym that is the same for the same value within one request or one live
//! query, and different in another), generalised (a date to its year, an address to its state
//! and country) or kept. What it does not name is decided by the element's data type: a
//! `HumanName` or a `ContactPoint` is removed, an `Identifier` masked, an `Address` generalised,
//! free text (`string`, `markdown`, narrative, notes) removed unless the policy keeps it, and
//! extensions removed unless the policy keeps their url. A resource that was changed says so in
//! `meta.security` (`REDACTED`, `PSEUDED`) and `meta.tag` (`SUBSETTED`), the codes HL7 defines
//! for it.
//!
//! Resource ids and references are kept: an agent needs them to follow one resource to another.
//! An element's own id is masked, `meta.source` is removed, and a modifier extension the policy
//! does not keep keeps its url with the rest judged as any element. Dates other than the ones the
//! policy names are kept: a clinical record is read by when things happened.
//!
//! The engine applies it where a request asks for it (`_deidentify`) or the caller's token is
//! limited to it (the `deidentified` scope), to everything an operation returns: a read, a
//! search page and what it includes, a history, `$everything`, `$summary`, `$document`. A search
//! may not use a parameter that reads what the view hides, and an operation that would hand out
//! more than the view (a patient match, a form populated from the record, a signed card) is
//! refused.

use std::collections::{BTreeMap, BTreeSet};

use hmac::{Hmac, Mac};
use refhir_fhirpath::Model;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::Sha256;

use crate::catalog::Catalog;
use crate::error::FhirError;

/// The argument a client sends to ask for the de-identified view: `_deidentify=true`.
pub const DEIDENTIFY: &str = "_deidentify";

/// The argument the server puts on an operation to say which key its pseudonyms are made with:
/// one per request, or one per live query for as long as it is watched. It is the server's, never
/// the client's: a client that chose the key could work a pseudonym back to the value by trying
/// names until one gives the same pseudonym.
pub const PSEUDONYM_KEY: &str = "_pseudonymKey";

/// The scope that limits a token to the de-identified view, whatever its requests ask for.
pub const DEIDENTIFIED_SCOPE: &str = "deidentified";

/// The code system of the security labels and the tag a changed resource carries.
pub const OBSERVATION_VALUE: &str = "http://terminology.hl7.org/CodeSystem/v3-ObservationValue";

/// What is done to an element.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    /// Left out of the answer.
    Remove,
    /// Replaced by a pseudonym: the same for the same value within a request or a live query.
    Mask,
    /// Made less precise: a date to its year, an address to its state and country, an
    /// attachment to its type and size. What cannot be made less precise is removed.
    #[serde(alias = "generalize")]
    Generalise,
    /// Returned as it is stored, with everything below it.
    Keep,
}

/// What a policy says about one resource type.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TypePolicy {
    /// Element paths below the type (`birthDate`, `contact`, `item.answer.value`) and what is done
    /// to each. A repeated element (`QuestionnaireResponse.item.item`) is named by the path it
    /// repeats (`item`). A choice is named without its type (`deceased`, not `deceasedDateTime`).
    #[serde(default)]
    pub elements: BTreeMap<String, Action>,
    /// What is done to free text (`string` and `markdown` elements) the policy does not name:
    /// `remove` (the default) or `keep`.
    #[serde(default, alias = "free_text", skip_serializing_if = "Option::is_none")]
    pub free_text: Option<Action>,
    /// What is done to the extensions of this type the policy does not keep by url: `remove`
    /// (the default) or `keep`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extensions: Option<Action>,
}

/// What the de-identified view hides, and how. See the module documentation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeidentifyPolicy {
    /// What is done to an element of a data type wherever it appears (`HumanName`, `Address`),
    /// unless the policy names the element itself.
    #[serde(default)]
    pub data_types: BTreeMap<String, Action>,
    /// Rules for resource types.
    #[serde(default)]
    pub types: BTreeMap<String, TypePolicy>,
    /// Resource types returned as they are: definitions and other content about no one
    /// (`Questionnaire`, `ValueSet`).
    #[serde(default)]
    pub keep_types: BTreeSet<String>,
    /// Extensions kept wherever they appear, by url.
    #[serde(default)]
    pub keep_extensions: BTreeSet<String>,
}

/// How a server's configuration changes the built-in policy. Each part it gives replaces the
/// built-in one of the same name: a data type's action, one element's action, a type's free text
/// or extensions. `keepTypes` and `keepExtensions`, where given, replace the built-in lists.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PolicyOverride {
    #[serde(default, alias = "data_types")]
    pub data_types: BTreeMap<String, Action>,
    #[serde(default)]
    pub types: BTreeMap<String, TypePolicy>,
    #[serde(default, alias = "keep_types")]
    pub keep_types: Option<BTreeSet<String>>,
    #[serde(default, alias = "keep_extensions")]
    pub keep_extensions: Option<BTreeSet<String>>,
}

impl Default for DeidentifyPolicy {
    fn default() -> Self {
        Self::builtin()
    }
}

impl DeidentifyPolicy {
    /// The policy a server has unless its configuration changes it.
    pub fn builtin() -> Self {
        use Action::*;
        let data_types = [
            ("HumanName", Remove),
            ("ContactPoint", Remove),
            ("Address", Generalise),
            ("Identifier", Mask),
            ("Attachment", Generalise),
            ("Narrative", Remove),
            ("Annotation", Remove),
            ("Signature", Remove),
        ]
        .into_iter()
        .map(|(name, action)| (name.to_string(), action))
        .collect();
        let element = |pairs: &[(&str, Action)]| TypePolicy {
            elements: pairs
                .iter()
                .map(|(path, action)| (path.to_string(), *action))
                .collect(),
            ..TypePolicy::default()
        };
        let mut types = BTreeMap::new();
        types.insert(
            "Patient".to_string(),
            element(&[
                ("birthDate", Generalise),
                ("deceased", Generalise),
                ("photo", Remove),
                ("contact", Remove),
            ]),
        );
        types.insert(
            "RelatedPerson".to_string(),
            element(&[("birthDate", Generalise), ("photo", Remove)]),
        );
        types.insert(
            "Practitioner".to_string(),
            element(&[("birthDate", Generalise), ("photo", Remove)]),
        );
        // A file's bytes can be anything: a scanned letter, a photograph.
        types.insert("Binary".to_string(), element(&[("data", Remove)]));
        types.insert(
            "MedicationRequest".to_string(),
            element(&[("dosageInstruction.text", Keep)]),
        );
        types.insert(
            "QuestionnaireResponse".to_string(),
            element(&[("item.text", Keep), ("item.answer.value", Generalise)]),
        );
        let keep_types = [
            "ActivityDefinition",
            "CapabilityStatement",
            "CodeSystem",
            "CompartmentDefinition",
            "ConceptMap",
            "ImplementationGuide",
            "Library",
            "Measure",
            "Medication",
            "NamingSystem",
            "ObservationDefinition",
            "OperationDefinition",
            "OperationOutcome",
            "PlanDefinition",
            "Questionnaire",
            "SearchParameter",
            "SpecimenDefinition",
            "StructureDefinition",
            "StructureMap",
            "TerminologyCapabilities",
            "ValueSet",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        Self {
            data_types,
            types,
            keep_types,
            keep_extensions: BTreeSet::new(),
        }
    }

    /// The built-in policy with `change` applied; see [`PolicyOverride`].
    pub fn with_override(mut self, change: PolicyOverride) -> Result<Self, String> {
        for (name, action) in change.data_types {
            self.data_types.insert(name, action);
        }
        for (type_name, policy) in change.types {
            let current = self.types.entry(type_name.clone()).or_default();
            for (path, action) in policy.elements {
                current
                    .elements
                    .insert(normalise_path(&type_name, &path)?, action);
            }
            if policy.free_text.is_some() {
                current.free_text = policy.free_text;
            }
            if policy.extensions.is_some() {
                current.extensions = policy.extensions;
            }
        }
        if let Some(keep_types) = change.keep_types {
            self.keep_types = keep_types;
        }
        if let Some(keep_extensions) = change.keep_extensions {
            self.keep_extensions = keep_extensions;
        }
        self.check()?;
        Ok(self)
    }

    /// Refuse what the policy cannot mean: free text or extensions that are masked or
    /// generalised, which says nothing about how.
    fn check(&self) -> Result<(), String> {
        for (type_name, policy) in &self.types {
            for (name, action) in [
                ("freeText", policy.free_text),
                ("extensions", policy.extensions),
            ] {
                if matches!(action, Some(Action::Mask | Action::Generalise)) {
                    return Err(format!(
                        "de-identification policy for {type_name}: {name} is `remove` or `keep`"
                    ));
                }
            }
        }
        Ok(())
    }

    fn keeps_type(&self, type_name: &str) -> bool {
        self.keep_types.contains(type_name)
    }

    fn element_rule(&self, type_name: &str, path: &str) -> Option<Action> {
        self.types.get(type_name)?.elements.get(path).copied()
    }

    fn keeps_free_text(&self, type_name: &str) -> bool {
        self.types
            .get(type_name)
            .and_then(|policy| policy.free_text)
            == Some(Action::Keep)
    }

    fn keeps_extension(&self, type_name: &str, url: Option<&str>) -> bool {
        if self
            .types
            .get(type_name)
            .and_then(|policy| policy.extensions)
            == Some(Action::Keep)
        {
            return true;
        }
        url.is_some_and(|url| self.keep_extensions.contains(url))
    }
}

/// `Patient.deceased[x]` and `deceased[x]` are `deceased`.
fn normalise_path(type_name: &str, path: &str) -> Result<String, String> {
    let path = path.trim();
    let path = path
        .strip_prefix(type_name)
        .and_then(|rest| rest.strip_prefix('.'))
        .unwrap_or(path);
    let path = path.replace("[x]", "");
    if path.is_empty() || path.split('.').any(str::is_empty) {
        return Err(format!(
            "de-identification policy for {type_name}: `{path}` is not an element path"
        ));
    }
    Ok(path)
}

/// Whether `args` ask for the de-identified view, or the caller's scopes hold them to it.
pub(crate) fn requested(args: &Value, scopes: Option<&[String]>) -> Result<bool, FhirError> {
    if scopes.is_some_and(|scopes| scopes.iter().any(|scope| scope == DEIDENTIFIED_SCOPE)) {
        return Ok(true);
    }
    match args.get(DEIDENTIFY) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(flag)) => Ok(*flag),
        Some(Value::String(text)) => match text.as_str() {
            "true" | "" => Ok(true),
            "false" => Ok(false),
            other => Err(FhirError::Invalid(format!(
                "{DEIDENTIFY} is true or false, not `{other}`"
            ))),
        },
        Some(_) => Err(FhirError::Invalid(format!("{DEIDENTIFY} is true or false"))),
    }
}

/// A fresh pseudonym key, as hex, for an operation that asked for none.
pub fn new_pseudonym_key() -> String {
    let mut text = String::with_capacity(64);
    for _ in 0..2 {
        text.push_str(&uuid::Uuid::new_v4().simple().to_string());
    }
    text
}

/// The de-identified view of whole resources, for answers the engine does not make: the change
/// feed. The caller keeps the key, so a value has one pseudonym for as long as the key is kept.
pub struct ResourceDeidentifier<'a>(Deidentifier<'a>);

impl<'a> ResourceDeidentifier<'a> {
    pub fn new(catalog: &'a Catalog, key: String) -> Self {
        Self(Deidentifier::with_key(
            catalog.deidentify_policy(),
            catalog.path_model(),
            key,
        ))
    }

    pub fn apply(&self, resource: &mut Value) {
        self.0.apply(resource);
    }
}

/// Applies a policy to what an operation returns.
pub(crate) struct Deidentifier<'a> {
    policy: &'a DeidentifyPolicy,
    model: &'a Model,
    key: Vec<u8>,
    /// Birth dates in or before this year belong to someone of ninety or more, whose year alone
    /// is too rare to give (HIPAA Safe Harbor puts them in one category).
    oldest_year: i32,
}

/// What de-identifying a resource did to it, for the labels it is given.
#[derive(Default)]
struct Changes {
    removed: bool,
    masked: bool,
}

impl<'a> Deidentifier<'a> {
    pub(crate) fn new(catalog: &'a Catalog, args: &Value) -> Self {
        let key = args
            .get(PSEUDONYM_KEY)
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(new_pseudonym_key);
        Self::with_key(catalog.deidentify_policy(), catalog.path_model(), key)
    }

    pub(crate) fn with_key(policy: &'a DeidentifyPolicy, model: &'a Model, key: String) -> Self {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or(0);
        let (year, _, _) = refhir_fhirpath::civil_from_days((now / 86_400) as i64);
        Self {
            policy,
            model,
            key: key.into_bytes(),
            oldest_year: year - 90,
        }
    }

    /// De-identify what an operation returned: a resource, a Bundle of them (each entry, and a
    /// Bundle within one), or `Parameters` that carry them.
    pub(crate) fn apply(&self, value: &mut Value) {
        match value.get("resourceType").and_then(Value::as_str) {
            Some("Bundle") => self.bundle(value),
            Some("Parameters") => self.parameters(value),
            Some(_) => self.resource(value),
            None => {}
        }
    }

    /// A Bundle's own identifier and signature, each entry's resource and outcome, and the search
    /// a request entry carries in its url or `ifNoneExist`.
    fn bundle(&self, value: &mut Value) {
        let Some(object) = value.as_object_mut() else {
            return;
        };
        let mut changes = Changes::default();
        let walk = Walk {
            type_name: "Bundle",
            model_path: "Bundle".into(),
            rule_path: String::new(),
        };
        self.object(
            object,
            &walk,
            &mut changes,
            &[
                "resourceType",
                "id",
                "meta",
                "type",
                "timestamp",
                "total",
                "link",
                "entry",
            ],
        );
        for entry in object
            .get_mut("entry")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            if let Some(resource) = entry.get_mut("resource") {
                self.apply(resource);
            }
            if let Some(outcome) = entry.pointer_mut("/response/outcome") {
                self.apply(outcome);
            }
            if let Some(request) = entry.get_mut("request").and_then(Value::as_object_mut) {
                if request.remove("ifNoneExist").is_some() {
                    changes.removed = true;
                }
                if let Some(Value::String(url)) = request.get_mut("url") {
                    if let Some(at) = url.find('?') {
                        url.truncate(at);
                        changes.removed = true;
                    }
                }
            }
        }
        if changes.removed || changes.masked {
            label(object, &changes);
        }
    }

    /// Each parameter's resource and parts, and a `value[x]` of a complex type, judged by its
    /// type. A primitive value is an operation's own answer (a display, a message), and is kept.
    fn parameters(&self, value: &mut Value) {
        let walk = Walk {
            type_name: "Parameters",
            model_path: "Parameters.parameter".into(),
            rule_path: String::new(),
        };
        let mut changes = Changes::default();
        for parameter in value
            .get_mut("parameter")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            let Some(object) = parameter.as_object_mut() else {
                continue;
            };
            if let Some(resource) = object.get_mut("resource") {
                self.apply(resource);
            }
            if object.get("part").is_some() {
                let mut part = json!({"parameter": object["part"].take()});
                self.parameters(&mut part);
                object.insert("part".into(), part["parameter"].take());
            }
            let complex: Vec<String> = object
                .iter()
                .filter(|(name, value)| {
                    name.starts_with("value") && (value.is_object() || value.is_array())
                })
                .map(|(name, _)| name.clone())
                .collect();
            if complex.is_empty() {
                continue;
            }
            let mut values: Map<String, Value> = complex
                .iter()
                .filter_map(|name| Some((name.clone(), object.remove(name)?)))
                .collect();
            self.object(&mut values, &walk, &mut changes, &[]);
            object.extend(values);
        }
    }

    fn resource(&self, resource: &mut Value) {
        let Some(type_name) = resource
            .get("resourceType")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            return;
        };
        if self.policy.keeps_type(&type_name) {
            return;
        }
        let Some(object) = resource.as_object_mut() else {
            return;
        };
        let mut changes = Changes::default();
        if let Some(contained) = object.get_mut("contained").and_then(Value::as_array_mut) {
            for item in contained {
                self.resource(item);
            }
        }
        let walk = Walk {
            type_name: &type_name,
            model_path: type_name.clone(),
            rule_path: String::new(),
        };
        self.object(
            object,
            &walk,
            &mut changes,
            &["resourceType", "id", "contained"],
        );
        if changes.removed || changes.masked {
            label(object, &changes);
        }
    }

    /// De-identify the members of `object`, a node at `walk`, leaving the names in `skip` alone.
    fn object(
        &self,
        object: &mut Map<String, Value>,
        walk: &Walk<'_>,
        changes: &mut Changes,
        skip: &[&str],
    ) {
        let names: Vec<String> = object.keys().cloned().collect();
        for name in names {
            if skip.contains(&name.as_str()) || name.starts_with('_') {
                continue;
            }
            match name.as_str() {
                // An element's own id is a label the writer chose: it may say anything.
                "id" => {
                    self.mask_id(object, changes);
                    continue;
                }
                "extension" => {
                    self.extensions(object, walk.type_name, changes);
                    continue;
                }
                "modifierExtension" => {
                    self.modifier_extensions(object, walk.type_name, changes);
                    continue;
                }
                _ => {}
            }
            let element = walk.element(self.model, &name);
            let rule = self.policy.element_rule(walk.type_name, &element.rule_path);
            let mut value = object.remove(&name).unwrap_or(Value::Null);
            let kept = match rule {
                Some(action) => self.act(action, &mut value, &element, changes),
                None => self.default(&mut value, &element, changes),
            };
            let primitive_twin = format!("_{name}");
            if kept {
                object.insert(name, value);
                if let Some(mut twin) = object.remove(&primitive_twin) {
                    // A primitive's id and extensions sit beside it under `_name`.
                    if rule == Some(Action::Keep)
                        || self.element_extras(&mut twin, walk.type_name, changes)
                    {
                        object.insert(primitive_twin, twin);
                    }
                }
            } else {
                changes.removed = true;
                object.remove(&primitive_twin);
            }
        }
        // A primitive with no value carries only its `_name`, and a skipped one (`id`) is left
        // alone: their extensions are judged as any.
        let twins: Vec<String> = object
            .keys()
            .filter(|name| {
                name.starts_with('_')
                    && (!object.contains_key(&name[1..]) || skip.contains(&&name[1..]))
            })
            .cloned()
            .collect();
        for name in twins {
            if let Some(mut twin) = object.remove(&name) {
                if self.element_extras(&mut twin, walk.type_name, changes) {
                    object.insert(name, twin);
                }
            }
        }
    }

    /// Keep the extensions of a primitive's `_name` object that the policy keeps. Whether
    /// anything is left of it.
    fn element_extras(&self, twin: &mut Value, type_name: &str, changes: &mut Changes) -> bool {
        match twin {
            Value::Object(object) => {
                if object.contains_key("extension") {
                    self.extensions(object, type_name, changes);
                }
                let kept = object.keys().any(|name| name != "id");
                if kept {
                    self.mask_id(object, changes);
                } else if object.contains_key("id") {
                    changes.removed = true;
                }
                kept
            }
            Value::Array(items) => {
                for item in items.iter_mut() {
                    if !self.element_extras(item, type_name, changes) {
                        *item = Value::Null;
                    }
                }
                items.iter().any(|item| !item.is_null())
            }
            _ => false,
        }
    }

    fn mask_id(&self, object: &mut Map<String, Value>, changes: &mut Changes) {
        match object.get_mut("id") {
            Some(Value::String(text)) => {
                *text = self.pseudonym(text);
                changes.masked = true;
            }
            Some(_) => {
                object.remove("id");
                changes.removed = true;
            }
            None => {}
        }
    }

    /// A modifier extension the policy does not keep by url keeps its url, so a reader still sees
    /// that something changes the meaning. Its value and nested extensions are judged as any.
    fn modifier_extensions(
        &self,
        object: &mut Map<String, Value>,
        type_name: &str,
        changes: &mut Changes,
    ) {
        let walk = Walk {
            type_name,
            model_path: "Extension".into(),
            rule_path: String::new(),
        };
        let Some(Value::Array(items)) = object.get_mut("modifierExtension") else {
            object.remove("modifierExtension");
            changes.removed = true;
            return;
        };
        for item in items.iter_mut() {
            let url = item.get("url").and_then(Value::as_str);
            if self.policy.keeps_extension(type_name, url) {
                continue;
            }
            match item.as_object_mut() {
                Some(extension) => self.object(extension, &walk, changes, &["url"]),
                None => {
                    *item = Value::Null;
                    changes.removed = true;
                }
            }
        }
        items.retain(|item| !item.is_null());
    }

    /// `meta.source` names the system or person a resource came from. The rest is the server's
    /// record of the resource and codes.
    fn meta(&self, meta: &mut Map<String, Value>, walk: &Walk<'_>, changes: &mut Changes) {
        if meta.remove("source").is_some() {
            changes.removed = true;
        }
        meta.remove("_source");
        self.object(
            meta,
            walk,
            changes,
            &["versionId", "lastUpdated", "profile"],
        );
    }

    fn extensions(&self, object: &mut Map<String, Value>, type_name: &str, changes: &mut Changes) {
        let Some(Value::Array(items)) = object.remove("extension") else {
            changes.removed = true;
            return;
        };
        let before = items.len();
        let kept: Vec<Value> = items
            .into_iter()
            .filter(|item| {
                self.policy
                    .keeps_extension(type_name, item.get("url").and_then(Value::as_str))
            })
            .collect();
        if kept.len() != before {
            changes.removed = true;
        }
        if !kept.is_empty() {
            object.insert("extension".into(), Value::Array(kept));
        }
    }

    /// Apply `action` to `value`, an element at `element`. Whether anything of it is left.
    fn act(
        &self,
        action: Action,
        value: &mut Value,
        element: &Element,
        changes: &mut Changes,
    ) -> bool {
        match action {
            Action::Keep => true,
            Action::Remove => false,
            Action::Mask => {
                each_item(value, |item| self.mask(item, element));
                changes.masked = true;
                !is_empty(value)
            }
            Action::Generalise => {
                each_item(value, |item| self.generalise(item, element, changes));
                !is_empty(value)
            }
        }
    }

    /// What the policy does to an element it does not name: by its data type, and free text.
    fn default(&self, value: &mut Value, element: &Element, changes: &mut Changes) -> bool {
        if let Some(action) = element
            .fhir_type
            .as_deref()
            .and_then(|fhir_type| self.policy.data_types.get(fhir_type))
        {
            return self.act(*action, value, element, changes);
        }
        if element.fhir_type.as_deref() == Some("Meta") {
            let walk = element.walk();
            each_item(value, |item| {
                if let Value::Object(meta) = item {
                    self.meta(meta, &walk, changes);
                }
            });
            return !is_empty(value);
        }
        let free_text = match element.fhir_type.as_deref() {
            Some(fhir_type) => is_free_text(fhir_type),
            // What the model does not know is judged by what it holds: text could be anything.
            None => contains_text(value),
        };
        if free_text {
            if element.exempt_text || self.policy.keeps_free_text(element.type_name) {
                return true;
            }
            changes.removed = true;
            return false;
        }
        let walk = element.walk();
        each_item(value, |item| {
            if let Value::Object(object) = item {
                self.object(object, &walk, changes, &[]);
                if object.is_empty() {
                    *item = Value::Null;
                }
            }
        });
        !is_empty(value)
    }

    fn mask(&self, item: &mut Value, element: &Element) {
        match item {
            Value::String(text) => {
                if element.fhir_type.as_deref().is_some_and(is_temporal) {
                    *item = Value::Null;
                } else {
                    *text = self.pseudonym(text);
                }
            }
            Value::Object(object) if element.fhir_type.as_deref() == Some("Identifier") => {
                let value = object
                    .get("value")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                object.retain(|name, _| matches!(name.as_str(), "use" | "system" | "type"));
                if let Some(type_) = object.get_mut("type").and_then(Value::as_object_mut) {
                    type_.remove("text");
                    type_.remove("extension");
                }
                match value {
                    Some(value) => {
                        object.insert("value".into(), Value::String(self.pseudonym(&value)));
                    }
                    None => *item = Value::Null,
                }
            }
            Value::Object(object) => {
                object.remove("extension");
                for (name, member) in object.iter_mut() {
                    if matches!(name.as_str(), "system" | "use" | "code" | "url" | "id") {
                        continue;
                    }
                    self.mask_strings(member);
                }
            }
            // A number or a flag has no pseudonym of its kind.
            Value::Number(_) | Value::Bool(_) => *item = Value::Null,
            _ => {}
        }
    }

    fn mask_strings(&self, value: &mut Value) {
        match value {
            Value::String(text) => *text = self.pseudonym(text),
            Value::Array(items) => items.iter_mut().for_each(|item| self.mask_strings(item)),
            Value::Object(object) => {
                object.remove("extension");
                object
                    .values_mut()
                    .for_each(|member| self.mask_strings(member));
            }
            _ => {}
        }
    }

    fn generalise(&self, item: &mut Value, element: &Element, changes: &mut Changes) {
        let fhir_type = element.fhir_type.as_deref();
        match item {
            Value::String(text) if fhir_type.is_none_or(is_temporal) => {
                changes.removed = true;
                // An instant has no form that is only a year.
                if fhir_type == Some("instant") {
                    *item = Value::Null;
                    return;
                }
                let Some(year) = text.get(..4).and_then(|year| year.parse::<i32>().ok()) else {
                    *item = Value::Null;
                    return;
                };
                if element.name == "birthDate" && year <= self.oldest_year {
                    *item = Value::Null;
                    return;
                }
                *text = format!("{year:04}");
            }
            Value::Object(object) if matches!(fhir_type, Some("Address" | "Attachment")) => {
                let keep: &[&str] = if fhir_type == Some("Address") {
                    &["use", "type", "state", "country"]
                } else {
                    &["contentType", "language", "size", "creation"]
                };
                let before = object.len();
                object.retain(|name, _| keep.contains(&name.as_str()));
                if object.len() != before {
                    changes.removed = true;
                }
                if object.is_empty() {
                    *item = Value::Null;
                }
            }
            // The rest has no less precise form: it is judged as the policy judges its type.
            other => {
                let mut value = other.take();
                let kept = self.default(&mut value, element, changes);
                *other = if kept { value } else { Value::Null };
            }
        }
    }

    fn pseudonym(&self, value: &str) -> String {
        let mut mac =
            <Hmac<Sha256> as Mac>::new_from_slice(&self.key).expect("hmac accepts any key length");
        mac.update(value.as_bytes());
        let digest = mac.finalize().into_bytes();
        let mut text = String::from("pseudonym-");
        for byte in &digest[..12] {
            text.push_str(&format!("{byte:02x}"));
        }
        text
    }

    /// Whether a search on `path` (below `type_name`, read as `cast` where a cast narrows it)
    /// would find resources by what the de-identified view hides.
    pub(crate) fn path_hidden(&self, type_name: &str, path: &str, cast: Option<&str>) -> bool {
        if self.policy.keeps_type(type_name) {
            return false;
        }
        let mut walk = Walk {
            type_name,
            model_path: type_name.to_string(),
            rule_path: String::new(),
        };
        let segments: Vec<&str> = path.split('.').collect();
        for (position, segment) in segments.iter().enumerate() {
            if *segment == "source" && position > 0 && segments[position - 1] == "meta" {
                return true;
            }
            match *segment {
                "id" if position == 0 => return false,
                "id" => return true,
                "extension" => return !self.policy.keeps_extension(type_name, None),
                "modifierExtension" => return !self.policy.keeps_extension(type_name, None),
                _ => {}
            }
            let mut element = walk.element(self.model, segment);
            let last = position + 1 == segments.len();
            if last {
                if let Some(cast) = cast {
                    element.fhir_type = Some(cast.to_string());
                    element.choice_types = vec![cast.to_string()];
                }
            }
            match self.policy.element_rule(type_name, &element.rule_path) {
                Some(Action::Keep) => return false,
                Some(_) => return true,
                None => {}
            }
            let types = if element.choice_types.is_empty() {
                element.fhir_type.iter().cloned().collect::<Vec<_>>()
            } else {
                element.choice_types.clone()
            };
            if types.is_empty() {
                return true;
            }
            for fhir_type in &types {
                if self
                    .policy
                    .data_types
                    .get(fhir_type)
                    .is_some_and(|action| *action != Action::Keep)
                {
                    return true;
                }
                if is_free_text(fhir_type)
                    && !element.exempt_text
                    && !self.policy.keeps_free_text(type_name)
                {
                    return true;
                }
                // What a search on a whole backbone element reads is not known here.
                if last && matches!(fhir_type.as_str(), "BackboneElement" | "Element") {
                    return true;
                }
            }
            walk = element.walk();
        }
        false
    }
}

/// Where the walk is: the resource type the policy's rules are for, where the model knows the
/// node's members (`Patient`, or a data type such as `HumanName` once it is inside one), and the
/// path below the resource the policy names elements by.
struct Walk<'a> {
    type_name: &'a str,
    model_path: String,
    rule_path: String,
}

/// An element met on a walk.
struct Element<'a> {
    type_name: &'a str,
    /// The element's name in the JSON, or its choice's base (`deceased` for `deceasedDateTime`).
    name: String,
    /// Its path below the resource, as a policy names it.
    rule_path: String,
    /// Its type: the one its name gives for a choice, the first the model lists otherwise.
    fhir_type: Option<String>,
    /// Every type a choice may be, for a search that does not narrow it.
    choice_types: Vec<String>,
    /// Where the model knows its members.
    child_path: String,
    /// Text that names a code or a unit, not something said about a person.
    exempt_text: bool,
}

impl<'a> Walk<'a> {
    fn element(&self, model: &Model, name: &str) -> Element<'a> {
        let parent = model.canonical(&self.model_path).to_string();
        let (base, fhir_type, choice_types) =
            if model.known_child(&parent, name) && model.choice_path(&parent, name).is_none() {
                let path = format!("{parent}.{name}");
                (
                    name.to_string(),
                    model.element_types(&path).first().cloned(),
                    Vec::new(),
                )
            } else if let Some(choice) = model.choice_path(&parent, name) {
                // The choice by its base name, as a search names it: it may be any of its types.
                (
                    name.to_string(),
                    None,
                    model.element_types(&choice).to_vec(),
                )
            } else if let Some((base, choice)) = choice_of(model, &parent, name) {
                let types = model.element_types(&choice).to_vec();
                let suffix = &name[base.len()..];
                let fhir_type = types
                    .iter()
                    .find(|candidate| candidate.eq_ignore_ascii_case(suffix))
                    .cloned();
                (base, fhir_type, types)
            } else {
                (name.to_string(), None, Vec::new())
            };
        // Inside a choice the members are those of the type its name gives.
        let child_path = match &fhir_type {
            Some(chosen) if !choice_types.is_empty() => chosen.clone(),
            _ => model.child_path(&parent, &base).to_string(),
        };
        // Inside a resource the policy's path follows the model's, so a repeated element is named
        // by the one it repeats; inside a data type it follows the JSON.
        let rule_path =
            if parent == self.type_name || parent.starts_with(&format!("{}.", self.type_name)) {
                let element_path = format!("{parent}.{base}");
                let canonical = model.canonical(&element_path);
                let canonical = canonical.strip_suffix("[x]").unwrap_or(canonical);
                canonical
                    .strip_prefix(self.type_name)
                    .and_then(|rest| rest.strip_prefix('.'))
                    .unwrap_or(&base)
                    .to_string()
            } else if self.rule_path.is_empty() {
                base.clone()
            } else {
                format!("{}.{base}", self.rule_path)
            };
        let parent_type = parent.rsplit('.').next().unwrap_or(&parent);
        let exempt_text = match base.as_str() {
            "display" | "version" => model.is_a(parent_type, "Coding") || parent_type == "Coding",
            "unit" => model.is_a(parent_type, "Quantity") || parent_type == "Quantity",
            "data" => parent_type == "SampledData",
            // A literal reference points at a server id, which the view keeps.
            "reference" => model.is_a(parent_type, "Reference") || parent_type == "Reference",
            "linkId" => true,
            _ => false,
        };
        Element {
            type_name: self.type_name,
            name: base,
            rule_path,
            fhir_type,
            choice_types,
            child_path,
            exempt_text,
        }
    }
}

impl<'a> Element<'a> {
    fn walk(&self) -> Walk<'a> {
        Walk {
            type_name: self.type_name,
            model_path: self.child_path.clone(),
            rule_path: self.rule_path.clone(),
        }
    }
}

/// The choice `name` is a form of at `parent` (`valueQuantity` of `Observation.value[x]`), as its
/// base name and the model's path of the choice.
fn choice_of(model: &Model, parent: &str, name: &str) -> Option<(String, String)> {
    for (position, character) in name.char_indices().skip(1) {
        if !character.is_ascii_uppercase() {
            continue;
        }
        let base = &name[..position];
        if let Some(path) = model.choice_path(parent, base) {
            return Some((base.to_string(), path));
        }
    }
    None
}

/// Text, and bytes, which can hold anything.
fn is_free_text(fhir_type: &str) -> bool {
    matches!(
        fhir_type,
        "string" | "markdown" | "xhtml" | "base64Binary" | "http://hl7.org/fhirpath/System.String"
    )
}

fn is_temporal(fhir_type: &str) -> bool {
    matches!(fhir_type, "date" | "dateTime" | "instant")
}

fn contains_text(value: &Value) -> bool {
    match value {
        Value::String(_) => true,
        Value::Array(items) => items.iter().any(contains_text),
        _ => false,
    }
}

/// Run `apply` on `value`, or on each item of it when it repeats, and drop what it empties.
fn each_item(value: &mut Value, mut apply: impl FnMut(&mut Value)) {
    match value {
        Value::Array(items) => {
            for item in items.iter_mut() {
                apply(item);
            }
            items.retain(|item| !item.is_null());
        }
        other => apply(other),
    }
}

fn is_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Array(items) => items.is_empty(),
        Value::Object(object) => object.is_empty(),
        _ => false,
    }
}

/// Say on the resource what was done to it.
fn label(resource: &mut Map<String, Value>, changes: &Changes) {
    let meta = resource
        .entry("meta")
        .or_insert_with(|| Value::Object(Map::new()));
    let Some(meta) = meta.as_object_mut() else {
        return;
    };
    let mut security = Vec::new();
    if changes.removed {
        security.push(("REDACTED", "redacted"));
    }
    if changes.masked {
        security.push(("PSEUDED", "pseudonymized"));
    }
    for (code, display) in security {
        add_coding(meta, "security", code, display);
    }
    add_coding(meta, "tag", "SUBSETTED", "subsetted");
}

pub(crate) fn add_coding(meta: &mut Map<String, Value>, list: &str, code: &str, display: &str) {
    let items = meta.entry(list).or_insert_with(|| Value::Array(Vec::new()));
    let Some(items) = items.as_array_mut() else {
        return;
    };
    let present = items.iter().any(|item| {
        item.get("system").and_then(Value::as_str) == Some(OBSERVATION_VALUE)
            && item.get("code").and_then(Value::as_str) == Some(code)
    });
    if !present {
        items.push(json!({"system": OBSERVATION_VALUE, "code": code, "display": display}));
    }
}

/// The operations the de-identified view answers, and how. `Refused` names why.
pub(crate) enum Gate {
    /// Run, and de-identify what it returns.
    Answer,
    /// A search: its parameters are checked first.
    Search,
    Refused(String),
}

/// Whether an operation can be answered in the de-identified view. `with_resource` says whether
/// the operation was sent a resource, rather than told to use a stored one.
pub(crate) fn gate(type_name: &str, op: &str, with_resource: bool) -> Gate {
    match op {
        "read" | "vread" | "history" | "$everything" | "$summary" | "$document" | "$meta"
        | "delete" => Gate::Answer,
        // Terminology is about codes, not people.
        "$expand" | "$expandability" | "$validate-code" | "$lookup" | "$translate"
        | "$subsumes" => Gate::Answer,
        // What validation says of a stored resource quotes what it holds; of one sent, only what
        // the caller sent.
        "$validate" if with_resource => Gate::Answer,
        // A Subscription would send what it finds as it is stored, outside this view.
        "create" | "update" | "patch" if type_name == "Subscription" => Gate::Refused(
            "a Subscription sends resources as they are stored, so it cannot be written in the \
             de-identified view"
                .into(),
        ),
        // A change is checked against what the view hides before it is made (`check_change`).
        "create" | "update" | "patch" => Gate::Answer,
        "search" => Gate::Search,
        _ => Gate::Refused(format!(
            "{type_name}/{op} is not available in the de-identified view: it would find or \
             return what the view hides"
        )),
    }
}

/// Refuse a change in the de-identified view that would overwrite what the view hides: an update
/// or a patch of a resource the view does not show whole, since what the caller sends was made
/// from what they saw.
pub(crate) fn check_change(
    deidentifier: &Deidentifier<'_>,
    stored: &Value,
    type_name: &str,
) -> Result<(), FhirError> {
    let mut seen = stored.clone();
    deidentifier.apply(&mut seen);
    if &seen == stored {
        return Ok(());
    }
    Err(FhirError::Forbidden(format!(
        "this {type_name} has elements the de-identified view hides, so it cannot be changed \
         from that view: what is sent would replace what was not seen"
    )))
}

/// Refuse a search in the de-identified view whose parameters read what the view hides.
pub(crate) fn check_search(
    deidentifier: &Deidentifier<'_>,
    catalog: &Catalog,
    type_name: &str,
    params: &BTreeMap<String, String>,
) -> Result<(), FhirError> {
    for (name, value) in params {
        check_search_param(deidentifier, catalog, type_name, name, value)?;
    }
    Ok(())
}

/// The parameters that read nothing a de-identified view hides: they control the page, or read
/// what the server records about a resource.
const OPEN_PARAMS: &[&str] = &[
    "_id",
    "_lastUpdated",
    "_tag",
    "_profile",
    "_security",
    "_count",
    "_offset",
    "_summary",
    "_elements",
    "_total",
    "_format",
    "_contained",
    "_containedType",
    "_include",
    "_revinclude",
    "_include:iterate",
    "_revinclude:iterate",
    "_pretty",
    "_list",
    DEIDENTIFY,
];

fn check_search_param(
    deidentifier: &Deidentifier<'_>,
    catalog: &Catalog,
    type_name: &str,
    name: &str,
    value: &str,
) -> Result<(), FhirError> {
    if OPEN_PARAMS.contains(&name) {
        return Ok(());
    }
    let links = name.matches('.').count() + name.matches("_has:").count();
    if links > crate::search::MAX_CHAIN_LINKS {
        return Err(FhirError::Invalid(format!(
            "search parameter {name} has more than {} chain or _has links",
            crate::search::MAX_CHAIN_LINKS
        )));
    }
    if name == "_sort" {
        for key in value.split(',') {
            let key = key.trim().trim_start_matches('-');
            if !key.is_empty() {
                check_param(deidentifier, catalog, type_name, key, None)?;
            }
        }
        return Ok(());
    }
    if name == "_filter" {
        let filter = crate::search::parse_filter(value).map_err(FhirError::Invalid)?;
        let mut comparisons = Vec::new();
        crate::search::filter_comparisons(&filter, &mut comparisons);
        for (param, _, _) in comparisons {
            check_param(deidentifier, catalog, type_name, param, None)?;
        }
        return Ok(());
    }
    if let Some(rest) = name.strip_prefix("_has:") {
        let mut parts = rest.split(':');
        let (Some(other), Some(_reference), Some(param)) =
            (parts.next(), parts.next(), parts.next())
        else {
            return Ok(());
        };
        return check_param(deidentifier, catalog, other, param, parts.next());
    }
    // A chain: `subject:Patient.name`, `general-practitioner.organization.name`.
    if let Some((head, tail)) = name.split_once('.') {
        let (param, target) = match head.split_once(':') {
            Some((param, target)) => (param, Some(target)),
            None => (head, None),
        };
        check_param(deidentifier, catalog, type_name, param, None)?;
        let targets: Vec<String> = match target {
            Some(target) => vec![target.to_string()],
            None => catalog
                .get(type_name)
                .ok()
                .and_then(|model| model.ready_param(param))
                .map(|param| param.extractor.targets().to_vec())
                .unwrap_or_default(),
        };
        for target in targets {
            if catalog.contains(&target) {
                check_search_param(deidentifier, catalog, &target, tail, value)?;
            }
        }
        return Ok(());
    }
    // `name:exact`, or `subject:Patient`, whose "modifier" is a type and searches nothing more.
    let (param, modifier) = match name.split_once(':') {
        Some((param, modifier)) => (param, (!catalog.contains(modifier)).then_some(modifier)),
        None => (name, None),
    };
    check_param(deidentifier, catalog, type_name, param, modifier)
}

fn check_param(
    deidentifier: &Deidentifier<'_>,
    catalog: &Catalog,
    type_name: &str,
    param: &str,
    modifier: Option<&str>,
) -> Result<(), FhirError> {
    let refused = |why: &str| {
        FhirError::Forbidden(format!(
            "search parameter {param} of {type_name} {why}, so it cannot be used in the \
             de-identified view"
        ))
    };
    if OPEN_PARAMS.contains(&param) {
        return Ok(());
    }
    // `:text` searches the words of a code's display and text.
    if modifier == Some("text") {
        return Err(refused("with :text searches free text"));
    }
    if matches!(param, "_text" | "_content" | "_query") {
        return Err(refused("searches free text"));
    }
    let Ok(model) = catalog.get(type_name) else {
        return Ok(());
    };
    let Some(search_param) = model.ready_param(param) else {
        // The search says it has no such parameter.
        return Ok(());
    };
    let Some(paths) = search_param.extractor.read_paths(type_name) else {
        return Err(refused("reads elements that cannot be told apart"));
    };
    for (path, cast) in paths {
        if deidentifier.path_hidden(type_name, &path, cast.as_deref()) {
            return Err(refused(&format!(
                "reads {type_name}.{path}, which the view hides"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_override_replaces_the_parts_it_names() {
        let change: PolicyOverride = serde_json::from_value(json!({
            "dataTypes": {"Address": "remove"},
            "types": {
                "Patient": {"elements": {"Patient.birthDate": "remove", "gender": "mask"}},
                "Observation": {"freeText": "keep"}
            },
            "keepTypes": ["Questionnaire"]
        }))
        .unwrap();
        let policy = DeidentifyPolicy::builtin().with_override(change).unwrap();
        assert_eq!(policy.data_types["Address"], Action::Remove);
        assert_eq!(policy.data_types["HumanName"], Action::Remove);
        let patient = &policy.types["Patient"];
        assert_eq!(patient.elements["birthDate"], Action::Remove);
        assert_eq!(patient.elements["gender"], Action::Mask);
        assert_eq!(patient.elements["contact"], Action::Remove);
        assert!(policy.keeps_free_text("Observation"));
        assert!(!policy.keeps_type("ValueSet"));
    }

    #[test]
    fn free_text_is_kept_or_removed_only() {
        let change: PolicyOverride =
            serde_json::from_value(json!({"types": {"Observation": {"freeText": "mask"}}}))
                .unwrap();
        assert!(DeidentifyPolicy::builtin().with_override(change).is_err());
    }

    #[test]
    fn the_deidentify_argument_is_a_flag() {
        assert!(requested(&json!({"_deidentify": "true"}), None).unwrap());
        assert!(!requested(&json!({"_deidentify": "false"}), None).unwrap());
        assert!(requested(&json!({}), Some(&["deidentified".to_string()])).unwrap());
        assert!(requested(&json!({"_deidentify": "maybe"}), None).is_err());
    }
}
