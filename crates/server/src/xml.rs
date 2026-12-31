//! FHIR XML at the edges of the document log. The engine stays JSON.

use std::collections::btree_map::{BTreeMap, Entry};
use std::collections::BTreeSet;

use refhir_validate::{fhir_type, is_primitive, type_suffix, Cardinality, Schema, Structure};
use roxmltree::{Document, Node};
use serde_json::{Map, Number, Value};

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

impl Place<'_> {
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
        let place = Place {
            structure: &structure,
            path: structure.root_path(),
        };
        self.members(node, Some(place), depth, &mut object)?;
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
                    let Some(definition) = definition(place, name) else {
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
        let inline = matches!(code, "" | "Element" | "BackboneElement");
        let installed = self.schema.base_type(code);
        if code == "Resource" || installed.as_ref().is_some_and(|it| it.kind == "resource") {
            self.attributes(node, &[])?;
            return match self.inside(node)?[..] {
                [resource] => Ok((self.resource(resource, depth + 1)?, Value::Null)),
                _ => Err(self.at(node, format!("{} holds one resource", label()))),
            };
        }
        let place = match (&installed, definition.place) {
            (_, Some(place)) if inline => place,
            (Some(structure), _) => Place {
                structure,
                path: structure.root_path(),
            },
            _ => {
                let message = format!("the definition of {code} is not installed");
                return Err(self.at(node, format!("{}: {message}", label())));
            }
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
            let (name, value) = (attribute.name(), escape(attribute.value()));
            out.push_str(&format!(" {prefix}{name}=\"{value}\""));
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
                out.push_str(&escape(child.text().unwrap_or("")));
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

/// What the element `name` inside `place` is.
fn definition<'s>(place: Option<Place<'s>>, name: &str) -> Option<Definition<'s>> {
    place
        .and_then(|place| defined(place, name))
        .or_else(|| infrastructure(place, name))
}

fn defined<'s>(place: Place<'s>, name: &str) -> Option<Definition<'s>> {
    // XML allows a dot in a name, which would be the path of an element further down.
    if name.contains('.') {
        return None;
    }
    let Place { structure, path } = place;
    let exact = format!("{}.{name}", structure.canonical_path(path));
    let (element, code) = match structure.base_element(&exact) {
        Some(element) => {
            let first = element.types.first();
            (element, first.map_or("", |item| item.code.as_str()))
        }
        // `valueQuantity` is `value[x]` with the type Quantity.
        None => structure.direct_children(path).into_iter().find_map(|it| {
            let base = it.path.rsplit('.').next()?.strip_suffix("[x]")?;
            let suffix = name.strip_prefix(base)?;
            let mut types = it.types.iter();
            let chosen = types.find(|item| type_suffix(&item.code) == suffix)?;
            Some((it, chosen.code.as_str()))
        })?,
    };
    Some(Definition {
        place: Some(Place {
            structure,
            path: &element.path,
        }),
        code,
        repeats: !matches!(element.max, Cardinality::Zero | Cardinality::One),
    })
}

/// The elements every resource has, and the extensions every element has, for a definition that
/// does not list them. The validator allows them there too.
fn infrastructure(place: Option<Place<'_>>, name: &str) -> Option<Definition<'static>> {
    let (code, repeats) = match name {
        "extension" => ("Extension", true),
        _ if !place.is_some_and(|place| place.is_resource()) => return None,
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
    })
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

pub fn from_json(value: &Value) -> String {
    let Some(object) = value.as_object() else {
        return String::new();
    };
    let name = object
        .get("resourceType")
        .and_then(|item| item.as_str())
        .filter(|name| is_name(name))
        .unwrap_or("Resource");
    let mut out = format!("<{name} xmlns=\"http://hl7.org/fhir\">");
    for (key, child) in object {
        if key == "resourceType" {
            continue;
        }
        write_child(&mut out, key, child);
    }
    out.push_str(&format!("</{name}>"));
    out
}

fn write_child(out: &mut String, name: &str, value: &Value) {
    if !is_name(name) {
        return;
    }
    match value {
        Value::Array(items) => {
            for item in items {
                write_child(out, name, item);
            }
        }
        Value::Object(map) => {
            if let Some(div) = map.get("div").and_then(|item| item.as_str()) {
                // As text: markup a client stored is never written into the document as markup.
                out.push_str(&format!(
                    "<{name}><div xmlns=\"http://www.w3.org/1999/xhtml\">{}</div></{name}>",
                    escape(div_content(div))
                ));
                return;
            }
            out.push('<');
            out.push_str(name);
            out.push('>');
            for (key, child) in map {
                write_child(out, key, child);
            }
            out.push_str("</");
            out.push_str(name);
            out.push('>');
        }
        Value::String(text) => {
            out.push_str(&format!("<{name} value=\"{}\"/>", escape(text)));
        }
        Value::Bool(value) => {
            out.push_str(&format!("<{name} value=\"{value}\"/>"));
        }
        Value::Number(value) => {
            out.push_str(&format!("<{name} value=\"{value}\"/>"));
        }
        Value::Null => {}
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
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

/// Whether `name` can be written as an element name. A JSON key that cannot is left out.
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
        let xml = super::from_json(&json!({
            "resourceType": "Patient",
            "text": {"status": "generated", "div": "<div xmlns=\"http://www.w3.org/1999/xhtml\"><script>x()</script></div>"},
            "a><script>y()</script><b": "z",
            "name": [{"family": "O'Neil <b>"}]
        }));
        assert!(!xml.contains("<script"), "{xml}");
        assert!(xml.contains("&lt;script&gt;x()&lt;/script&gt;"), "{xml}");
        assert!(xml.contains("O'Neil &lt;b&gt;"), "{xml}");
    }
}
