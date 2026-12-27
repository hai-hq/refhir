//! Element types and the FHIR type hierarchy, built from StructureDefinition snapshots.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Bound;
use std::sync::{Arc, RwLock};

use serde_json::Value;

#[derive(Clone, Debug, Default)]
pub struct Model {
    inner: Arc<ModelInner>,
}

#[derive(Clone, Debug, Default)]
struct ModelInner {
    /// `Patient.gender` -> `code`. Choice paths keep the `[x]` suffix.
    elements: BTreeMap<String, Vec<String>>,
    /// Recursive snapshot paths point at the element they repeat. `ValueSet.expansion.contains.contains` -> `ValueSet.expansion.contains`.
    references: BTreeMap<String, String>,
    /// Concrete type -> parent type. `code` -> `string`, `Age` -> `Quantity`.
    parents: BTreeMap<String, String>,
    types: BTreeSet<String>,
    steps: Steps,
}

/// What reading the member `name` of a node at `path` takes from the model. Evaluating does this
/// for every member of every expression on every resource, and each answer is several lookups
/// in maps of long keys built for the purpose, so the model works each pair out once.
#[derive(Debug)]
pub(crate) struct Step {
    /// `path.name[x]` when `name` is a choice element there.
    pub choice: Option<String>,
    /// Whether the model knows `path` at all; where it does, a member it does not know is not one.
    pub loaded: bool,
    /// Whether `name` is an element of `path`, or the base of a choice.
    pub known: bool,
    /// The element's type, the first where it has several.
    pub fhir_type: Option<Arc<str>>,
    /// Where the element's own members are looked up: the element's path, or its type's name when
    /// the element is a type that has its members there.
    pub child_path: Arc<str>,
}

/// The steps worked out so far, by path and then by name, so a lookup needs no key built for it.
#[derive(Debug, Default)]
struct Steps {
    known: RwLock<Known>,
}

#[derive(Debug, Default)]
struct Known {
    by_path: HashMap<String, HashMap<String, Arc<Step>>>,
    count: usize,
    /// Pairs whose name the model does not know, which a caller can choose.
    unknown: usize,
}

impl Steps {
    /// More pairs than this are names no model holds, from expressions it was not built for; their
    /// steps are worked out each time rather than kept.
    const KEPT: usize = 200_000;
    /// Most pairs kept whose name the model does not know.
    const KEPT_UNKNOWN: usize = 10_000;
}

// A model is cloned as a whole only while it is built; the steps are worked out again after.
impl Clone for Steps {
    fn clone(&self) -> Self {
        Self::default()
    }
}

/// Builds a [`Model`] from StructureDefinitions handed over one at a time, so a caller that
/// reads its definitions one by one does not have to keep them all parsed at once.
#[derive(Default)]
pub struct ModelBuilder {
    inner: ModelInner,
    references: Vec<(String, String)>,
}

