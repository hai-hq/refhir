//! FHIR XML at the edges of the document log. The engine stays JSON.

use std::borrow::Cow;
use std::collections::btree_map::{BTreeMap, Entry};
use std::collections::BTreeSet;
use std::sync::{Arc, OnceLock};

use refhir_fhirpath::html_checks;
use refhir_validate::{
    fhir_type, is_primitive, type_suffix, Cardinality, ElementDef, Schema, Structure,
};
use roxmltree::{Document, Node};
use serde_json::{json, Map, Number, Value};

const FHIR: &str = "http://hl7.org/fhir";
const XHTML: &str = "http://www.w3.org/1999/xhtml";
const XML: &str = "http://www.w3.org/XML/1998/namespace";
const SCHEMA_INSTANCE: &str = "http://www.w3.org/2001/XMLSchema-instance";

/// How deep the JSON of a body may nest: the limit serde_json puts on a JSON body, counted as it
/// counts, so what is stored can be read again. It also bounds the recursion here: a small body
/// of nested elements would otherwise overflow the stack, which aborts the whole process.
const MAX_DEPTH: usize = 128;

/// The most attributes one element may have, and the most namespace prefixes a body may declare. The
/// XML of a resource needs no more than a few of either (see [`check_cost`]).
const MAX_ATTRIBUTES: usize = 64;
const MAX_PREFIXES: usize = 16;

/// The JSON of the resource that `text` is the XML of (R4 xml.html).
///
/// XML does not say which elements repeat or what type a value has, so both are read from the
/// definitions in `schema`. An element they do not have is refused, and so is a type that is not
/// installed: a guess would store another resource than the one that was sent.
pub fn to_json(text: &str, schema: &Schema) -> Result<Value, String> {
    // An XML declaration has to be the first thing there is.
    let text = text.trim();
    check_cost(text)?;
    let document = Document::parse(text).map_err(|err| err.to_string())?;
    let reader = Reader {
        document: &document,
        schema,
    };
    reader.resource(document.root_element(), 1)
}

/// Refuses XML that would cost far more to parse than its size says. The parser compares every
/// attribute of an element with the others, and an element that declares a namespace gets a copy of
/// all that are in scope, so a body of a few megabytes could take minutes, or gigabytes.
///
/// This reads what is well formed as the parser does. What is not, the parser stops at.
fn check_cost(text: &str) -> Result<(), String> {
    const SKIPPED: [(&str, &str); 3] = [("<!--", "-->"), ("<![CDATA[", "]]>"), ("<?", "?>")];
    let mut prefixes = BTreeSet::new();
    let mut rest = text;
    while let Some(start) = rest.find('<') {
        rest = &rest[start..];
        if let Some((open, close)) = SKIPPED.iter().find(|(open, _)| rest.starts_with(open)) {
            let Some((_, after)) = rest[open.len()..].split_once(close) else {
                return Ok(());
            };
            rest = after;
            continue;
        }
        let mut attributes = 0;
        loop {
            // The end of the tag, or the start of an attribute's value.
            let Some(at) = rest.find(['>', '"', '\'']) else {
                return Ok(());
            };
            let (before, mark) = (&rest[..at], &rest[at..=at]);
            rest = &rest[at + 1..];
            if mark == ">" {
                break;
            }
            attributes += 1;
            if attributes > MAX_ATTRIBUTES {
                return Err(format!(
                    "an element has more than {MAX_ATTRIBUTES} attributes"
                ));
            }
            if let Some((_, prefix)) = before.rsplit_once("xmlns:") {
                prefixes
                    .insert(prefix.trim_end_matches(|ch: char| ch == '=' || ch.is_whitespace()));
                if prefixes.len() > MAX_PREFIXES {
                    return Err(format!(
                        "it declares more than {MAX_PREFIXES} namespace prefixes"
                    ));
                }
            }
            let Some((_, after)) = rest.split_once(mark) else {
                return Ok(());
            };
            rest = after;
        }
    }
    Ok(())
}

struct Reader<'a> {
    document: &'a Document<'a>,
    schema: &'a Schema,
}

/// Where the elements inside an element are defined: below `path` in `structure`.
#[derive(Clone, Copy)]
struct Place<'s> {
    structure: &'s Structure,
    path: &'s str,
}

impl<'s> Place<'s> {
    fn of(structure: &'s Structure) -> Self {
        Place {
            structure,
            path: structure.root_path(),
        }
    }

    fn is_resource(&self) -> bool {
        self.structure.kind == "resource" && self.path == self.structure.root_path()
    }

    fn is_extension(&self) -> bool {
        self.path == "Extension"
    }
}

/// What the definitions say of an element.
struct Definition<'s> {
    /// The element itself, where the elements inside a backbone element are defined.
    place: Option<Place<'s>>,
    /// The code of its type; empty for one that is defined by reference to another element.
    code: &'s str,
    repeats: bool,
    /// Where the element is among those beside it, which is the order that XML has them in.
    position: usize,
}

impl<'s> Definition<'s> {
    /// Where the elements inside the element are defined: beside it, for a backbone element, or by
    /// its type, when that is `installed`.
    fn inside(&self, installed: Option<&'s Structure>) -> Option<Place<'s>> {
        let inline = matches!(fhir_type(self.code), "" | "Element" | "BackboneElement");
        self.place
            .filter(|_| inline)
            .or_else(|| installed.map(Place::of))
    }
}

/// The elements with one name inside an element.
struct Member<'s> {
    definition: Definition<'s>,
    /// The value of each, null for a primitive with none.
    values: Vec<Value>,
    /// What each primitive has besides its value (its id and extensions), or null.
    extras: Vec<Value>,
}

