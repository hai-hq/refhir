use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use refhir_fhirpath::{Error, ErrorKind, Host, Value};
use serde_json::{Map, Value as Json};

use crate::outcome::{Issue, Outcome, Severity};
use crate::primitive::{check_primitive, is_primitive, type_suffix};
use crate::schema::{Cardinality, DiscriminatorKind, ElementDef, Native, Schema, Structure};
use crate::slice::{self, pattern_match};
use crate::terminology::{CodeDescription, Judgement, TermAnswer, Terminology};

const INFRASTRUCTURE: &[&str] = &[
    "resourceType",
    "id",
    "meta",
    "implicitRules",
    "language",
    "text",
    "contained",
    "extension",
    "modifierExtension",
];

/// Where the walker is, in both coordinate systems. `element` is the snapshot path the walk is
/// working from (`Extension`, `Basic.extension`); `instance` is the FHIRPath of the node in the
/// resource being validated (`Basic.extension[0]`). Issues arrive carrying element paths; the
/// innermost frame whose element path they start with turns them into instance paths.
struct Frame {
    element: String,
    instance: String,
}

struct FrameGuard<'a> {
    frames: &'a RefCell<Vec<Frame>>,
}

impl Drop for FrameGuard<'_> {
    fn drop(&mut self) {
        self.frames.borrow_mut().pop();
    }
}

struct State<'a> {
    schema: &'a Schema,
    terms: &'a dyn Terminology,
    host: &'a dyn Host,
    issues: RefCell<Vec<Issue>>,
    /// What has been said already, so a finding reached twice is said once.
    reported: RefCell<HashSet<String>>,
    depth: Cell<usize>,
    frames: RefCell<Vec<Frame>>,
    /// An invariant is copied into the snapshot of every element of its type, so the element
    /// and the datatype it is walked as both carry it. Evaluated once per node.
    evaluated: RefCell<HashSet<(String, Arc<str>)>>,
}

const CORE_STRUCTURE: &str = "http://hl7.org/fhir/StructureDefinition/";

pub fn validate(
    instance: &Json,
    profiles: &[String],
    schema: &Schema,
    terms: &dyn Terminology,
    host: &dyn Host,
) -> Outcome {
    let term_host = TermHost { inner: host, terms };
    let state = State {
        schema,
        terms,
        host: &term_host,
        issues: RefCell::new(Vec::new()),
        reported: RefCell::new(HashSet::new()),
        depth: Cell::new(0),
        frames: RefCell::new(Vec::new()),
        evaluated: RefCell::new(HashSet::new()),
    };
    state.resource(instance, instance, profiles);
    Outcome {
        issues: state.issues.into_inner(),
    }
}