impl ModelBuilder {
    pub fn add(&mut self, definition: &Value) {
        let Some(name) = definition.get("name").and_then(|value| value.as_str()) else {
            return;
        };
        self.inner.types.insert(name.to_string());
        if let Some(parent) = definition
            .get("baseDefinition")
            .and_then(|value| value.as_str())
            .and_then(|url| url.rsplit('/').next())
        {
            if parent != name {
                self.inner
                    .parents
                    .insert(name.to_string(), parent.to_string());
                self.inner.types.insert(parent.to_string());
            }
        }
        let Some(elements) = definition
            .pointer("/snapshot/element")
            .and_then(|value| value.as_array())
        else {
            return;
        };
        for element in elements {
            let Some(path) = element.get("path").and_then(|value| value.as_str()) else {
                continue;
            };
            let codes = element
                .get("type")
                .and_then(|value| value.as_array())
                .map(|types| {
                    types
                        .iter()
                        .filter_map(|item| item.get("code").and_then(|code| code.as_str()))
                        .map(|code| code.to_string())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if !codes.is_empty() {
                self.inner.elements.insert(path.to_string(), codes);
            } else if let Some(reference) = element
                .get("contentReference")
                .and_then(|value| value.as_str())
            {
                self.references.push((
                    path.to_string(),
                    reference.trim_start_matches('#').to_string(),
                ));
            }
        }
    }

    pub fn finish(self) -> Model {
        let Self {
            mut inner,
            references,
        } = self;
        for (path, target) in references {
            if let Some(types) = inner.elements.get(&target).cloned() {
                inner.elements.insert(path.clone(), types);
            }
            inner.references.insert(path, target);
        }
        Model {
            inner: Arc::new(inner),
        }
    }
}

impl Model {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_definitions(definitions: &[Value]) -> Self {
        let mut builder = ModelBuilder::default();
        for definition in definitions {
            builder.add(definition);
        }
        builder.finish()
    }

    /// Follow `contentReference` so a repeated backbone keeps the original element's children.
    pub fn canonical<'a>(&'a self, path: &'a str) -> &'a str {
        let mut current = path;
        for _ in 0..8 {
            match self.inner.references.get(current) {
                Some(target) => current = target,
                None => break,
            }
        }
        current
    }

    pub fn is_type(&self, name: &str) -> bool {
        let name = simple_name(name);
        self.inner.types.contains(name)
    }

    pub fn element_types(&self, path: &str) -> &[String] {
        self.inner
            .elements
            .get(self.canonical(path))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn is_choice(&self, path: &str, name: &str) -> bool {
        self.inner
            .elements
            .contains_key(&format!("{path}.{name}[x]"))
            || self.inner.elements.contains_key(&format!("{name}[x]"))
    }

    pub fn choice_path(&self, path: &str, name: &str) -> Option<String> {
        let path = self.canonical(path);
        let candidate = if path.is_empty() {
            format!("{name}[x]")
        } else {
            format!("{path}.{name}[x]")
        };
        self.inner
            .elements
            .contains_key(&candidate)
            .then_some(candidate)
    }

    pub fn has_descendants(&self, path: &str) -> bool {
        let path = self.canonical(path);
        let prefix = format!("{path}.");
        // The keys that start with `prefix` are contiguous in a sorted map and begin at the first
        // key that is not below `prefix`, so one look at that key answers the question.
        self.inner
            .elements
            .range::<str, _>((Bound::Included(prefix.as_str()), Bound::Unbounded))
            .next()
            .is_some_and(|(key, _)| key.starts_with(&prefix))
    }

    /// Whether `name` is an element of `path`, directly or as the base of a choice (`value[x]`).
    /// Search evaluates this for every step of every candidate row, so it is two lookups, not a
    /// scan of every element in the model with a string built for each one.
    pub fn known_child(&self, path: &str, name: &str) -> bool {
        let path = self.canonical(path);
        let mut key = if path.is_empty() {
            name.to_string()
        } else {
            format!("{path}.{name}")
        };
        if self.inner.elements.contains_key(key.as_str()) {
            return true;
        }
        key.push_str("[x]");
        self.inner.elements.contains_key(key.as_str())
    }

    /// Where the members of the element `name` of a node at `path` are looked up: the element's
    /// own path, or its type's name when the type has the members (`Patient`, `name` ->
    /// `HumanName`), so a path can be walked one member at a time.
    pub fn child_path(&self, path: &str, name: &str) -> Arc<str> {
        self.step(path, name).child_path.clone()
    }

    /// What reading the member `name` of a node at `path` takes from the model; see [`Step`].
    pub(crate) fn step(&self, path: &str, name: &str) -> Arc<Step> {
        let steps = &self.inner.steps.known;
        if let Some(step) = steps
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .by_path
            .get(path)
            .and_then(|names| names.get(name))
        {
            return step.clone();
        }
        let step = Arc::new(self.work_out_step(path, name));
        let full = |known: &Known| {
            if step.known {
                known.count >= Steps::KEPT
            } else {
                known.unknown >= Steps::KEPT_UNKNOWN
            }
        };
        if full(
            &steps
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        ) {
            return step;
        }
        let mut known = steps
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !full(&known) {
            let names = known.by_path.entry(path.to_string()).or_default();
            if names.insert(name.to_string(), step.clone()).is_none() {
                known.count += 1;
                if !step.known {
                    known.unknown += 1;
                }
            }
        }
        step
    }

    fn work_out_step(&self, path: &str, name: &str) -> Step {
        let element_path = self
            .canonical(&if path.is_empty() {
                name.to_string()
            } else {
                format!("{path}.{name}")
            })
            .to_string();
        let fhir_type = self.element_types(&element_path).first().cloned();
        let child_path = match fhir_type.as_deref() {
            Some(fhir_type)
                if !self.has_descendants(&element_path) && self.has_descendants(fhir_type) =>
            {
                fhir_type.to_string()
            }
            _ => element_path,
        };
        Step {
            choice: self.choice_path(path, name),
            loaded: !self.element_types(path).is_empty() || self.is_type(path),
            known: self.known_child(path, name),
            fhir_type: fhir_type.map(Arc::from),
            child_path: child_path.into(),
        }
    }

    /// `code` is a `string`. `boolean` is not a `Boolean`.
    pub fn is_a(&self, concrete: &str, target: &str) -> bool {
        let concrete = simple_name(concrete);
        let target = simple_name(target);
        if concrete == target {
            return true;
        }
        let mut current = concrete;
        let mut guard = 0;
        while let Some(parent) = self.inner.parents.get(current) {
            if parent == target {
                return true;
            }
            current = parent;
            guard += 1;
            if guard > 16 {
                break;
            }
        }
        false
    }
}

pub fn simple_name(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name).trim_matches('`')
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn model() -> Model {
        let element = |path: &str, code: &str| json!({"path": path, "type": [{"code": code}]});
        Model::from_definitions(&[
            json!({"name": "Patient", "snapshot": {"element": [
                {"path": "Patient"},
                element("Patient.gender", "code"),
                element("Patient.name", "HumanName"),
                element("Patient.deceased[x]", "boolean"),
                element("Patient.contact", "BackboneElement"),
                element("Patient.contact.name", "HumanName"),
            ]}}),
            json!({"name": "HumanName", "snapshot": {"element": [
                element("HumanName.family", "string"),
                element("HumanName.given", "string"),
            ]}}),
            json!({"name": "Observation", "snapshot": {"element": [
                element("Observation.value[x]", "Quantity"),
                element("Observation.component", "BackboneElement"),
                {"path": "Observation.component.component", "contentReference": "#Observation.component"},
            ]}}),
        ])
    }

    // The scans these replaced, kept as the reference the lookups must agree with.
    fn known_child_by_scan(model: &Model, path: &str, name: &str) -> bool {
        let path = model.canonical(path);
        let prefix = if path.is_empty() {
            name.to_string()
        } else {
            format!("{path}.{name}")
        };
        model
            .inner
            .elements
            .keys()
            .any(|key| key == &prefix || key == &format!("{prefix}[x]"))
    }

    fn has_descendants_by_scan(model: &Model, path: &str) -> bool {
        let path = model.canonical(path);
        let prefix = format!("{path}.");
        model
            .inner
            .elements
            .keys()
            .any(|key| key.starts_with(&prefix))
    }

    fn is_choice_by_scan(model: &Model, path: &str, name: &str) -> bool {
        model
            .inner
            .elements
            .contains_key(&format!("{path}.{name}[x]"))
            || model
                .inner
                .elements
                .keys()
                .any(|key| key == &format!("{name}[x]"))
    }

    #[test]
    fn names_the_model_does_not_know_fill_only_their_own_part_of_the_steps() {
        let model = model();
        for index in 0..Steps::KEPT_UNKNOWN + 50 {
            assert!(!model.step("Patient", &format!("bogus{index}")).known);
        }
        let held = |model: &Model| {
            let known = model.inner.steps.known.read().unwrap();
            (known.count, known.unknown)
        };
        assert_eq!(held(&model), (Steps::KEPT_UNKNOWN, Steps::KEPT_UNKNOWN));
        assert!(model.step("Patient", "gender").known);
        assert_eq!(held(&model), (Steps::KEPT_UNKNOWN + 1, Steps::KEPT_UNKNOWN));
    }

    #[test]
    fn child_path_walks_into_types_and_follows_content_references() {
        let model = model();
        assert_eq!(&*model.child_path("Patient", "name"), "HumanName");
        assert_eq!(&*model.child_path("Patient", "contact"), "Patient.contact");
        assert_eq!(
            &*model.child_path("Observation.component", "component"),
            "Observation.component"
        );
    }

    #[test]
    fn known_child_finds_elements_and_the_base_of_a_choice() {
        let model = model();
        assert!(model.known_child("Patient", "gender"));
        assert!(model.known_child("Patient", "deceased"), "deceased[x]");
        assert!(model.known_child("Observation", "value"), "value[x]");
        assert!(
            !model.known_child("Patient.name", "family"),
            "HumanName.family belongs to the type, not to the path Patient.name"
        );
        assert!(!model.known_child("Patient", "gendr"));
        assert!(!model.known_child("Patient", "gender.x"));
        // With no path the name is the whole key.
        assert!(model.known_child("", "Patient.gender"));
        assert!(
            !model.known_child("", "Patient"),
            "a root without a type is not an element"
        );
        // A repeated backbone keeps the original element's children.
        assert!(model.known_child("Observation.component.component", "component"));
    }

    #[test]
    fn has_descendants_looks_only_below_the_path() {
        let model = model();
        assert!(model.has_descendants("Patient"));
        assert!(model.has_descendants("Patient.contact"));
        assert!(!model.has_descendants("Patient.gender"), "a leaf");
        assert!(
            !model.has_descendants("Patient.gend"),
            "a prefix of a name is not a parent"
        );
        assert!(!model.has_descendants("Pat"));
        assert!(!model.has_descendants("Zebra"));
    }

    fn paths_and_names(model: &Model) -> (Vec<String>, Vec<String>) {
        let keys: Vec<String> = model.inner.elements.keys().cloned().collect();
        let mut paths: Vec<String> = vec![String::new(), "Zebra".into(), "Patient.gend".into()];
        let mut names: Vec<String> = vec!["".into(), "x".into(), "value".into(), "family".into()];
        for key in &keys {
            paths.push(key.clone());
            paths.push(key.trim_end_matches("[x]").to_string());
            if let Some((parent, leaf)) = key.rsplit_once('.') {
                paths.push(parent.to_string());
                names.push(leaf.trim_end_matches("[x]").to_string());
                names.push(leaf.to_string());
            }
        }
        (paths, names)
    }

    #[test]
    fn a_kept_step_answers_as_the_lookups_do() {
        let model = model();
        let (paths, names) = paths_and_names(&model);
        for path in &paths {
            for name in &names {
                let step = model.step(path, name);
                assert!(Arc::ptr_eq(&step, &model.step(path, name)), "kept");
                let element_path = model
                    .canonical(&if path.is_empty() {
                        name.to_string()
                    } else {
                        format!("{path}.{name}")
                    })
                    .to_string();
                let fhir_type = model.element_types(&element_path).first().cloned();
                let child_path = match fhir_type.as_deref() {
                    Some(fhir_type)
                        if !model.has_descendants(&element_path)
                            && model.has_descendants(fhir_type) =>
                    {
                        fhir_type.to_string()
                    }
                    _ => element_path,
                };
                let at = format!("step({path:?}, {name:?})");
                assert_eq!(step.choice, model.choice_path(path, name), "{at}");
                assert_eq!(step.known, model.known_child(path, name), "{at}");
                let loaded = !model.element_types(path).is_empty() || model.is_type(path);
                assert_eq!(step.loaded, loaded, "{at}");
                assert_eq!(step.fhir_type.as_deref(), fhir_type.as_deref(), "{at}");
                assert_eq!(&*step.child_path, child_path, "{at}");
            }
        }
        // A copy of the model keeps none of them and works them out the same.
        let copy = Model {
            inner: Arc::new((*model.inner).clone()),
        };
        let step = copy.step("Patient", "contact");
        assert_eq!(&*step.child_path, "Patient.contact");
        assert!(!Arc::ptr_eq(&step, &model.step("Patient", "contact")));
    }

    #[test]
    fn the_lookups_agree_with_the_scans_they_replaced() {
        let model = model();
        let keys: Vec<String> = model.inner.elements.keys().cloned().collect();
        let mut paths: Vec<String> = vec![String::new(), "Zebra".into(), "Patient.gend".into()];
        let mut names: Vec<String> = vec!["".into(), "x".into(), "value".into(), "family".into()];
        for key in &keys {
            paths.push(key.clone());
            paths.push(key.trim_end_matches("[x]").to_string());
            if let Some((parent, leaf)) = key.rsplit_once('.') {
                paths.push(parent.to_string());
                names.push(leaf.trim_end_matches("[x]").to_string());
                names.push(leaf.to_string());
            }
        }
        for path in &paths {
            assert_eq!(
                model.has_descendants(path),
                has_descendants_by_scan(&model, path),
                "has_descendants({path:?})"
            );
            for name in &names {
                assert_eq!(
                    model.known_child(path, name),
                    known_child_by_scan(&model, path, name),
                    "known_child({path:?}, {name:?})"
                );
                assert_eq!(
                    model.is_choice(path, name),
                    is_choice_by_scan(&model, path, name),
                    "is_choice({path:?}, {name:?})"
                );
            }
        }
    }
}