impl<'a> Reader<'a> {
    /// `depth` is how many arrays and objects the value is inside, itself included.
    fn resource(&self, node: Node<'a, 'a>, depth: usize) -> Result<Value, String> {
        self.nests(node, depth)?;
        self.in_namespace(node, FHIR)?;
        let name = node.tag_name().name();
        let Some(structure) = self.schema.base_type(name) else {
            return Err(self.at(node, format!("the definition of {name} is not installed")));
        };
        if structure.kind != "resource" {
            return Err(self.at(node, format!("{name} is not a resource")));
        }
        let mut object = self.attributes(node, &[])?;
        object.insert("resourceType".into(), Value::String(name.into()));
        self.members(node, Some(Place::of(&structure)), depth, &mut object)?;
        Ok(Value::Object(object))
    }

    /// Adds the elements inside `node` to `object`, which is `depth` deep. `place` is where they
    /// are defined; a primitive has none, since only extensions can be inside it.
    fn members(
        &self,
        node: Node<'a, 'a>,
        place: Option<Place<'_>>,
        depth: usize,
        object: &mut Map<String, Value>,
    ) -> Result<(), String> {
        let mut members: BTreeMap<&str, Member<'_>> = BTreeMap::new();
        let elements = Elements::of(place);
        for child in self.inside(node)? {
            let name = child.tag_name().name();
            let parent = || place.map_or(node.tag_name().name(), |place| place.path);
            let member = match members.entry(name) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    if place.is_some_and(|place| is_attribute(place, name)) {
                        let message = format!("{}.{name} is an attribute in XML", parent());
                        return Err(self.at(child, message));
                    }
                    let Some(definition) = elements.definition(name) else {
                        let message = format!("{} has no element {name}", parent());
                        return Err(self.at(child, message));
                    };
                    entry.insert(Member {
                        definition,
                        values: Vec::new(),
                        extras: Vec::new(),
                    })
                }
            };
            let label = || format!("{}.{name}", parent());
            let repeats = member.definition.repeats;
            if !repeats && !member.values.is_empty() {
                return Err(self.at(child, format!("{} must not repeat", label())));
            }
            let depth = depth + usize::from(repeats);
            self.nests(child, depth)?;
            let (value, extra) = self.element(child, &member.definition, depth, &label)?;
            member.values.push(value);
            member.extras.push(extra);
        }
        for (name, member) in members {
            let mut insert = |key: String, mut values: Vec<Value>| {
                if values.iter().all(Value::is_null) {
                    return;
                }
                let value = if member.definition.repeats {
                    Value::Array(values)
                } else {
                    values.remove(0)
                };
                object.insert(key, value);
            };
            insert(name.to_string(), member.values);
            insert(format!("_{name}"), member.extras);
        }
        Ok(())
    }

    /// The value of one element, and what a primitive has besides it. `depth` is how many arrays
    /// and objects the element is inside.
    fn element(
        &self,
        node: Node<'a, 'a>,
        definition: &Definition<'_>,
        depth: usize,
        label: &dyn Fn() -> String,
    ) -> Result<(Value, Value), String> {
        let code = fhir_type(definition.code);
        if code == "xhtml" {
            self.in_namespace(node, XHTML)?;
            return Ok((Value::String(self.narrative(node)?), Value::Null));
        }
        self.in_namespace(node, FHIR)?;
        if is_primitive(code) {
            let mut extra = self.attributes(node, &["id", "value"])?;
            let value = match extra.remove("value") {
                Some(Value::String(text)) => primitive(code, text),
                _ => Value::Null,
            };
            self.members(node, None, depth + 1, &mut extra)?;
            if value.is_null() && extra.is_empty() {
                return Err(self.at(node, format!("{} is empty", label())));
            }
            if extra.is_empty() {
                return Ok((value, Value::Null));
            }
            self.nests(node, depth + 1)?;
            return Ok((value, Value::Object(extra)));
        }
        let installed = self.schema.base_type(code);
        if code == "Resource" || installed.as_ref().is_some_and(|it| it.kind == "resource") {
            self.attributes(node, &[])?;
            return match self.inside(node)?[..] {
                [resource] => Ok((self.resource(resource, depth + 1)?, Value::Null)),
                _ => Err(self.at(node, format!("{} holds one resource", label()))),
            };
        }
        let Some(place) = definition.inside(installed.as_deref()) else {
            let message = format!("the definition of {code} is not installed");
            return Err(self.at(node, format!("{}: {message}", label())));
        };
        let allowed: &[&str] = match place.is_extension() {
            true => &["id", "url"],
            false => &["id"],
        };
        self.nests(node, depth + 1)?;
        let mut object = self.attributes(node, allowed)?;
        self.members(node, Some(place), depth + 1, &mut object)?;
        if object.is_empty() {
            return Err(self.at(node, format!("{} is empty", label())));
        }
        Ok((Value::Object(object), Value::Null))
    }

    /// The elements inside `node`, where text has no meaning.
    fn inside(&self, node: Node<'a, 'a>) -> Result<Vec<Node<'a, 'a>>, String> {
        let is_words = |it: &Node| it.is_text() && !it.text().unwrap_or("").trim().is_empty();
        match node.children().find(is_words) {
            Some(text) => Err(self.at(text, "text is only allowed in a narrative".into())),
            None => Ok(node.children().filter(Node::is_element).collect()),
        }
    }

    /// The attributes of `node`, each of which has to be `allowed`. Those of XML Schema, such as
    /// `xsi:schemaLocation`, say nothing about the resource.
    fn attributes(
        &self,
        node: Node<'a, 'a>,
        allowed: &[&str],
    ) -> Result<Map<String, Value>, String> {
        let mut object = Map::new();
        for attribute in node.attributes() {
            let name = attribute.name();
            match attribute.namespace() {
                Some(SCHEMA_INSTANCE) => {}
                None if allowed.contains(&name) => {
                    object.insert(name.into(), Value::String(attribute.value().into()));
                }
                _ => {
                    let element = node.tag_name().name();
                    let message = format!("the attribute {name} is not allowed on {element}");
                    return Err(self.at(node, message));
                }
            }
        }
        Ok(object)
    }

    /// The `div` of a narrative, which is a string in JSON: as it was written, when that stands on
    /// its own, or else written again.
    fn narrative(&self, div: Node<'a, 'a>) -> Result<String, String> {
        let written = &self.document.input_text()[div.range()];
        // Its namespace can also be declared further out, or have a prefix.
        let declared_outside =
            div.parent().and_then(|parent| parent.default_namespace()) == Some(XHTML);
        let prefixed = |node: Node| {
            let tag = &self.document.input_text()[node.range()][1..];
            let end = tag.find(|ch: char| ch.is_whitespace() || matches!(ch, '>' | '/'));
            let foreign = |name: Option<&str>| name.is_some_and(|name| name != XML);
            tag[..end.unwrap_or(tag.len())].contains(':')
                || node.attributes().any(|it| foreign(it.namespace()))
        };
        if !declared_outside
            && !written.contains("<![CDATA[")
            && !div
                .descendants()
                .any(|node| node.is_element() && prefixed(node))
        {
            // XML has one line ending, whatever the document was written with.
            return Ok(match written.contains('\r') {
                true => written.replace("\r\n", "\n").replace('\r', "\n"),
                false => written.to_string(),
            });
        }
        let mut out = String::with_capacity(written.len());
        self.write_xhtml(div, 1, &mut out)?;
        Ok(out)
    }

    fn write_xhtml(
        &self,
        node: Node<'a, 'a>,
        depth: usize,
        out: &mut String,
    ) -> Result<(), String> {
        self.nests(node, depth)?;
        self.in_namespace(node, XHTML)?;
        let name = node.tag_name().name();
        out.push('<');
        out.push_str(name);
        if depth == 1 {
            out.push_str(&format!(" xmlns=\"{XHTML}\""));
        }
        for attribute in node.attributes() {
            let prefix = match attribute.namespace() {
                None => "",
                Some(XML) => "xml:",
                Some(_) => continue,
            };
            out.push_str(&format!(" {prefix}{}=\"", attribute.name()));
            escape(attribute.value(), true, out);
            out.push('"');
        }
        if !node.has_children() {
            out.push_str("/>");
            return Ok(());
        }
        out.push('>');
        for child in node.children() {
            if child.is_element() {
                self.write_xhtml(child, depth + 1, out)?;
            } else if child.is_text() {
                escape(child.text().unwrap_or(""), false, out);
            }
        }
        out.push_str(&format!("</{name}>"));
        Ok(())
    }

    fn nests(&self, node: Node, depth: usize) -> Result<(), String> {
        if depth < MAX_DEPTH {
            return Ok(());
        }
        Err(self.at(node, format!("it nests deeper than {MAX_DEPTH} levels")))
    }

    /// Checks the namespace of `node`. One with none at all is read as FHIR's.
    fn in_namespace(&self, node: Node, namespace: &str) -> Result<(), String> {
        match node.tag_name().namespace() {
            Some(found) if found == namespace => Ok(()),
            None if namespace == FHIR => Ok(()),
            _ => {
                let name = node.tag_name().name();
                Err(self.at(node, format!("{name} is not in the namespace {namespace}")))
            }
        }
    }

    /// `message`, with the line and column that `node` is at.
    fn at(&self, node: Node, message: String) -> String {
        let position = self.document.text_pos_at(node.range().start);
        format!("{message} at {position}")
    }
}