impl State<'_> {
    /// A frame for `element` at the current instance node. Dropped when the node is done.
    fn frame(&self, element: &str, instance: Option<String>) -> FrameGuard<'_> {
        let instance = instance.unwrap_or_else(|| {
            self.frames
                .borrow()
                .last()
                .map(|frame| frame.instance.clone())
                .unwrap_or_else(|| element.to_string())
        });
        self.frames.borrow_mut().push(Frame {
            element: element.to_string(),
            instance,
        });
        FrameGuard {
            frames: &self.frames,
        }
    }

    /// The child of the current node named `segment`, with `[index]` when the element repeats.
    fn child_instance(&self, segment: &str) -> String {
        match self.frames.borrow().last() {
            Some(frame) => format!("{}.{segment}", frame.instance),
            None => segment.to_string(),
        }
    }

    fn locate(&self, expression: String) -> String {
        let frames = self.frames.borrow();
        if expression.is_empty() {
            return frames
                .last()
                .map(|frame| frame.instance.clone())
                .unwrap_or(expression);
        }
        for frame in frames.iter().rev() {
            if expression == frame.element {
                return frame.instance.clone();
            }
            if let Some(rest) = expression.strip_prefix(frame.element.as_str()) {
                if rest.starts_with('.') {
                    return format!("{}{rest}", frame.instance);
                }
            }
        }
        expression
    }

    fn resource(&self, instance: &Json, root: &Json, profiles: &[String]) {
        let Some(type_name) = instance
            .get("resourceType")
            .and_then(|value| value.as_str())
        else {
            self.issue(Severity::Error, "structure", "resourceType is required", "");
            return;
        };
        let mut urls = Vec::new();
        if let Some(structure) = self.schema.base_type(type_name) {
            urls.push(structure.url.clone());
        }
        let stated = if profiles.is_empty() {
            profile_urls(instance)
        } else {
            profiles.to_vec()
        };
        for url in stated {
            if !urls.iter().any(|existing| existing == &url) {
                urls.push(url);
            }
        }
        if urls.is_empty() {
            self.issue(
                Severity::Error,
                "not-found",
                format!("unknown resource type {type_name}"),
                type_name,
            );
            return;
        }
        for url in urls {
            let Some(structure) = self.schema.structure(&url) else {
                self.issue(
                    Severity::Error,
                    "not-found",
                    format!("unknown profile {url}"),
                    type_name,
                );
                continue;
            };
            if structure.type_name != type_name && structure.kind == "resource" {
                self.issue(
                    Severity::Error,
                    "structure",
                    format!("profile {url} is not a {type_name}"),
                    type_name,
                );
                continue;
            }
            let root_path = structure.root_path().to_string();
            self.walk_object(instance, &structure, &root_path, root, instance);
        }
    }

    fn walk_object(
        &self,
        value: &Json,
        structure: &Structure,
        path: &str,
        root: &Json,
        resource: &Json,
    ) {
        let _frame = self.frame(path, None);
        if self.depth.get() > 64 {
            self.issue(
                Severity::Error,
                "too-costly",
                "validation nesting is too deep",
                path,
            );
            return;
        }
        let Some(object) = value.as_object() else {
            self.issue(Severity::Error, "structure", "expected an object", path);
            return;
        };
        if let Some(element) = structure.base_element(path) {
            self.constraints(element, value, path, root, resource);
        }
        let children = structure.direct_children(path);
        let mut used: Vec<&str> = Vec::new();
        for &element in &children {
            let name = child_name(&element.path);
            if name == "contained" {
                used.push("contained");
                self.contained(object.get("contained"), element, root);
                continue;
            }
            self.child(object, element, name, structure, root, resource, &mut used);
        }
        let closed = !children.is_empty();
        for key in object.keys() {
            if !closed
                || used.iter().any(|name| name == key)
                || key.starts_with('_')
                || INFRASTRUCTURE.contains(&key.as_str())
            {
                continue;
            }
            self.issue(
                Severity::Error,
                "structure",
                format!("unknown element {key}"),
                format!("{path}.{key}"),
            );
        }
        if object.contains_key("extension") && !used.contains(&"extension") {
            self.extensions(object.get("extension"), path, false, root, resource);
        }
        if object.contains_key("modifierExtension") && !used.contains(&"modifierExtension") {
            self.extensions(object.get("modifierExtension"), path, true, root, resource);
        }
        if object.contains_key("contained") && !used.contains(&"contained") {
            self.contained(object.get("contained"), &bare_contained(path), root);
        }
    }

    /// One child element of an object: the keys that hold it (a choice type is held under a key
    /// per type), how many values it has, and each value in turn. `used` collects the keys, so
    /// the caller can tell which keys of the object no element accounts for.
    // Part of the validator's recursive walk: the arguments are the state it carries down.
    #[allow(clippy::too_many_arguments)]
    fn child<'o>(
        &self,
        object: &'o serde_json::Map<String, Json>,
        element: &ElementDef,
        name: &'o str,
        structure: &Structure,
        root: &Json,
        resource: &Json,
        used: &mut Vec<&'o str>,
    ) {
        if element.path.ends_with("[x]") {
            let base = name.trim_end_matches("[x]");
            let matches = choice_entries(object, base, element);
            used.extend(matches.iter().map(|(key, _)| *key));
            self.cardinality(element, matches.len(), &element.path);
            if matches.len() > 1 {
                self.issue(
                    Severity::Error,
                    "structure",
                    format!("choice {base} has more than one value"),
                    &element.path,
                );
            }
            for &(key, type_code) in &matches {
                if let Some(item) = object.get(key) {
                    let underscore = underscored(object, key);
                    self.repetitions(
                        item,
                        element,
                        structure,
                        root,
                        resource,
                        Some(type_code),
                        underscore,
                    );
                }
            }
            return;
        }
        used.push(name);
        let underscore = underscored(object, name);
        match object.get(name) {
            Some(item) => {
                self.repetitions(item, element, structure, root, resource, None, underscore)
            }
            None if underscore.is_some() => self.repetitions(
                &Json::Null,
                element,
                structure,
                root,
                resource,
                None,
                underscore,
            ),
            None => {
                self.cardinality(element, 0, &element.path);
                // With no value at all, a slice a profile requires is missing too.
                self.slice_cardinalities(element, structure, &HashMap::new());
            }
        }
    }

    // Part of the validator's recursive walk: the arguments are the state it carries down.
    #[allow(clippy::too_many_arguments)]
    fn repetitions(
        &self,
        value: &Json,
        element: &ElementDef,
        structure: &Structure,
        root: &Json,
        resource: &Json,
        choice_type: Option<&str>,
        underscore: Option<&Json>,
    ) {
        let items = match value {
            Json::Array(items) => items.iter().collect::<Vec<_>>(),
            other => vec![other],
        };
        self.cardinality(element, items.len(), &element.path);
        if element.max == Cardinality::One && value.is_array() && items.len() > 1 {
            self.issue(
                Severity::Error,
                "structure",
                format!("{} must not repeat", element.path),
                &element.path,
            );
        }
        if !matches!(element.max, Cardinality::One | Cardinality::Zero)
            && !value.is_array()
            && !items.is_empty()
        {
            self.issue(
                Severity::Error,
                "structure",
                format!("{} must be an array", element.path),
                &element.path,
            );
        }
        let ordered = element
            .slicing
            .as_ref()
            .is_some_and(|slicing| slicing.ordered);
        let mut seen_order: Option<usize> = None;
        // How many items each slice took, by its index in the structure.
        let mut taken: HashMap<usize, usize> = HashMap::new();
        let name = child_name(&element.path);
        let key = match choice_type {
            Some(code) => format!("{}{}", name.trim_end_matches("[x]"), type_suffix(code)),
            None => name.to_string(),
        };
        let indexed = value.is_array() || underscore.is_some_and(|extra| extra.is_array());
        for (index, item) in items.iter().enumerate() {
            let segment = if indexed {
                format!("{key}[{index}]")
            } else {
                key.clone()
            };
            let _frame = self.frame(&element.path, Some(self.child_instance(&segment)));
            let extra = sibling_at(underscore, index);
            if item.is_null() {
                let focus = extra.cloned().unwrap_or(Json::Null);
                self.constraints(element, &focus, &element.path, root, resource);
                self.primitive_extensions(extra, &element.path, root, resource);
                continue;
            }
            if element.slicing.is_some() {
                if let Some((index, slice)) = slice::assign(item, structure, element) {
                    *taken.entry(index).or_default() += 1;
                    if ordered {
                        if let Some(previous) = seen_order {
                            if index < previous {
                                self.issue(
                                    Severity::Error,
                                    "structure",
                                    format!("{} slices are out of order", element.path),
                                    &element.path,
                                );
                            }
                        }
                        seen_order = Some(index);
                    }
                    self.one(item, slice, structure, root, resource, choice_type);
                    self.primitive_extensions(extra, &slice.path, root, resource);
                    let children = structure.slice_children(index);
                    if !children.is_empty() {
                        self.apply_children(item, structure, &children, root, resource);
                    }
                    continue;
                }
                if slice::rules_reject_unmatched(element) {
                    self.issue(
                        Severity::Error,
                        "structure",
                        format!("{} does not match a closed slice", element.path),
                        &element.path,
                    );
                    continue;
                }
            }
            self.one(item, element, structure, root, resource, choice_type);
            self.primitive_extensions(extra, &element.path, root, resource);
        }
        self.slice_cardinalities(element, structure, &taken);
    }

    /// What a profile asks of each slice of `element`: how many items it must have, and may have.
    /// `taken` says how many each got, by its index in the structure; a slice that got none is
    /// missing, which is how a required one is found.
    fn slice_cardinalities(
        &self,
        element: &ElementDef,
        structure: &Structure,
        taken: &HashMap<usize, usize>,
    ) {
        let Some(slicing) = &element.slicing else {
            return;
        };
        // A slice is told apart by what its discriminators name, and only some can be decided from
        // the content alone: a value, a pattern, a type, whether it exists. One that goes by a
        // profile (which this validator reads as what the resource says of itself, where the
        // profile asks what it conforms to) or by a function (`resolve()`) cannot be counted, and
        // says nothing rather than that a slice is missing which is there.
        if slicing.discriminators.is_empty()
            || slicing.discriminators.iter().any(|item| {
                item.path.contains('(') || matches!(item.kind, DiscriminatorKind::Profile)
            })
        {
            return;
        }
        for (index, slice) in structure.slices_of(element) {
            let found = taken.get(&index).copied().unwrap_or(0);
            let name = slice.slice_name.as_deref().unwrap_or_default();
            if found < slice.min as usize {
                self.issue(
                    Severity::Error,
                    "required",
                    format!(
                        "{} slice {name} requires at least {}",
                        element.path, slice.min
                    ),
                    &element.path,
                );
            }
            if !slice.max.allows(found) {
                self.issue(
                    Severity::Error,
                    "structure",
                    format!("{} slice {name} has too many values", element.path),
                    &element.path,
                );
            }
        }
    }

    /// Whether a type code names a resource, or the abstract `Resource` and `DomainResource` an
    /// element such as `Bundle.entry.resource` is typed as.
    fn is_resource_type(&self, code: &str) -> bool {
        matches!(code, "Resource" | "DomainResource")
            || self
                .schema
                .base_type(code)
                .is_some_and(|structure| structure.kind == "resource")
    }

    /// An element that holds a whole resource (a Bundle entry, a Parameters part) is checked as
    /// the resource it holds, not as the abstract `Resource` it is typed as. The profiles it is
    /// held to are the ones its type names (a slice of `Bundle.entry` names one) and the ones the
    /// resource states itself. Whatever it finds is placed at the element's position.
    fn resource_element(&self, value: &Json, element: &ElementDef, root: &Json) {
        let type_name = value
            .get("resourceType")
            .and_then(|name| name.as_str())
            .unwrap_or("");
        let mut profiles: Vec<String> = Vec::new();
        for item in &element.types {
            if item.code != type_name
                && !matches!(item.code.as_str(), "Resource" | "DomainResource")
            {
                continue;
            }
            for url in &item.profiles {
                let url = url.split('|').next().unwrap_or(url).to_string();
                if !profiles.contains(&url) {
                    profiles.push(url);
                }
            }
        }
        for url in profile_urls(value) {
            if !profiles.contains(&url) {
                profiles.push(url);
            }
        }
        let _frame = self.frame(type_name, None);
        self.enter();
        self.resource(value, root, &profiles);
        self.leave();
    }

    fn primitive_extensions(&self, extra: Option<&Json>, path: &str, root: &Json, resource: &Json) {
        let Some(extra) = extra else {
            return;
        };
        if let Some(extension) = extra.get("extension") {
            self.extensions(Some(extension), path, false, root, resource);
        }
        if let Some(extension) = extra.get("modifierExtension") {
            self.extensions(Some(extension), path, true, root, resource);
        }
    }

    fn apply_children(
        &self,
        item: &Json,
        structure: &Structure,
        children: &[&ElementDef],
        root: &Json,
        resource: &Json,
    ) {
        let Some(object) = item.as_object() else {
            return;
        };
        let mut used: Vec<&str> = Vec::new();
        for &element in children {
            // A slice of a child is held to what its own slicing says of the child's values,
            // not applied to all of them as if it were another child.
            if element.slice_name.is_some() {
                continue;
            }
            let name = child_name(&element.path);
            self.child(object, element, name, structure, root, resource, &mut used);
        }
    }

    fn one(
        &self,
        value: &Json,
        element: &ElementDef,
        structure: &Structure,
        root: &Json,
        resource: &Json,
        choice_type: Option<&str>,
    ) {
        self.constraints(element, value, &element.path, root, resource);
        if let Some(fixed) = &element.fixed {
            if fixed != value && !pattern_match(fixed, value) {
                self.issue(
                    Severity::Error,
                    "value",
                    format!("{} does not match fixed value", element.path),
                    &element.path,
                );
            }
        }
        if let Some(pattern) = &element.pattern {
            if !pattern_match(pattern, value) {
                self.issue(
                    Severity::Error,
                    "value",
                    format!("{} does not match pattern", element.path),
                    &element.path,
                );
            }
        }
        self.bounds(element, value);
        let type_codes: Vec<&str> = match choice_type {
            Some(code) => vec![code],
            None => element
                .types
                .iter()
                .map(|item| item.code.as_str())
                .collect(),
        };
        if type_codes.is_empty() {
            if value.is_object() {
                self.descend(value, structure, &element.path, root, resource);
            }
            return;
        }
        if value.is_object() && type_codes.iter().all(|code| self.is_resource_type(code)) {
            self.resource_element(value, element, root);
            return;
        }
        if type_codes.iter().all(|code| is_primitive(code)) {
            let mut failure = None;
            for &code in &type_codes {
                match check_primitive(self.schema, code, value) {
                    None => {
                        failure = None;
                        break;
                    }
                    Some(message) => failure = Some(message),
                }
            }
            if let Some(message) = failure {
                self.issue(
                    Severity::Error,
                    "value",
                    format!("{} {message}", element.path),
                    &element.path,
                );
            }
            self.binding(element, value, type_codes.first().copied());
            return;
        }
        if type_codes.contains(&"Reference") {
            self.reference(value, element);
        }
        self.binding(element, value, type_codes.first().copied());
        if !value.is_object() {
            self.issue(
                Severity::Error,
                "structure",
                format!("{} expected a complex value", element.path),
                &element.path,
            );
            return;
        }
        // Element and BackboneElement children live on this snapshot, including
        // nodes reached through contentReference. A named type such as HumanName
        // has its own structure.
        let inline = type_codes.is_empty()
            || type_codes
                .iter()
                .all(|&code| code == "Element" || code == "BackboneElement");
        if inline {
            self.referenced_constraints(element, structure, value, root, resource);
            self.descend(value, structure, &element.path, root, resource);
            return;
        }
        if let Some(code) = type_codes
            .iter()
            .find(|&&code| !is_primitive(code) && code != "Reference")
        {
            let nested_info = self
                .schema
                .base_type(code)
                .map(|nested| (nested.url.clone(), nested.root_path().to_string()));
            if let Some((url, root_path)) = nested_info {
                if let Some(nested) = self.schema.structure(&url) {
                    self.enter();
                    self.walk_object(value, &nested, &root_path, root, resource);
                    self.leave();
                    return;
                }
            }
        }
        self.descend(value, structure, &element.path, root, resource);
    }

    fn referenced_constraints(
        &self,
        element: &ElementDef,
        structure: &Structure,
        value: &Json,
        root: &Json,
        resource: &Json,
    ) {
        let Some(target_id) = &element.content_reference else {
            return;
        };
        let Some(target) = structure.element_by_id(target_id) else {
            return;
        };
        self.constraints(target, value, &element.path, root, resource);
    }

    fn descend(
        &self,
        value: &Json,
        structure: &Structure,
        path: &str,
        root: &Json,
        resource: &Json,
    ) {
        self.enter();
        self.walk_object(value, structure, path, root, resource);
        self.leave();
    }

    fn enter(&self) {
        self.depth.set(self.depth.get() + 1);
    }

    fn leave(&self) {
        self.depth.set(self.depth.get().saturating_sub(1));
    }

    fn cardinality(&self, element: &ElementDef, count: usize, path: &str) {
        if count == 0 && element.must_support && element.min == 0 {
            self.issue(
                Severity::Warning,
                "informational",
                format!("{path} is must-support"),
                path,
            );
        }
        if count < element.min as usize {
            self.issue(
                Severity::Error,
                "required",
                format!("{path} requires at least {}", element.min),
                path,
            );
        }
        if !element.max.allows(count) {
            self.issue(
                Severity::Error,
                "structure",
                format!("{path} has too many values"),
                path,
            );
        }
    }

    fn bounds(&self, element: &ElementDef, value: &Json) {
        if let Some(min) = &element.min_value {
            if !ordered(min, value) {
                self.issue(
                    Severity::Error,
                    "value",
                    format!("{} is below minValue", element.path),
                    &element.path,
                );
            }
        }
        if let Some(max) = &element.max_value {
            if !ordered(value, max) {
                self.issue(
                    Severity::Error,
                    "value",
                    format!("{} is above maxValue", element.path),
                    &element.path,
                );
            }
        }
    }

    /// R4 (terminologies.html, "Binding Strengths") asks a `CodeableConcept` for one coding from
    /// the value set, and lets others stand beside it: a hospital's own code beside the standard
    /// one. A `Coding` or a `code` is the only one there is, so the same rule judges it.
    fn binding(&self, element: &ElementDef, value: &Json, type_code: Option<&str>) {
        let Some(binding) = &element.binding else {
            return;
        };
        if !binding.is_checked() {
            return;
        }
        let required = binding.strength == "required";
        let judged: Vec<(BoundCode, Judgement)> = bound_codes(value, type_code.unwrap_or(""))
            .into_iter()
            .map(|bound| {
                let judgement = self.terms.judge(
                    &binding.value_set,
                    bound.system.as_deref(),
                    bound.version.as_deref(),
                    &bound.code,
                );
                (bound, judgement)
            })
            .collect();
        // `text` is "not an acceptable substitute for the required code". An `extensible` binding
        // allows it alone, where no code applies, which only a person can tell.
        if judged.is_empty() {
            if required && type_code == Some("CodeableConcept") && value.is_object() {
                self.issue(
                    Severity::Error,
                    "required",
                    format!(
                        "{} requires a code from {}",
                        element.path, binding.value_set
                    ),
                    &element.path,
                );
            }
            return;
        }
        let inactive = |described: &Option<CodeDescription>| {
            required && described.as_ref().is_some_and(|code| code.inactive)
        };
        let met = judged.iter().any(
            |(_, judgement)| matches!(judgement, Judgement::In(described) if !inactive(described)),
        );
        // One that cannot be judged may be the one that is asked for.
        let unsure = judged
            .iter()
            .any(|(_, judgement)| matches!(judgement, Judgement::Unknown(_)));
        let severity = if required && !met && !unsure {
            Severity::Error
        } else {
            Severity::Warning
        };
        for (bound, judgement) in &judged {
            match judgement {
                Judgement::In(described) => {
                    if inactive(described) {
                        self.issue(
                            severity,
                            "code-invalid",
                            format!("{} code {} is inactive", element.path, bound.code),
                            &element.path,
                        );
                    }
                    self.bound_display(element, bound, described.as_ref());
                }
                Judgement::Out(_) if met => {}
                Judgement::Out(why) => {
                    let why = why.as_ref().map_or(String::new(), |why| format!(": {why}"));
                    self.issue(
                        severity,
                        "code-invalid",
                        format!(
                            "{} code {} is not in {}{why}",
                            element.path, bound.code, binding.value_set
                        ),
                        &element.path,
                    );
                }
                Judgement::Unknown(why) => self.issue(
                    Severity::Warning,
                    "not-supported",
                    format!("{} {why}", element.path),
                    &element.path,
                ),
            }
        }
    }

    fn bound_display(
        &self,
        element: &ElementDef,
        bound: &BoundCode,
        described: Option<&CodeDescription>,
    ) {
        let expected = described.and_then(|described| described.display.as_ref());
        if let (Some(given), Some(expected)) = (&bound.display, expected) {
            if given != expected {
                self.issue(
                    Severity::Warning,
                    "code-invalid",
                    format!("{} display {given} does not match {expected}", element.path),
                    &element.path,
                );
            }
        }
    }

    fn reference(&self, value: &Json, element: &ElementDef) {
        let Some(reference) = value.get("reference").and_then(|item| item.as_str()) else {
            return;
        };
        if reference.contains("://") || !reference.contains('/') {
            return;
        }
        let Some((type_name, _)) = reference.split_once('/') else {
            return;
        };
        let Some(targets) = self.target_types(element) else {
            return;
        };
        if targets.is_empty()
            || targets
                .iter()
                .any(|target| target == "Resource" || target == type_name)
        {
            return;
        }
        self.issue(
            Severity::Error,
            "value",
            format!(
                "{} reference {reference} is not one of {}",
                element.path,
                targets.join(", ")
            ),
            &element.path,
        );
    }

    /// The resource types a `Reference` element may point at. A target is a profile URL, not a
    /// type name: `.../us-core-patient` constrains `Patient`. Targets are resolved to the type
    /// of the installed definition; a core definition that is not installed falls back to the
    /// name in its URL. `None` means a target that cannot be resolved, which leaves the element
    /// unrestricted rather than guessing from the profile's id.
    fn target_types(&self, element: &ElementDef) -> Option<Vec<String>> {
        let mut types = Vec::new();
        for url in element
            .types
            .iter()
            .filter(|item| item.code == "Reference")
            .flat_map(|item| item.target_profiles.iter())
        {
            if let Some(structure) = self.schema.structure(url) {
                types.push(structure.type_name.clone());
                continue;
            }
            match url.strip_prefix(CORE_STRUCTURE) {
                Some(name) if !name.is_empty() && !name.contains('/') => {
                    types.push(name.to_string());
                }
                _ => return None,
            }
        }
        Some(types)
    }

    fn contained(&self, value: Option<&Json>, element: &ElementDef, root: &Json) {
        let Some(value) = value else {
            self.cardinality(element, 0, &element.path);
            return;
        };
        let items: Vec<&Json> = match value {
            Json::Array(items) => items.iter().collect(),
            other => vec![other],
        };
        self.cardinality(element, items.len(), &element.path);
        let indexed = value.is_array();
        for (index, item) in items.into_iter().enumerate() {
            let segment = if indexed {
                format!("contained[{index}]")
            } else {
                "contained".to_string()
            };
            let _frame = self.frame(&element.path, Some(self.child_instance(&segment)));
            self.enter();
            self.resource(item, root, &[]);
            self.leave();
        }
    }

    fn extensions(
        &self,
        value: Option<&Json>,
        path: &str,
        modifier: bool,
        root: &Json,
        resource: &Json,
    ) {
        let Some(value) = value else {
            return;
        };
        let items: Vec<&Json> = match value {
            Json::Array(items) => items.iter().collect(),
            other => vec![other],
        };
        let field = if modifier {
            "modifierExtension"
        } else {
            "extension"
        };
        let indexed = value.is_array();
        for (index, item) in items.into_iter().enumerate() {
            let segment = if indexed {
                format!("{field}[{index}]")
            } else {
                field.to_string()
            };
            let _frame = self.frame(
                &format!("{path}.{field}"),
                Some(self.child_instance(&segment)),
            );
            let Some(url) = item.get("url").and_then(|value| value.as_str()) else {
                self.issue(
                    Severity::Error,
                    "structure",
                    format!("{path}.{field} requires url"),
                    format!("{path}.{field}"),
                );
                continue;
            };
            // An extension whose definition is not installed is still an Extension: it carries
            // the datatype's invariants, which is where `ext-1` lives.
            let structure = self
                .schema
                .structure(url)
                .or_else(|| self.schema.base_type("Extension"));
            if let Some(structure) = structure {
                let root_path = structure.root_path().to_string();
                self.enter();
                self.walk_object(item, &structure, &root_path, root, resource);
                self.leave();
            }
        }
    }

    fn constraints(
        &self,
        element: &ElementDef,
        focus: &Json,
        path: &str,
        root: &Json,
        resource: &Json,
    ) {
        if element.constraints.is_empty() {
            return;
        }
        let node = self.locate(path.to_string());
        for constraint in &element.constraints {
            // The key alone is not the rule: a profile can redefine an inherited key with another
            // severity or wording, and that one still has to run.
            let rule = constraint.rule.clone();
            if !self.evaluated.borrow_mut().insert((node.clone(), rule)) {
                continue;
            }
            let Some(expr) = &constraint.parsed else {
                self.issue(
                    Severity::Warning,
                    "invariant",
                    format!("{path} constraint {} did not parse", constraint.key),
                    path,
                );
                continue;
            };
            if let Some(holds) = constraint
                .native
                .and_then(|native| native_holds(native, focus, resource))
            {
                if !holds {
                    self.issue(
                        constraint.severity,
                        "invariant",
                        format!("{}: {}", constraint.key, constraint.human),
                        path,
                    );
                }
                continue;
            }
            let focus_path = if element.types.iter().any(|kind| kind.code == "Extension") {
                "Extension"
            } else {
                path
            };
            match refhir_fhirpath::evaluate_invariant(
                expr,
                focus,
                focus_path,
                resource,
                root,
                self.schema.model(),
                self.host,
            ) {
                Ok(items) if is_true(&items) => {}
                Ok(_) => self.issue(
                    constraint.severity,
                    "invariant",
                    format!("{}: {}", constraint.key, constraint.human),
                    path,
                ),
                Err(error) if error.kind == ErrorKind::Unsupported => self.issue(
                    Severity::Warning,
                    "not-supported",
                    format!("{}: {}", constraint.key, error.message),
                    path,
                ),
                Err(error) => self.issue(
                    constraint.severity,
                    "invariant",
                    format!("{}: {}", constraint.key, error.message),
                    path,
                ),
            }
        }
    }

    fn issue(
        &self,
        severity: Severity,
        code: &str,
        diagnostics: impl Into<String>,
        expression: impl Into<String>,
    ) {
        let expression = self.locate(expression.into());
        let diagnostics = diagnostics.into();
        // A resource in a Bundle entry is walked once by the entry and once by the slice that
        // names its profile, so the same finding can come twice. It is said once.
        let key = format!("{severity:?}|{code}|{expression}|{diagnostics}");
        if !self.reported.borrow_mut().insert(key) {
            return;
        }
        let mut issues = self.issues.borrow_mut();
        issues.push(Issue {
            severity,
            code: code.to_string(),
            diagnostics,
            expression,
        });
    }
}