/// Whether `name` is an attribute in XML: the id of an element that is not a resource, and the url
/// of an extension.
fn is_attribute(place: Place<'_>, name: &str) -> bool {
    match name {
        "id" => !place.is_resource(),
        "url" => place.is_extension(),
        _ => false,
    }
}

/// The definitions of the elements inside an element.
struct Elements<'s> {
    place: Option<Place<'s>>,
    /// In the order of the definition.
    defined: Vec<&'s ElementDef>,
}

impl<'s> Elements<'s> {
    fn of(place: Option<Place<'s>>) -> Self {
        let defined = place.map(|place| place.structure.direct_children(place.path));
        Elements {
            place,
            defined: defined.unwrap_or_default(),
        }
    }

    fn definition(&self, name: &str) -> Option<Definition<'s>> {
        self.defined(name).or_else(|| self.infrastructure(name))
    }

    fn defined(&self, name: &str) -> Option<Definition<'s>> {
        let structure = self.place?.structure;
        // XML allows a dot in a name, and `contact.name` is how a path in `Patient.contact` ends.
        if name.contains('.') {
            return None;
        }
        let is_called = |it: &&ElementDef| {
            let before = it.path.strip_suffix(name);
            before.is_some_and(|path| path.ends_with('.'))
        };
        // `valueQuantity` is `value[x]` with the type Quantity.
        let choice = |it: &&'s ElementDef| {
            let base = it.path.strip_suffix("[x]")?.rsplit('.').next()?;
            let suffix = name.strip_prefix(base)?;
            let mut codes = it.types.iter().map(|item| item.code.as_str());
            codes.find(|code| code.len() == suffix.len() && type_suffix(code) == suffix)
        };
        let (position, code) = match self.defined.iter().position(is_called) {
            Some(position) => {
                let first = self.defined[position].types.first();
                (position, first.map_or("", |item| item.code.as_str()))
            }
            None => {
                let mut elements = self.defined.iter().enumerate();
                elements.find_map(|(position, it)| Some((position, choice(it)?)))?
            }
        };
        let element = self.defined[position];
        Some(Definition {
            place: Some(Place {
                structure,
                path: &element.path,
            }),
            code,
            repeats: !matches!(element.max, Cardinality::Zero | Cardinality::One),
            position,
        })
    }

    /// The elements every resource has, and the extensions every element has, for a definition
    /// that does not list them. The validator allows them there too.
    fn infrastructure(&self, name: &str) -> Option<Definition<'static>> {
        let (code, repeats) = match name {
            "extension" => ("Extension", true),
            _ if !self.place.is_some_and(|place| place.is_resource()) => return None,
            "modifierExtension" => ("Extension", true),
            "contained" => ("Resource", true),
            "id" => ("id", false),
            "implicitRules" => ("uri", false),
            "language" => ("code", false),
            "meta" => ("Meta", false),
            "text" => ("Narrative", false),
            _ => return None,
        };
        Some(Definition {
            place: None,
            code,
            repeats,
            position: usize::MAX,
        })
    }
}

/// The value of a primitive as JSON has it. Text that is not one of its type stays text, which the
/// validator refuses as it does in JSON.
fn primitive(code: &str, text: String) -> Value {
    let read = match code {
        "boolean" => text.parse().map(Value::Bool).ok(),
        // Read by serde_json, so a decimal keeps its digits.
        "decimal" | "integer" | "positiveInt" | "unsignedInt" => {
            text.parse::<Number>().map(Value::Number).ok()
        }
        _ => None,
    };
    read.unwrap_or(Value::String(text))
}

/// The XML of the resource that `value` is the JSON of (R4 xml.html), which [`to_json`] reads.
///
/// The elements are in the order of their definitions in `schema`, as XML has to have them. Nothing
/// is refused, since this writes answers: the elements of a type that is not installed are in the
/// order JSON has them (an `OperationOutcome` is always in order, see [`OUTCOME`]), and a key that
/// cannot be the name of an element is left out.
pub fn from_json(value: &Value, schema: &Schema) -> String {
    let mut writer = Writer {
        schema,
        out: String::new(),
    };
    if let Value::Object(resource) = value {
        writer.resource(resource, Some(FHIR));
    }
    writer.out
}

/// What an error is made of, each element with its type, as R4 has them. A server with nothing
/// installed answers errors too, and those have their elements in order all the same.
const OUTCOME: &[(&str, &[(&str, &str)])] = &[
    (
        "OperationOutcome",
        &[
            ("id", "string"),
            ("meta", "Meta"),
            ("implicitRules", "uri"),
            ("language", "code"),
            ("text", "Narrative"),
            ("contained", "Resource"),
            ("extension", "Extension"),
            ("modifierExtension", "Extension"),
            ("issue", "BackboneElement"),
            ("issue.id", "string"),
            ("issue.extension", "Extension"),
            ("issue.modifierExtension", "Extension"),
            ("issue.severity", "code"),
            ("issue.code", "code"),
            ("issue.details", "CodeableConcept"),
            ("issue.diagnostics", "string"),
            ("issue.location", "string"),
            ("issue.expression", "string"),
        ],
    ),
    (
        "Narrative",
        &[
            ("id", "string"),
            ("extension", "Extension"),
            ("status", "code"),
            ("div", "xhtml"),
        ],
    ),
    (
        "CodeableConcept",
        &[
            ("id", "string"),
            ("extension", "Extension"),
            ("coding", "Coding"),
            ("text", "string"),
        ],
    ),
    (
        "Coding",
        &[
            ("id", "string"),
            ("extension", "Extension"),
            ("system", "uri"),
            ("version", "string"),
            ("code", "code"),
            ("display", "string"),
            ("userSelected", "boolean"),
        ],
    ),
];

/// [`OUTCOME`] as definitions.
fn outcome() -> &'static Schema {
    static SCHEMA: OnceLock<Schema> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        let definitions: Vec<Value> = OUTCOME
            .iter()
            .map(|(name, elements)| {
                let inside = elements.iter().map(|(path, code)| {
                    json!({"path": format!("{name}.{path}"), "type": [{"code": code}]})
                });
                let elements: Vec<Value> = std::iter::once(json!({"path": name}))
                    .chain(inside)
                    .collect();
                json!({
                    "resourceType": "StructureDefinition",
                    "url": format!("{FHIR}/StructureDefinition/{name}"),
                    "type": name,
                    "kind": if *name == "OperationOutcome" { "resource" } else { "complex-type" },
                    "derivation": "specialization",
                    "snapshot": {"element": elements}
                })
            })
            .collect();
        Schema::from_definitions(&definitions)
    })
}

struct Writer<'a> {
    schema: &'a Schema,
    out: String,
}