fn profile_urls(instance: &Json) -> Vec<String> {
    instance
        .pointer("/meta/profile")
        .and_then(|value| value.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    item.as_str()
                        .map(|url| url.split('|').next().unwrap_or(url).to_string())
                })
                .collect()
        })
        .unwrap_or_default()
}

fn child_name(path: &str) -> &str {
    path.rsplit('.').next().unwrap_or(path)
}

/// The `_name` member of an object, which holds the id and extensions of the primitive `name`.
/// Looked up for every element an object could have, so the key is put together on the stack.
fn underscored<'o>(object: &'o Map<String, Json>, name: &str) -> Option<&'o Json> {
    let mut buffer = [0u8; 64];
    let Some(key) = buffer.get_mut(..name.len() + 1) else {
        return object.get(&format!("_{name}"));
    };
    key[0] = b'_';
    key[1..].copy_from_slice(name.as_bytes());
    // An underscore followed by valid UTF-8 is valid UTF-8.
    object.get(std::str::from_utf8(key).ok()?)
}

fn sibling_at(underscore: Option<&Json>, index: usize) -> Option<&Json> {
    let value = underscore?;
    match value {
        Json::Array(items) => items.get(index).filter(|item| !item.is_null()),
        Json::Object(_) if index == 0 => Some(value),
        _ => None,
    }
}

fn choice_entries<'o, 'e>(
    object: &'o Map<String, Json>,
    base: &str,
    element: &'e ElementDef,
) -> Vec<(&'o str, &'e str)> {
    let mut matches = Vec::new();
    for type_ref in &element.types {
        let key = format!("{base}{}", type_suffix(&type_ref.code));
        if let Some((key, _)) = object.get_key_value(&key) {
            matches.push((key.as_str(), type_ref.code.as_str()));
        }
    }
    matches
}

fn bare_contained(path: &str) -> ElementDef {
    ElementDef {
        id: format!("{path}.contained"),
        path: format!("{path}.contained"),
        slice_name: None,
        min: 0,
        max: Cardinality::Many,
        types: Vec::new(),
        constraints: Vec::new(),
        binding: None,
        fixed: None,
        pattern: None,
        min_value: None,
        max_value: None,
        slicing: None,
        content_reference: None,
        must_support: false,
    }
}

struct BoundCode {
    system: Option<String>,
    /// The version of the system that a Coding says its code is from.
    version: Option<String>,
    code: String,
    display: Option<String>,
}

fn bound_codes(value: &Json, type_code: &str) -> Vec<BoundCode> {
    if let Some(text) = value.as_str() {
        if type_code == "code" || type_code.is_empty() || is_primitive(type_code) {
            return vec![BoundCode {
                system: None,
                version: None,
                code: text.to_string(),
                display: None,
            }];
        }
    }
    if value.get("coding").is_some() {
        return value
            .get("coding")
            .and_then(|item| item.as_array())
            .into_iter()
            .flatten()
            .filter_map(coding)
            .collect();
    }
    coding(value).into_iter().collect()
}