impl Writer<'_> {
    fn definition(&self, name: &str) -> Option<Arc<Structure>> {
        self.schema
            .base_type(name)
            .or_else(|| outcome().base_type(name))
    }

    /// The element with the name of its type that a resource is. `namespace` is that of the
    /// document, for the resource that is all of it.
    fn resource(&mut self, resource: &Map<String, Value>, namespace: Option<&str>) {
        let name = resource
            .get("resourceType")
            .and_then(Value::as_str)
            .filter(|name| is_name(name))
            .unwrap_or("Resource");
        let installed = self.definition(name);
        let place = installed.as_deref().map(Place::of);
        let attributes = [("xmlns", namespace.map(Cow::Borrowed))];
        self.tag(name, &attributes, |writer| {
            writer.members(resource, place, &["resourceType"]);
        });
    }

    /// The elements inside an element, without those that are `written` as something else.
    fn members(&mut self, object: &Map<String, Value>, place: Option<Place<'_>>, written: &[&str]) {
        let elements = Elements::of(place);
        let mut members = Vec::with_capacity(object.len());
        for key in object.keys() {
            // What a primitive has besides its value is written with the value.
            let name = match key.strip_prefix('_') {
                Some(name) if object.contains_key(name) => continue,
                Some(name) => name,
                None => key,
            };
            if !written.contains(&name) && is_name(name) {
                members.push((name, elements.definition(name)));
            }
        }
        members.sort_by_key(|(_, it)| it.as_ref().map_or(usize::MAX, |it| it.position));
        let has_extras = object.keys().any(|key| key.starts_with('_'));
        for (name, definition) in members {
            let values = items(object.get(name));
            let extras = match has_extras {
                true => items(object.get(&format!("_{name}"))),
                false => &[],
            };
            for index in 0..values.len().max(extras.len()) {
                let value = values.get(index).unwrap_or(&Value::Null);
                self.element(name, value, extras.get(index), definition.as_ref());
            }
        }
    }

    /// One element. `extra` is what a primitive has besides its value.
    fn element(
        &mut self,
        name: &str,
        value: &Value,
        extra: Option<&Value>,
        definition: Option<&Definition<'_>>,
    ) {
        match value {
            Value::Object(object) => {
                let installed = definition.and_then(|it| self.definition(fhir_type(it.code)));
                let place = definition.and_then(|it| it.inside(installed.as_deref()));
                // An `ExampleScenario.instance` has an element of this name, and is no resource.
                let is_element = || Elements::of(place).defined("resourceType").is_some();
                if object.get("resourceType").is_some_and(Value::is_string) && !is_element() {
                    return self.tag(name, &[], |writer| writer.resource(object, None));
                }
                let written: &[&str] = match name {
                    "extension" | "modifierExtension" => &["id", "url"],
                    _ => &["id"],
                };
                let attributes: Vec<_> = written
                    .iter()
                    .map(|name| (*name, object.get(*name).and_then(scalar)))
                    .collect();
                self.tag(name, &attributes, |writer| {
                    writer.members(object, place, written);
                });
            }
            Value::String(div)
                if name == "div" && definition.is_none_or(|it| fhir_type(it.code) == "xhtml") =>
            {
                self.narrative(div);
            }
            _ => {
                let extra = extra.and_then(Value::as_object);
                if value.is_null() && extra.is_none() {
                    return;
                }
                let id = extra.and_then(|extra| extra.get("id")).and_then(scalar);
                self.tag(name, &[("id", id), ("value", scalar(value))], |writer| {
                    if let Some(extra) = extra {
                        writer.members(extra, None, &["id"]);
                    }
                });
            }
        }
    }

    /// The `div` of a narrative: as it was stored, when it is [`markup`] that a document can have,
    /// or else as the text of one. What a client stored is never the markup of anything else.
    fn narrative(&mut self, div: &str) {
        if let Some(markup) = markup(div) {
            return self.out.push_str(markup);
        }
        let attributes = [("xmlns", Some(Cow::Borrowed(XHTML)))];
        self.tag("div", &attributes, |writer| {
            escape(div_content(div), false, &mut writer.out);
        });
    }

    fn tag(
        &mut self,
        name: &str,
        attributes: &[(&str, Option<Cow<'_, str>>)],
        inside: impl FnOnce(&mut Self),
    ) {
        self.out.push('<');
        self.out.push_str(name);
        for (name, value) in attributes {
            if let Some(value) = value {
                self.out.push(' ');
                self.out.push_str(name);
                self.out.push_str("=\"");
                escape(value, true, &mut self.out);
                self.out.push('"');
            }
        }
        self.out.push('>');
        let start = self.out.len();
        inside(self);
        if self.out.len() == start {
            self.out.pop();
            self.out.push_str("/>");
        } else {
            self.out.push_str("</");
            self.out.push_str(name);
            self.out.push('>');
        }
    }
}

/// The repetitions of an element, which is an array in JSON only when it can repeat.
fn items(value: Option<&Value>) -> &[Value] {
    match value {
        None => &[],
        Some(Value::Array(items)) => items,
        Some(item) => std::slice::from_ref(item),
    }
}

/// The text of a value that is not an array or an object.
fn scalar(value: &Value) -> Option<Cow<'_, str>> {
    match value {
        Value::String(text) => Some(Cow::Borrowed(text)),
        Value::Bool(_) | Value::Number(_) => Some(Cow::Owned(value.to_string())),
        Value::Null | Value::Array(_) | Value::Object(_) => None,
    }
}

/// The element that `div` is, when it is one that FHIR allows and can be put in a document as it is.
///
/// `html_checks` holds it to the elements of a narrative, with no script. It reads names as HTML
/// has them, so the namespaces are checked here: `<a xmlns="http://www.w3.org/2000/svg">` is a link
/// too, whose address is in another attribute.
fn markup(div: &str) -> Option<&str> {
    let div = div.trim();
    if !html_checks(div) || check_cost(div).is_err() {
        return None;
    }
    let document = Document::parse(div).ok()?;
    let root = document.root_element();
    let allowed = |node: Node| {
        let known = |namespace: Option<&str>| matches!(namespace, None | Some(XML));
        !node.is_pi()
            && (!node.is_element()
                || (node.tag_name().namespace() == Some(XHTML)
                    && node.attributes().all(|it| known(it.namespace()))))
    };
    (root.tag_name().name() == "div" && root.descendants().all(allowed)).then(|| &div[root.range()])
}