fn coding(value: &Json) -> Option<BoundCode> {
    let text = |name: &str| {
        let text = value.get(name).and_then(|item| item.as_str());
        text.map(str::to_string)
    };
    Some(BoundCode {
        code: text("code")?,
        system: text("system"),
        version: text("version"),
        display: text("display"),
    })
}

fn ordered(left: &Json, right: &Json) -> bool {
    match (left.as_f64(), right.as_f64()) {
        (Some(left), Some(right)) => left <= right,
        _ => match (left.as_str(), right.as_str()) {
            (Some(left), Some(right)) => left <= right,
            _ => true,
        },
    }
}

/// The answer of a stock invariant, or `None` where only the FHIRPath evaluator can tell.
fn native_holds(native: Native, focus: &Json, resource: &Json) -> Option<bool> {
    match native {
        Native::ContainedReferredTo => contained_referred_to(focus, resource).then_some(true),
        Native::HasValueOrChildren => has_value_or_children(focus),
        Native::ValueOrExtensions => value_or_extensions(focus),
    }
}

/// Whether a member holds an element by its value. `None` where it does not, and its `_` member
/// may hold one with an extension and no value: a null, or an array of nulls.
fn holds_value(value: &Json) -> Option<bool> {
    match value {
        Json::Null => None,
        Json::Array(items) if items.is_empty() => Some(false),
        Json::Array(items) if items.iter().all(Json::is_null) => None,
        _ => Some(true),
    }
}

/// `ele-1` as the evaluator reads it: a primitive has a value, and an object has a member other
/// than `id` and `resourceType`. `None` where only a `_` member could be one.
fn has_value_or_children(focus: &Json) -> Option<bool> {
    let object = match focus {
        Json::Null => return Some(false),
        Json::Array(_) => return None,
        Json::Object(object) => object,
        _ => return Some(true),
    };
    if object.get("id").is_some_and(|id| !id.is_string()) {
        return None;
    }
    let mut sure = true;
    for (key, value) in object {
        if key == "id" || key == "resourceType" {
            continue;
        }
        if key.starts_with('_') {
            sure = false;
            continue;
        }
        match holds_value(value) {
            Some(true) => return Some(true),
            Some(false) => {}
            None => sure = false,
        }
    }
    sure.then_some(false)
}

/// `ext-1` on an Extension object: it has nested extensions or a `value[x]`, not both. `None`
/// where only a `_value[x]` member could be the value.
fn value_or_extensions(focus: &Json) -> Option<bool> {
    let object = focus.as_object()?;
    let extensions = match object.get("extension") {
        Some(value) => holds_value(value)?,
        None => false,
    };
    let mut value = false;
    let mut sure = true;
    for (key, item) in object {
        let (name, beside) = match key.strip_prefix('_') {
            Some(name) => (name, true),
            None => (key.as_str(), false),
        };
        let choice = name
            .strip_prefix("value")
            .and_then(|suffix| suffix.chars().next())
            .is_some_and(char::is_uppercase);
        if !choice {
            continue;
        }
        match holds_value(item) {
            Some(held) if !beside => value |= held,
            _ => sure = false,
        }
    }
    (value || sure).then_some(extensions != value)
}