/// Adds `text` to `out` with what XML would read as something else escaped. In an `attribute` that
/// includes line breaks and tabs, which are read as spaces there. A character that XML cannot have
/// in any form becomes U+FFFD.
fn escape(text: &str, attribute: bool, out: &mut String) {
    let mut written = 0;
    for (at, ch) in text.char_indices() {
        let escaped = match ch {
            '&' => "&amp;",
            '<' => "&lt;",
            '>' => "&gt;",
            '\r' => "&#13;",
            '"' if attribute => "&quot;",
            '\n' if attribute => "&#10;",
            '\t' if attribute => "&#9;",
            '\n' | '\t' => continue,
            '\0'..='\u{1f}' | '\u{fffe}' | '\u{ffff}' => "\u{fffd}",
            _ => continue,
        };
        out.push_str(&text[written..at]);
        out.push_str(escaped);
        written = at + ch.len_utf8();
    }
    out.push_str(&text[written..]);
}

/// What is inside a narrative's outer `<div>`.
fn div_content(div: &str) -> &str {
    let trimmed = div.trim();
    if !trimmed.starts_with("<div") {
        return div;
    }
    match (trimmed.find('>'), trimmed.rfind("</div>")) {
        (Some(open), Some(close)) if open < close => &trimmed[open + 1..close],
        _ => div,
    }
}

/// Whether `name` can be the name of an element.
fn is_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
}

#[cfg(test)]
mod tests {
    use refhir_validate::Schema;
    use serde_json::{json, Value};

    /// The definitions the tests here use, as R4 publishes them.
    fn schema() -> Schema {
        let definitions: Vec<Value> = [
            "Bundle",
            "Element",
            "ExampleScenario",
            "Extension",
            "Narrative",
            "Observation",
            "Organization",
            "Parameters",
            "Patient",
            "Quantity",
            "decimal",
        ]
        .iter()
        .map(|name| {
            let path = refhir_fhir::r4_dir().join(format!("StructureDefinition-{name}.json"));
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
        })
        .collect();
        Schema::from_definitions(&definitions)
    }

    /// A Patient with `levels` extensions, each inside the one before.
    fn nested(levels: usize) -> String {
        format!(
            "<Patient xmlns=\"http://hl7.org/fhir\">{}<valueCode value=\"x\"/>{}</Patient>",
            "<extension url=\"u\">".repeat(levels),
            "</extension>".repeat(levels)
        )
    }

    #[test]
    fn deep_nesting_is_refused_not_a_stack_overflow() {
        let schema = schema();
        let error = super::to_json(&nested(100_000), &schema).unwrap_err();
        assert!(error.contains("deeper"), "{error}");
        // The deepest that is read is the deepest that serde_json reads back: the Patient, and an
        // array and an object for each extension.
        let deepest = super::to_json(&nested(63), &schema).unwrap().to_string();
        assert!(serde_json::from_str::<Value>(&deepest).is_ok());
        let error = super::to_json(&nested(64), &schema).unwrap_err();
        assert!(error.contains("deeper"), "{error}");
        let deeper = format!("[[{deepest}]]");
        assert!(serde_json::from_str::<Value>(&deeper).is_err());
        // A narrative is text in JSON, and its elements do not count there. Written again, they do.
        let narrative = |open: &str, close: &str| {
            format!(
                "<Patient xmlns=\"http://hl7.org/fhir\" xmlns:h=\"http://www.w3.org/1999/xhtml\"><text>{}{}</text></Patient>",
                open.repeat(100_000),
                close.repeat(100_000)
            )
        };
        let error = super::to_json(&narrative("<h:div>", "</h:div>"), &schema).unwrap_err();
        assert!(error.contains("deeper"), "{error}");
    }

    #[test]
    fn xml_that_costs_more_than_its_size_is_refused() {
        let schema = schema();
        let attributes: String = (0..60_000).map(|n| format!(" a{n}=\"\"")).collect();
        let elements = format!("<extension{attributes}/>").repeat(40);
        let started = std::time::Instant::now();
        let body = format!("<Patient xmlns=\"http://hl7.org/fhir\">{elements}</Patient>");
        let error = super::to_json(&body, &schema).unwrap_err();
        assert!(error.contains("attributes"), "{error}");
        let (open, close): (String, String) = (0..60_000)
            .map(|n| (format!("<e xmlns:p{n}='u'>"), "</e>"))
            .unzip();
        let error = super::to_json(&format!("{open}{close}"), &schema).unwrap_err();
        assert!(error.contains("prefixes"), "{error}");
        // Tags that never end are one pass too.
        assert!(super::to_json(&"<".repeat(10_000_000), &schema).is_err());
        assert!(started.elapsed().as_secs() < 20, "{:?}", started.elapsed());
        // Quotes and tags in a comment, in CDATA or in a value are none of the element's.
        let fine = "<!-- <a b='\" --><Patient xmlns=\"http://hl7.org/fhir\"><language value='<![CDATA['/></Patient>";
        let error = super::to_json(fine, &schema).unwrap_err();
        assert!(error.contains("'<'"), "{error}");
    }

    #[test]
    fn a_narrative_is_the_text_that_was_sent() {
        let schema = schema();
        let div = |xml: &str| super::to_json(xml, &schema).unwrap()["text"]["div"].clone();
        let whole = |attributes: &str, inside: &str| {
            format!("<Patient xmlns=\"http://hl7.org/fhir\"{attributes}><text>{inside}</text></Patient>")
        };
        // As it is written: entities, quotes, comments, space.
        let written = "<div xmlns=\"http://www.w3.org/1999/xhtml\" title='a \"b\"'>\n <p>1 &lt; 2 &amp; &quot;x&quot;&#160;<br/></p><!-- c --></div>";
        assert_eq!(div(&whole("", written)), written);
        // With the one line ending XML has.
        let ending = "<div xmlns=\"http://www.w3.org/1999/xhtml\">a\r\nb\rc</div>";
        assert_eq!(
            div(&whole("", ending)),
            "<div xmlns=\"http://www.w3.org/1999/xhtml\">a\nb\nc</div>"
        );
        // Written again when its namespace is declared further out or has a prefix.
        let expected = "<div xmlns=\"http://www.w3.org/1999/xhtml\" xml:lang=\"en\"><p class=\"a &amp; b\">1 &lt; 2<br/></p></div>";
        assert_eq!(
            div(&whole(
                " xmlns:h=\"http://www.w3.org/1999/xhtml\"",
                "<h:div xml:lang=\"en\"><h:p class=\"a &amp; b\"><!-- c -->1 &lt; 2<h:br/></h:p></h:div>"
            )),
            expected
        );
        assert_eq!(
            div("<f:Patient xmlns:f=\"http://hl7.org/fhir\" xmlns=\"http://www.w3.org/1999/xhtml\"><f:text><div xml:lang=\"en\"><p class=\"a &amp; b\"><![CDATA[1 < 2]]><br/></p></div></f:text></f:Patient>"),
            expected
        );
    }

    #[test]
    fn the_examples_of_r4_have_the_json_that_r4_gives_them() {
        let schema = schema();
        let xml = include_str!("testdata/xml/parameters-example.xml");
        let error = super::to_json(xml, &schema).unwrap_err();
        // The names of the Patient in it are HumanNames, which this schema does not have.
        assert!(
            error.contains("Patient.name: the definition of HumanName is not installed"),
            "{error}"
        );
        let bundle: Value = serde_json::from_str(include_str!(
            "testdata/xml/bundle-request-medsallergies.json"
        ))
        .unwrap();
        let xml = include_str!("testdata/xml/bundle-request-medsallergies.xml");
        assert_eq!(super::to_json(xml, &schema), Ok(bundle));
    }

    #[test]
    fn what_xml_schema_adds_is_passed_over() {
        let xml = "<Patient xmlns=\"http://hl7.org/fhir\" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" xsi:schemaLocation=\"http://hl7.org/fhir ../../fhir-single.xsd\"><active value=\"true\"/></Patient>";
        assert_eq!(
            super::to_json(xml, &schema()),
            Ok(json!({"resourceType": "Patient", "active": true}))
        );
    }

    #[test]
    fn narrative_and_names_cannot_write_markup() {
        let written = |div: &str| {
            let patient = json!({
                "resourceType": "Patient",
                "text": {"status": "generated", "div": div},
                "a><script>y()</script><b": "z",
                "name": [{"family": "O'Neil <b>"}]
            });
            super::from_json(&patient, &schema())
        };
        let xhtml =
            |inside: &str| format!("<div xmlns=\"http://www.w3.org/1999/xhtml\">{inside}</div>");
        // A narrative that FHIR allows is markup, as it was written.
        let fine = xhtml("<p class='a'>1 &lt; 2<br/></p><!-- c -->");
        let xml = written(&fine);
        assert!(
            xml.contains(&format!("<text><status value=\"generated\"/>{fine}</text>")),
            "{xml}"
        );
        assert!(
            xml.contains("O'Neil &lt;b&gt;") && !xml.contains("script"),
            "{xml}"
        );
        // Any other is the text of one, so that nothing in it is an element of the document.
        for (inside, escaped) in [
            ("<script>x()</script>", "&lt;script&gt;x()&lt;/script&gt;"),
            // Its name is that of a link of XHTML, but in SVG another attribute has the address.
            (
                "<a xmlns=\"http://www.w3.org/2000/svg\" xmlns:x=\"http://www.w3.org/1999/xlink\" x:href=\"javascript:y()\">z</a>",
                "&lt;a xmlns=",
            ),
            // Script without an element for it: an event, an address, and an address in disguise.
            ("<p onclick=\"x()\">a</p>", "&lt;p onclick="),
            ("<p OnClick='x()'>a</p>", "&lt;p OnClick="),
            ("<a href=\"javascript:x()\">a</a>", "&lt;a href="),
            ("<a href=\" &#x6A;ava&#115;cript&#58;x()\">a</a>", "&lt;a href="),
            ("<a href=\"java&#10;script:x()\">a</a>", "&lt;a href="),
            ("<img src=\"vbscript:x()\"/>a", "&lt;img src="),
            // What FHIR has no use for: a form, a frame, an object, a style sheet, a drawing.
            ("<form action=\"x\">a</form>", "&lt;form"),
            ("<iframe src=\"x\"/>a", "&lt;iframe"),
            ("<object data=\"x\"/>a", "&lt;object"),
            ("<style>a{}</style>", "&lt;style"),
            ("<svg xmlns=\"http://www.w3.org/2000/svg\" onload=\"x()\"/>a", "&lt;svg"),
            // An allowed name in a namespace where it is another element, also with a prefix.
            ("<p xmlns=\"http://www.w3.org/2000/svg\">a</p>", "&lt;p xmlns="),
            (
                "<h:script xmlns:h=\"http://www.w3.org/1999/xhtml\">x()</h:script>",
                "&lt;h:script",
            ),
            // What a reader of XML does with text: another document, a section, an instruction.
            ("<![CDATA[<script>x()</script>]]>", "&lt;![CDATA["),
            ("<?xml-stylesheet href=\"x\"?>a", "&lt;?xml-stylesheet"),
            ("&lt;script&gt;&x;", "&amp;lt;script&amp;gt;&amp;x;"),
            // Not XML: an entity of HTML, an attribute that is there twice.
            ("a&nbsp;b", "a&amp;nbsp;b"),
            ("<p id=\"a\" id=\"b\">c</p>", "&lt;p id="),
            // The end of the div, and what would be the document's after it.
            ("a</div></text><active value=\"true\"/><text><div>b", "a&lt;/div&gt;&lt;/text&gt;"),
        ] {
            let xml = written(&xhtml(inside));
            let document = roxmltree::Document::parse(&xml).unwrap_or_else(|err| panic!("{err}: {xml}"));
            let is_div = |it: &roxmltree::Node| it.tag_name().name() == "div";
            let div = document.descendants().find(is_div).unwrap();
            assert_eq!(div.text(), Some(inside), "{xml}");
            assert_eq!(div.children().count(), 1, "{xml}");
            assert!(xml.contains(escaped), "{xml}");
        }
        // A document of its own, whose entity would be the script.
        let entity = format!(
            "<!DOCTYPE div [<!ENTITY e \"<script>x()</script>\">]>{}",
            xhtml("&e;")
        );
        let xml = written(&entity);
        assert!(!xml.contains("<script") && !xml.contains("<!"), "{xml}");
        // Text that only looks like markup is text in a narrative that is allowed, and stays it.
        let quoted = xhtml("&lt;script&gt;x()&lt;/script&gt;");
        assert!(written(&quoted).contains(&quoted), "{}", written(&quoted));
    }