/// Whether `dom-3` holds by the `reference` members alone: each contained resource with an id is
/// referred to as `#id` from inside `resource`, or refers to its container as `#`. False means
/// the evaluator has to tell, as a `canonical`, `uri`, or `url` can also refer.
fn contained_referred_to(focus: &Json, resource: &Json) -> bool {
    let Some(contained) = focus.get("contained").and_then(Json::as_array) else {
        return true;
    };
    if contained.is_empty() {
        return true;
    }
    let mut referred = HashSet::new();
    references_below(resource, &mut referred);
    contained.iter().all(|item| {
        let Some(id) = item.get("id").and_then(Json::as_str) else {
            return true;
        };
        if referred.contains(format!("#{id}").as_str()) {
            return true;
        }
        let mut own = HashSet::new();
        references_below(item, &mut own);
        own.contains("#")
    })
}

/// The `reference` strings of the objects below `value`, as `descendants().reference` reads them.
fn references_below<'a>(value: &'a Json, found: &mut HashSet<&'a str>) {
    let mut pending = Vec::new();
    push_children(value, &mut pending);
    while let Some(value) = pending.pop() {
        match value {
            Json::Array(items) => pending.extend(items),
            Json::Object(object) => {
                if let Some(Json::String(reference)) = object.get("reference") {
                    found.insert(reference);
                }
                push_children(value, &mut pending);
            }
            _ => {}
        }
    }
}

/// The members `children()` reads, without the `_` ones: what only they hold, the evaluator finds.
fn push_children<'a>(value: &'a Json, pending: &mut Vec<&'a Json>) {
    if let Json::Object(object) = value {
        pending.extend(
            object
                .iter()
                .filter(|(key, _)| !key.starts_with('_') && *key != "resourceType")
                .map(|(_, child)| child),
        );
    }
}

fn is_true(items: &[Value]) -> bool {
    items.len() == 1 && items[0].as_singleton_bool() == Some(true)
}

struct TermHost<'a> {
    inner: &'a dyn Host,
    terms: &'a dyn Terminology,
}

impl Host for TermHost<'_> {
    fn resolve(&self, reference: &str) -> Result<Option<Json>, Error> {
        self.inner.resolve(reference)
    }

    fn member_of(
        &self,
        system: Option<&str>,
        code: &str,
        value_set: &str,
    ) -> Result<Option<bool>, Error> {
        match self.terms.contains(value_set, system, code) {
            TermAnswer::Yes => Ok(Some(true)),
            TermAnswer::No => Ok(Some(false)),
            TermAnswer::Unknown => self.inner.member_of(system, code, value_set),
        }
    }
}

#[cfg(test)]
mod ops_setup_tests {
    use crate::{validate_resource, MemoryTerminology, Schema};
    use refhir_fhirpath::Host;
    use serde_json::json;
    struct NoHost;
    impl Host for NoHost {}

    #[test]
    fn generic_subject_and_string_extension_are_valid() {
        let ext = json!({"key":"ext-1","severity":"error","human":"value or nested extension","expression":"extension.exists() != value.exists()"});
        let schema = Schema::from_definitions(&[
            json!({"resourceType":"StructureDefinition","url":"http://hl7.org/fhir/StructureDefinition/Basic","name":"Basic","type":"Basic","kind":"resource","derivation":"specialization","snapshot":{"element":[
                {"path":"Basic","min":0,"max":"*"},
                {"path":"Basic.subject","min":0,"max":"1","type":[{"code":"Reference","targetProfile":["http://hl7.org/fhir/StructureDefinition/Resource"]}]},
                {"path":"Basic.extension","min":0,"max":"*","type":[{"code":"Extension"}],"constraint":[ext.clone()]}
            ]}}),
            json!({"resourceType":"StructureDefinition","url":"http://hl7.org/fhir/StructureDefinition/Extension","name":"Extension","type":"Extension","kind":"complex-type","derivation":"specialization","snapshot":{"element":[
                {"path":"Extension","min":0,"max":"*","constraint":[ext]},
                {"path":"Extension.url","min":1,"max":"1","type":[{"code":"uri"}]},
                {"path":"Extension.extension","min":0,"max":"*","type":[{"code":"Extension"}]},
                {"path":"Extension.value[x]","min":0,"max":"1","type":[{"code":"string"}]}
            ]}}),
        ]);
        let instance = json!({"resourceType":"Basic","subject":{"reference":"Organization/org"},"extension":[{"url":"https://example.org/fhir/StructureDefinition/onboarding-json","valueString":"{}"}]});
        let outcome = validate_resource(&instance, &schema, &MemoryTerminology::default(), &NoHost);
        assert!(!outcome.has_errors(), "{:?}", outcome.issues);
        let invalid = json!({"resourceType":"Basic","extension":[{"url":"https://example.invalid","valueString":"{}","extension":[{"url":"https://example.invalid/child","valueString":"child"}]}]});
        assert!(
            validate_resource(&invalid, &schema, &MemoryTerminology::default(), &NoHost)
                .has_errors()
        );
    }
}

#[cfg(test)]
mod native_tests {
    use super::{contained_referred_to, has_value_or_children, value_or_extensions};
    use serde_json::{json, Value as Json};

    fn holds(resource: &Json) -> bool {
        contained_referred_to(resource, resource)
    }

    #[test]
    fn dom_3_holds_by_the_reference_members_of_the_whole_resource() {
        let org = json!({"resourceType": "Organization", "id": "1"});
        assert!(holds(&json!({"resourceType": "Patient"})));
        assert!(holds(
            &json!({"resourceType": "Patient", "contained": [org],
            "managingOrganization": {"reference": "#1"}})
        ));
        assert!(!holds(
            &json!({"resourceType": "Patient", "contained": [org]})
        ));
        assert!(!holds(
            &json!({"resourceType": "Patient", "contained": [org],
            "managingOrganization": {"reference": "#2"}})
        ));
        assert!(holds(&json!({"resourceType": "Patient", "contained": [
            {"resourceType": "Provenance", "id": "p", "target": [{"reference": "#"}]}
        ]})));
        assert!(holds(&json!({"resourceType": "Patient", "contained": [
            {"resourceType": "Organization", "name": "no id"}
        ]})));
        assert!(holds(&json!({"resourceType": "Patient", "contained": [
            org, {"resourceType": "Practitioner", "id": "2",
                  "extension": [{"url": "u", "valueReference": {"reference": "#1"}}]}
        ], "generalPractitioner": [{"reference": "#2"}]})));
        assert!(!holds(
            &json!({"resourceType": "Patient", "contained": [org],
            "_gender": {"extension": [{"url": "u", "valueReference": {"reference": "#1"}}]}})
        ));
        assert!(!holds(&json!({"resourceType": "CarePlan", "contained": [
            {"resourceType": "PlanDefinition", "id": "1"}
        ], "instantiatesCanonical": ["#1"]})));
    }

    #[test]
    fn ele_1_and_ext_1_answer_as_the_evaluator_does() {
        assert_eq!(has_value_or_children(&json!("x")), Some(true));
        assert_eq!(has_value_or_children(&json!(false)), Some(true));
        assert_eq!(has_value_or_children(&Json::Null), Some(false));
        assert_eq!(has_value_or_children(&json!({})), Some(false));
        assert_eq!(has_value_or_children(&json!({"id": "a"})), Some(false));
        assert_eq!(
            has_value_or_children(&json!({"id": "a", "text": "t"})),
            Some(true)
        );
        assert_eq!(has_value_or_children(&json!({"coding": []})), Some(false));
        assert_eq!(
            has_value_or_children(&json!({"text": "t", "_text": {"id": "a"}})),
            Some(true)
        );
        // What only a `_` member could hold is the evaluator's to tell.
        assert_eq!(has_value_or_children(&json!({"coding": [null]})), None);
        assert_eq!(has_value_or_children(&json!({"_text": {"id": "a"}})), None);
        assert_eq!(
            value_or_extensions(&json!({"url": "u", "_valueString": {"id": "a"}})),
            None
        );
        assert_eq!(has_value_or_children(&json!({"id": 1})), None);
        assert_eq!(
            value_or_extensions(&json!({"url": "u", "valueString": "x"})),
            Some(true)
        );
        assert_eq!(
            value_or_extensions(&json!({"url": "u", "extension": [{}]})),
            Some(true)
        );
        assert_eq!(value_or_extensions(&json!({"url": "u"})), Some(false));
        assert_eq!(
            value_or_extensions(&json!({"url": "u", "valueString": "x", "extension": [{}]})),
            Some(false)
        );
        assert_eq!(
            value_or_extensions(&json!({"url": "u", "values": "x"})),
            Some(false)
        );
        assert_eq!(value_or_extensions(&json!("x")), None);
    }

    #[test]
    fn ele_1_and_ext_1_agree_with_their_expressions() {
        let samples = [
            json!("x"),
            json!(3),
            Json::Null,
            json!({}),
            json!({"id": "a"}),
            json!({"id": "a", "text": "t"}),
            json!({"coding": []}),
            json!({"coding": [null]}),
            json!({"_text": {"id": "a"}}),
            json!({"resourceType": "Patient"}),
            json!({"text": "t", "_text": {"id": "a"}}),
            json!({"id": "a", "_id": {"id": "b"}}),
            json!({"url": "u", "valueString": "x"}),
            json!({"url": "u", "valueString": "x", "_valueString": {"id": "a"}}),
            json!({"url": "u", "_valueString": {"id": "a"}}),
            json!({"url": "u", "_valueString": {"id": "a"}, "extension": [{"url": "v"}]}),
            json!({"url": "u", "valueString": null}),
            json!({"url": "u", "valueString": null, "_valueString": {"id": "a"}}),
            json!({"url": "u", "valueCoding": {"code": "c"}}),
            json!({"url": "u", "extension": [{"url": "v", "valueString": "y"}]}),
            json!({"url": "u", "valueString": "x", "extension": [{"url": "v"}]}),
            json!({"url": "u", "extension": []}),
            json!({"url": "u", "values": "x"}),
        ];
        let model = refhir_fhirpath::Model::new();
        for (expression, native) in [
            (
                "hasValue() or (children().count() > id.count())",
                has_value_or_children as fn(&Json) -> Option<bool>,
            ),
            ("extension.exists() != value.exists()", value_or_extensions),
        ] {
            let expr = refhir_fhirpath::parse(expression).unwrap();
            for focus in &samples {
                let Some(answer) = native(focus) else {
                    continue;
                };
                let items = refhir_fhirpath::evaluate_invariant(
                    &expr,
                    focus,
                    "Extension",
                    focus,
                    focus,
                    &model,
                    &refhir_fhirpath::EmptyHost,
                )
                .unwrap();
                assert_eq!(answer, super::is_true(&items), "{expression} {focus}");
            }
        }
    }

    #[test]
    fn dom_3_reads_the_resource_once_however_many_resources_it_contains() {
        let contained: Vec<Json> = (0..1000)
            .map(|at| json!({"resourceType": "Organization", "id": format!("o{at}")}))
            .collect();
        let references: Vec<Json> = (0..1000)
            .map(|at| json!({"url": "u", "valueReference": {"reference": format!("#o{at}")}}))
            .collect();
        let resource = json!({"resourceType": "Patient", "contained": contained,
            "extension": references, "text": {"div": "x".repeat(1_000_000)}});
        let started = std::time::Instant::now();
        assert!(holds(&resource));
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }
}