    #[test]
    fn a_value_is_read_from_xml_as_it_was() {
        let schema = schema();
        let patient = json!({"resourceType": "Patient", "active": true,
            "extension": [{"url": "http://example.org/a?b=1&c=\"2\"", "valueString": "one\ntwo\r\n\tthree  <four> & 'five'"}]});
        let xml = super::from_json(&patient, &schema);
        assert_eq!(super::to_json(&xml, &schema), Ok(patient), "{xml}");
        // XML has no way to write these characters.
        let control = json!({"resourceType": "Patient", "language": "a\u{1}b\u{ffff}c"});
        let xml = super::from_json(&control, &schema);
        assert!(xml.contains("\"a\u{fffd}b\u{fffd}c\""), "{xml}");
    }

    #[test]
    fn an_element_can_be_called_resource_type() {
        let schema = schema();
        let scenario = json!({"resourceType": "ExampleScenario", "status": "draft",
            "instance": [{"resourceId": "a", "resourceType": "Patient", "name": "A"}]});
        let xml = super::from_json(&scenario, &schema);
        assert!(
            xml.contains("<instance><resourceId value=\"a\"/><resourceType value=\"Patient\"/><name value=\"A\"/></instance>"),
            "{xml}"
        );
        assert_eq!(super::to_json(&xml, &schema), Ok(scenario));
    }

    #[test]
    fn a_type_that_is_not_installed_is_written_too() {
        // The order of its elements is not known. What is an attribute, and what is a resource, is.
        let xml = super::from_json(
            &json!({"resourceType": "Encounter",
                "contained": [{"resourceType": "Basic", "id": "b"}],
                "issue": [{"id": "i", "code": "invalid", "_code": {"id": "c",
                    "extension": [{"url": "u", "valueDecimal": 1}]}, "expression": ["a", null, "b"]}]}),
            &Schema::from_definitions(&[]),
        );
        assert_eq!(
            xml,
            "<Encounter xmlns=\"http://hl7.org/fhir\"><contained><Basic><id value=\"b\"/></Basic></contained><issue id=\"i\"><code id=\"c\" value=\"invalid\"><extension url=\"u\"><valueDecimal value=\"1\"/></extension></code><expression value=\"a\"/><expression value=\"b\"/></issue></Encounter>"
        );
        assert_eq!(
            super::from_json(
                &json!({"resourceType": "Basic"}),
                &Schema::from_definitions(&[])
            ),
            "<Basic xmlns=\"http://hl7.org/fhir\"/>"
        );
    }

    #[test]
    fn an_error_is_in_order_with_nothing_installed() {
        // What the writer knows of itself is what R4 says.
        for (name, elements) in super::OUTCOME {
            let path = refhir_fhir::r4_dir().join(format!("StructureDefinition-{name}.json"));
            let definition: Value =
                serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            let published: Vec<(&str, &str)> = definition["snapshot"]["element"]
                .as_array()
                .unwrap()
                .iter()
                .skip(1)
                .map(|it| {
                    let path = it["path"].as_str().unwrap();
                    let code = it["type"][0]["code"].as_str().unwrap();
                    (
                        path.split_once('.').unwrap().1,
                        refhir_validate::fhir_type(code),
                    )
                })
                .collect();
            assert_eq!(published, elements.to_vec(), "{name}");
        }
        let coding = json!({"system": "s", "version": "v", "code": "c", "display": "d"});
        let outcome = json!({"resourceType": "OperationOutcome", "id": "o",
            "text": {"status": "generated", "div": "<div xmlns=\"http://www.w3.org/1999/xhtml\">x</div>"},
            "issue": [{"severity": "error", "code": "invalid", "details": {"coding": [coding], "text": "t"},
                "diagnostics": "d", "location": ["l"], "expression": ["e"]}]});
        let xml = super::from_json(&outcome, &Schema::from_definitions(&[]));
        assert_eq!(
            xml,
            "<OperationOutcome xmlns=\"http://hl7.org/fhir\"><id value=\"o\"/><text><status value=\"generated\"/><div xmlns=\"http://www.w3.org/1999/xhtml\">x</div></text><issue><severity value=\"error\"/><code value=\"invalid\"/><details><coding><system value=\"s\"/><version value=\"v\"/><code value=\"c\"/><display value=\"d\"/></coding><text value=\"t\"/></details><diagnostics value=\"d\"/><location value=\"l\"/><expression value=\"e\"/></issue></OperationOutcome>"
        );
        // It is not a definition that a resource is read by.
        let error = super::to_json(&xml, &Schema::from_definitions(&[])).unwrap_err();
        assert!(
            error.contains("OperationOutcome is not installed"),
            "{error}"
        );
    }
}
