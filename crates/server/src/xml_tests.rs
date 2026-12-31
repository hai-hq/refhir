//! A resource sent as XML is the resource sent as JSON, and an answer in XML is the answer in JSON.
//!
//! The files in `testdata/xml` are examples of the R4 specification (which is in the public
//! domain, CC0), each in the XML and the JSON that the specification publishes it in.

use std::path::Path;
use std::sync::{Arc, OnceLock, RwLock};

use axum::http::StatusCode;
use refhir_database::Database;
use refhir_fhir::{install_package_dir, r4_dir, Catalog};
use refhir_sqlite::SqlitePersistence;
use serde_json::{json, Value};

use crate::tests::{send, send_text};

const XML: &[(&str, &str)] = &[("content-type", "application/fhir+xml")];
const AS_XML: &[(&str, &str)] = &[("accept", "application/fhir+xml")];

macro_rules! example {
    ($name:literal) => {
        (
            include_str!(concat!("testdata/xml/", $name, ".xml")),
            serde_json::from_str::<Value>(include_str!(concat!("testdata/xml/", $name, ".json")))
                .unwrap(),
        )
    };
}

/// The R4 data types and the resource types used here, and the search parameters `$match` finds a
/// Patient by. Installing all of R4 takes most of a minute in a debug build.
fn install(store: &SqlitePersistence, db: &Arc<Database>, catalog: &Arc<RwLock<Catalog>>) {
    const RESOURCES: &[&str] = &[
        "Bundle",
        "DomainResource",
        "Medication",
        "Observation",
        "OperationOutcome",
        "Organization",
        "Parameters",
        "Patient",
        "Questionnaire",
        "Resource",
    ];
    let package = std::env::temp_dir().join(format!("refhir-xml-types-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&package);
    std::fs::create_dir_all(&package).unwrap();
    std::fs::write(
        package.join("package.json"),
        r#"{"name":"example.xml","version":"1.0.0","fhirVersion":"4.0.1"}"#,
    )
    .unwrap();
    for file in std::fs::read_dir(r4_dir()).unwrap() {
        let path = file.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap();
        let keep = if name.starts_with("StructureDefinition-") {
            let definition: Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            definition["derivation"] != "constraint"
                && (definition["kind"] != "resource"
                    || RESOURCES.contains(&definition["type"].as_str().unwrap()))
        } else {
            name.starts_with("SearchParameter-Patient-")
                || name.starts_with("SearchParameter-individual-")
        };
        if keep {
            std::fs::copy(&path, package.join(name)).unwrap();
        }
    }
    install_package_dir(store, db, catalog, Path::new(&package)).unwrap();
    std::fs::remove_dir_all(&package).unwrap();
}

/// One server for the module, and its catalog. Every test writes under ids of its own.
fn served() -> &'static (axum::Router, Arc<RwLock<Catalog>>) {
    static SERVER: OnceLock<(axum::Router, Arc<RwLock<Catalog>>)> = OnceLock::new();
    SERVER.get_or_init(|| {
        let store = Arc::new(SqlitePersistence::open_in_memory().unwrap());
        let db = Arc::new(Database::open(store.clone()).unwrap());
        let catalog = Arc::new(RwLock::new(Catalog::empty()));
        install(store.as_ref(), &db, &catalog);
        catalog.write().unwrap().set_update_create(true);
        (crate::app(db, catalog.clone(), store), catalog)
    })
}

fn server() -> axum::Router {
    served().0.clone()
}

/// The answer to a `GET` in XML.
async fn read_as_xml(uri: &str) -> String {
    let (status, text) = send_text(&server(), "GET", uri, "", AS_XML).await;
    assert_eq!(status, StatusCode::OK, "{uri}: {text}");
    text
}

/// The JSON of an answer in XML, which has to be XML that a request could send.
#[track_caller]
fn json_of(xml: &str) -> Value {
    crate::xml::to_json(xml, served().1.read().unwrap().schema())
        .unwrap_or_else(|err| panic!("{err}: {xml}"))
}

/// What a document says, one line for each element, attribute and text, in order: without its
/// comments, the space between its elements, and the `meta` that the server adds to a resource.
fn said(xml: &str) -> String {
    fn add(node: roxmltree::Node, depth: usize, out: &mut String) {
        let indent = "  ".repeat(depth);
        if node.is_text() {
            let text = node.text().unwrap();
            let xhtml = node.parent().unwrap().tag_name().namespace();
            if xhtml == Some("http://www.w3.org/1999/xhtml") || !text.trim().is_empty() {
                out.push_str(&format!("{indent}{text:?}\n"));
            }
        }
        if !node.is_element() || (depth == 1 && node.has_tag_name(("http://hl7.org/fhir", "meta")))
        {
            return;
        }
        let mut attributes: Vec<_> = node
            .attributes()
            .map(|it| (it.name(), it.value()))
            .collect();
        attributes.sort();
        out.push_str(&format!("{indent}{:?} {attributes:?}\n", node.tag_name()));
        for child in node.children() {
            add(child, depth + 1, out);
        }
    }
    let document = roxmltree::Document::parse(xml).unwrap_or_else(|err| panic!("{err}: {xml}"));
    let mut out = String::new();
    add(document.root_element(), 0, &mut out);
    out
}

async fn stored(uri: &str) -> Value {
    let read = send(&server(), "GET", uri, None, None).await;
    assert_eq!(read.status, StatusCode::OK, "{uri}: {}", read.body);
    read.body
}

fn without_meta(mut resource: Value) -> Value {
    resource.as_object_mut().unwrap().remove("meta");
    resource
}

/// Puts `json` and then `xml` at the id both have, and checks that each is stored as `json`. Then
/// reads it as XML, which has to be `xml` with its elements in the same order, and puts that.
#[track_caller]
fn same_when_put(xml: &str, json: Value) -> impl std::future::Future<Output = ()> + '_ {
    let at = std::panic::Location::caller();
    async move {
        let uri = format!(
            "/{}/{}",
            json["resourceType"].as_str().unwrap(),
            json["id"].as_str().unwrap()
        );
        let sent = send(&server(), "PUT", &uri, Some(json.clone()), None).await;
        assert_eq!(sent.status, StatusCode::CREATED, "{at}: {}", sent.body);
        assert_eq!(without_meta(stored(&uri).await), json, "{at}");
        let (status, answer) = send_text(&server(), "PUT", &uri, xml, XML).await;
        assert_eq!(status, StatusCode::OK, "{at}: {answer}");
        assert_eq!(without_meta(stored(&uri).await), json, "{at}");
        let read = read_as_xml(&uri).await;
        assert_eq!(said(&read), said(xml), "{at}: {read}");
        let (status, answer) = send_text(&server(), "PUT", &uri, &read, XML).await;
        assert_eq!(status, StatusCode::OK, "{at}: {answer}");
        assert_eq!(without_meta(stored(&uri).await), json, "{at}");
    }
}

#[tokio::test]
async fn the_examples_of_r4_are_the_same_in_xml_and_in_json() {
    // The Patient's managing organization has to exist.
    let organization = r#"<Organization xmlns="http://hl7.org/fhir"><id value="1"/><name value="Gastroenterology"/></Organization>"#;
    let made = send_text(&server(), "PUT", "/Organization/1", organization, XML).await;
    assert_eq!(made.0, StatusCode::CREATED, "{}", made.1);
    // A primitive with an extension, a narrative, comments, and elements that repeat but are there
    // once.
    let (xml, json) = example!("patient-example");
    same_when_put(xml, json).await;
    // A contained resource.
    let (xml, json) = example!("medicationexample0301");
    same_when_put(xml, json).await;
}

#[tokio::test]
async fn a_batch_sent_as_xml_answers_what_the_batch_in_json_answers() {
    let (xml, json) = example!("bundle-request-medsallergies");
    let from_json = send(&server(), "POST", "/", Some(json), None).await;
    assert_eq!(from_json.status, StatusCode::OK, "{}", from_json.body);
    let (status, text) = send_text(&server(), "POST", "/", xml, XML).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let from_xml: Value = serde_json::from_str(&text).unwrap();
    let statuses = |answer: &Value| -> Vec<Value> {
        answer["entry"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["response"]["status"].clone())
            .collect()
    };
    assert_eq!(statuses(&from_xml).len(), 5);
    assert_eq!(statuses(&from_xml), statuses(&from_json.body));
}

#[tokio::test]
async fn values_have_the_type_of_their_element_and_decimals_keep_their_digits() {
    let xml = r#"<Observation xmlns="http://hl7.org/fhir">
        <id value="typed"/>
        <status value="final"/>
        <category><text value="vital-signs"/></category>
        <code><coding><system value="http://loinc.org"/><code value="8310-5"/><userSelected value="false"/></coding><text value="true"/></code>
        <valueQuantity><value value="38.60"/><unit value="Cel"/></valueQuantity>
        <component><code><text value="12"/></code><valueString value="38.60"/></component>
        <component><code><text value="n"/></code><valueInteger value="12"/></component>
        <component><code><text value="b"/></code><valueBoolean value="true"/></component>
        <component><code><text value="d"/></code><valueQuantity><value value="3.14159265358979323846"/></valueQuantity></component>
        <component><code><text value="e"/></code><valueQuantity><value value="1e+2"/></valueQuantity></component>
        <component><code><text value="z"/></code><valueQuantity><value value="-0.010"/></valueQuantity></component>
    </Observation>"#;
    let json = r#"{"resourceType":"Observation","id":"typed","status":"final",
        "category":[{"text":"vital-signs"}],
        "code":{"coding":[{"system":"http://loinc.org","code":"8310-5","userSelected":false}],"text":"true"},
        "valueQuantity":{"value":38.60,"unit":"Cel"},
        "component":[
            {"code":{"text":"12"},"valueString":"38.60"},
            {"code":{"text":"n"},"valueInteger":12},
            {"code":{"text":"b"},"valueBoolean":true},
            {"code":{"text":"d"},"valueQuantity":{"value":3.14159265358979323846}},
            {"code":{"text":"e"},"valueQuantity":{"value":1e2}},
            {"code":{"text":"z"},"valueQuantity":{"value":-0.010}}]}"#;
    same_when_put(xml, serde_json::from_str(json).unwrap()).await;
    let (_, text) = send_text(&server(), "GET", "/Observation/typed", "", &[]).await;
    assert!(text.contains(r#""value":38.60"#), "{text}");
}

#[tokio::test]
async fn ids_and_extensions_are_where_json_has_them() {
    // The id of an element and the url of an extension are attributes in XML. What a primitive
    // has besides its value is in `_name` in JSON, with a null for each repetition that has none.
    let xml = r#"<Patient xmlns="http://hl7.org/fhir">
        <id value="extended"/>
        <extension url="http://example.org/one"><valueString value="x"/></extension>
        <name id="n1">
            <given value="Ann"/>
            <given id="g2" value="Bea"/>
            <given><extension url="http://hl7.org/fhir/StructureDefinition/data-absent-reason"><valueCode value="unknown"/></extension></given>
        </name>
        <telecom><system value="phone"/><value value="1"/></telecom>
        <birthDate id="b"><extension url="http://hl7.org/fhir/StructureDefinition/data-absent-reason"><valueCode value="masked"/></extension></birthDate>
        <contact>
            <extension url="http://example.org/outer">
                <extension url="http://example.org/inner"><valueBoolean value="true"/></extension>
            </extension>
            <name><family value="Dee"/></name>
        </contact>
    </Patient>"#;
    let absent = |reason: &str| {
        json!({"extension": [{
            "url": "http://hl7.org/fhir/StructureDefinition/data-absent-reason",
            "valueCode": reason
        }]})
    };
    let mut birth = absent("masked");
    birth["id"] = json!("b");
    let json = json!({
        "resourceType": "Patient",
        "id": "extended",
        "extension": [{"url": "http://example.org/one", "valueString": "x"}],
        "name": [{
            "id": "n1",
            "given": ["Ann", "Bea", null],
            "_given": [null, {"id": "g2"}, absent("unknown")]
        }],
        "telecom": [{"system": "phone", "value": "1"}],
        "_birthDate": birth,
        "contact": [{
            "extension": [{
                "url": "http://example.org/outer",
                "extension": [{"url": "http://example.org/inner", "valueBoolean": true}]
            }],
            "name": {"family": "Dee"}
        }]
    });
    same_when_put(xml, json).await;
}

#[tokio::test]
async fn an_element_defined_by_reference_to_another_is_read() {
    // `Questionnaire.item.item` has no type: it says it is what `Questionnaire.item` is.
    let xml = r#"<Questionnaire xmlns="http://hl7.org/fhir"><id value="nested"/><status value="draft"/>
        <item><linkId value="1"/><type value="group"/>
            <item><linkId value="1.1"/><type value="group"/>
                <item><linkId value="1.1.1"/><type value="string"/><maxLength value="5"/></item>
            </item>
        </item></Questionnaire>"#;
    let json = json!({"resourceType": "Questionnaire", "id": "nested", "status": "draft",
        "item": [{"linkId": "1", "type": "group",
            "item": [{"linkId": "1.1", "type": "group",
                "item": [{"linkId": "1.1.1", "type": "string", "maxLength": 5}]}]}]});
    same_when_put(xml, json).await;
}

#[tokio::test]
async fn a_transaction_sent_as_xml_is_done() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
    <Bundle xmlns="http://hl7.org/fhir">
        <type value="transaction"/>
        <entry>
            <fullUrl value="urn:uuid:61ebe359-bfdc-4613-8bf2-c5e300945f0a"/>
            <resource><Patient><active value="true"/><name><family value="Bundled"/></name></Patient></resource>
            <request><method value="POST"/><url value="Patient"/></request>
        </entry>
        <entry>
            <resource>
                <Observation>
                    <id value="bundled"/>
                    <status value="final"/>
                    <code><text value="t"/></code>
                    <subject><reference value="urn:uuid:61ebe359-bfdc-4613-8bf2-c5e300945f0a"/></subject>
                    <valueQuantity><value value="5.00"/></valueQuantity>
                </Observation>
            </resource>
            <request><method value="PUT"/><url value="Observation/bundled"/></request>
        </entry>
    </Bundle>"#;
    let (status, text) = send_text(&server(), "POST", "/", xml, XML).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let answer: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(answer["type"], "transaction-response", "{text}");
    let location = answer["entry"][0]["response"]["location"].as_str().unwrap();
    let id = location.split('/').nth_back(2).unwrap();
    assert_eq!(
        without_meta(stored(&format!("/Patient/{id}")).await),
        json!({"resourceType": "Patient", "id": id, "active": true, "name": [{"family": "Bundled"}]})
    );
    let observation = r#"{"resourceType":"Observation","id":"bundled","status":"final",
        "code":{"text":"t"},"valueQuantity":{"value":5.00}}"#;
    let mut expected: Value = serde_json::from_str(observation).unwrap();
    expected["subject"] = json!({"reference": format!("Patient/{id}")});
    assert_eq!(without_meta(stored("/Observation/bundled").await), expected);
}

#[tokio::test]
async fn the_parameters_of_an_operation_can_be_xml() {
    let patient = r#"<Patient xmlns="http://hl7.org/fhir"><id value="matched"/>
        <identifier><system value="http://example.org/mrn"/><value value="77-1"/></identifier>
        <name><family value="Okafor"/><given value="Ada"/></name><birthDate value="1985-03-02"/></Patient>"#;
    let made = send_text(&server(), "PUT", "/Patient/matched", patient, XML).await;
    assert_eq!(made.0, StatusCode::CREATED, "{}", made.1);

    // `$match`, with the Patient to find as a parameter.
    let (status, text) = send_text(
        &server(),
        "POST",
        "/Patient/$match",
        r#"<Parameters xmlns="http://hl7.org/fhir"><parameter><name value="resource"/><resource><Patient>
            <identifier><system value="http://example.org/mrn"/><value value="77-1"/></identifier>
            <name><family value="Okafor"/><given value="Ada"/></name><birthDate value="1985-03-02"/>
        </Patient></resource></parameter></Parameters>"#,
        XML,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let found: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(found["entry"][0]["resource"]["id"], "matched", "{text}");

    // A FHIRPath Patch.
    let (status, text) = send_text(
        &server(),
        "PATCH",
        "/Patient/matched",
        r#"<Parameters xmlns="http://hl7.org/fhir"><parameter><name value="operation"/>
            <part><name value="type"/><valueCode value="replace"/></part>
            <part><name value="path"/><valueString value="Patient.birthDate"/></part>
            <part><name value="value"/><valueDate value="1985-03-03"/></part>
        </parameter></Parameters>"#,
        XML,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(stored("/Patient/matched").await["birthDate"], "1985-03-03");

    // `$validate` finds what is wrong with the resource.
    let (status, text) = send_text(
        &server(),
        "POST",
        "/Observation/$validate",
        r#"<Observation xmlns="http://hl7.org/fhir"><code><text value="t"/></code></Observation>"#,
        XML,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(
        text.contains("Observation.status requires at least 1"),
        "{text}"
    );
}

#[tokio::test]
async fn a_value_that_is_not_of_its_type_is_refused_as_in_json() {
    for (element, message) in [
        (
            r#"<valueQuantity><value value="warm"/></valueQuantity>"#,
            "expected decimal",
        ),
        (r#"<valueInteger value="1.5"/>"#, "expected integer"),
        (r#"<valueBoolean value="yes"/>"#, "expected boolean"),
        (r#"<valueDateTime value="soon"/>"#, "invalid dateTime"),
    ] {
        let xml = format!(
            r#"<Observation xmlns="http://hl7.org/fhir"><id value="untyped"/><status value="final"/><code><text value="t"/></code>{element}</Observation>"#
        );
        let (status, text) = send_text(&server(), "PUT", "/Observation/untyped", &xml, XML).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{element}: {text}");
        assert!(text.contains(message), "{element}: {text}");
    }
}

#[tokio::test]
async fn xml_that_is_not_the_resource_is_refused_with_what_is_wrong() {
    let patient = |inside: &str| {
        format!(r#"<Patient xmlns="http://hl7.org/fhir"><id value="refused"/>{inside}</Patient>"#)
    };
    for (xml, message) in [
        (
            patient("<colour value=\"red\"/>"),
            "Patient has no element colour",
        ),
        (
            patient("<name><nick value=\"Al\"/></name>"),
            "HumanName has no element nick",
        ),
        (
            patient("<valueString value=\"x\"/>"),
            "Patient has no element valueString",
        ),
        // A name with a dot in it is not a path to an element further down.
        (
            patient("<contact.gender value=\"male\"/>"),
            "Patient has no element contact.gender",
        ),
        (
            patient("<contact><contact.gender value=\"male\"/></contact>"),
            "Patient.contact has no element contact.gender",
        ),
        (
            patient("<birthDate value=\"2000\"/><birthDate value=\"2001\"/>"),
            "Patient.birthDate must not repeat",
        ),
        (patient("<active/>"), "Patient.active is empty"),
        (patient("<name></name>"), "Patient.name is empty"),
        (patient("<name value=\"Ann\"/>"), "attribute value"),
        (
            patient("<active value=\"true\" lang=\"en\"/>"),
            "attribute lang",
        ),
        (
            patient("<name><id value=\"n\"/></name>"),
            "HumanName.id is an attribute",
        ),
        (
            patient("<extension><url value=\"http://example.org\"/></extension>"),
            "Extension.url is an attribute",
        ),
        (patient("<name>Ann</name>"), "text"),
        (
            patient("<active value=\"true\"><use value=\"x\"/></active>"),
            "no element use",
        ),
        (
            patient("<contained/>"),
            "Patient.contained holds one resource",
        ),
        (
            patient("<contained><Patient/><Patient/></contained>"),
            "Patient.contained holds one resource",
        ),
        (patient("<contained>x<Patient/></contained>"), "text"),
        (
            patient("<contained><HumanName/></contained>"),
            "HumanName is not a resource",
        ),
        (
            patient("<x:active xmlns:x=\"http://example.org\" value=\"true\"/>"),
            "namespace",
        ),
        (
            patient("<text><status value=\"empty\"/><div>x</div></text>"),
            "namespace",
        ),
        (
            patient("<name><family value=\"Ann &nbsp;\"/></name>"),
            "nbsp",
        ),
        (patient("<active value=\"true\">"), "invalid XML"),
        // A type with no definition here: which of its elements repeat is not known.
        (
            "<Device xmlns=\"http://hl7.org/fhir\"><status value=\"active\"/></Device>".into(),
            "Device is not installed",
        ),
        (
            patient("<contained><Device/></contained>"),
            "Device is not installed",
        ),
        (
            "<!DOCTYPE Patient [<!ENTITY a \"b\">]><Patient xmlns=\"http://hl7.org/fhir\"/>".into(),
            "DTD",
        ),
        (
            "<Patient xmlns=\"http://example.org\"/>".into(),
            "namespace",
        ),
    ] {
        let (status, text) = send_text(&server(), "PUT", "/Patient/refused", &xml, XML).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{xml}: {text}");
        let outcome: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(outcome["resourceType"], "OperationOutcome", "{xml}");
        let diagnostics = outcome["issue"][0]["diagnostics"].as_str().unwrap();
        assert!(diagnostics.contains(message), "{xml}: {diagnostics}");
    }
    let missing = send(&server(), "GET", "/Patient/refused", None, None).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_byte_order_mark_and_space_before_the_xml_are_passed_over() {
    let xml = r#"<Patient xmlns="http://hl7.org/fhir"><id value="marked"/><active value="true"/></Patient>"#;
    for (body, expected) in [
        (
            format!("\u{feff}<?xml version=\"1.0\"?>{xml}"),
            StatusCode::CREATED,
        ),
        (
            format!("\n  <?xml version=\"1.0\"?>\n{xml}\n"),
            StatusCode::OK,
        ),
    ] {
        let (status, text) = send_text(&server(), "PUT", "/Patient/marked", &body, XML).await;
        assert_eq!(status, expected, "{body}: {text}");
    }
}

#[tokio::test]
async fn a_search_answers_in_xml_what_it_answers_in_json() {
    let organization = json!({"resourceType": "Organization", "id": "listing", "name": "Listing"});
    let patients = ["Ann", "Bea"].map(|given| {
        json!({"resourceType": "Patient", "id": format!("listed-{given}"),
            "contained": [{"resourceType": "Organization", "id": "c", "name": "Inside"}],
            "identifier": [{"system": "http://example.org/listed", "value": "same"}],
            "name": [{"given": [given], "family": "Listed"}],
            "managingOrganization": {"reference": "Organization/listing"},
            "generalPractitioner": [{"reference": "#c"}]})
    });
    for resource in [vec![organization], patients.to_vec()].concat() {
        let uri = format!(
            "/{}/{}",
            resource["resourceType"].as_str().unwrap(),
            resource["id"].as_str().unwrap()
        );
        let made = send(&server(), "PUT", &uri, Some(resource), None).await;
        assert_eq!(made.status, StatusCode::CREATED, "{uri}: {}", made.body);
    }
    let uri = "/Patient?identifier=http://example.org/listed%7Csame&_total=accurate";
    let xml = read_as_xml(uri).await;
    assert_eq!(json_of(&xml), stored(uri).await, "{xml}");
    // The resource is in an element with the name of its type, before what the search says of it.
    let document = roxmltree::Document::parse(&xml).unwrap();
    let names = |name: &str| -> Vec<String> {
        let parent = document
            .descendants()
            .find(|it| it.has_tag_name(("http://hl7.org/fhir", name)));
        let children = parent.unwrap_or_else(|| panic!("{name}: {xml}")).children();
        children
            .map(|it| it.tag_name().name().to_string())
            .collect()
    };
    assert_eq!(names("entry"), ["resource", "search"], "{xml}");
    assert_eq!(names("resource"), ["Patient"], "{xml}");
    assert_eq!(names("contained"), ["Organization"], "{xml}");
    let all = names("Bundle");
    let at = |name: &str| all.iter().position(|it| it == name).unwrap();
    assert!(
        at("type") < at("total") && at("total") < at("link") && at("link") < at("entry"),
        "{all:?}"
    );
}

#[tokio::test]
async fn a_batch_is_answered_in_xml_when_asked() {
    let batch = json!({"resourceType": "Bundle", "type": "batch", "entry": [
        {"request": {"method": "GET", "url": "Patient?identifier=http://example.org/none%7C0"}},
        {"request": {"method": "GET", "url": "Patient/there-is-none"}}
    ]});
    let mut json = send(&server(), "POST", "/", Some(batch.clone()), None).await;
    assert_eq!(json.status, StatusCode::OK, "{}", json.body);
    // The search finds nothing. JSON has an empty array for that, and XML has no element.
    let search = json.body["entry"][0]["resource"].as_object_mut().unwrap();
    assert_eq!(search.remove("entry"), Some(json!([])));
    let headers = [("content-type", "application/fhir+json"), AS_XML[0]];
    let (status, xml) = send_text(&server(), "POST", "/", &batch.to_string(), &headers).await;
    assert_eq!(status, StatusCode::OK, "{xml}");
    assert_eq!(json_of(&xml), json.body, "{xml}");
}

#[tokio::test]
async fn a_browser_runs_nothing_in_an_answer_in_xml() {
    use tower::ServiceExt;
    let made = send(&server(), "PUT", "/Patient/shown", Some(json!({"resourceType": "Patient", "id": "shown",
        "text": {"status": "generated", "div": "<div xmlns=\"http://www.w3.org/1999/xhtml\"><p>Shown</p></div>"}})), None).await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    let request =
        axum::http::Request::get("/Patient/shown?_format=xml").body(axum::body::Body::empty());
    let answer = server().oneshot(request.unwrap()).await.unwrap();
    let headers = answer.headers();
    assert_eq!(headers["content-type"], "application/fhir+xml");
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert_eq!(
        headers["content-security-policy"],
        "sandbox; default-src 'none'"
    );
}

/// Writes `json` as XML and checks that it is read back as it was, with the digits it has.
#[track_caller]
fn goes_there_and_back(json: &str) -> String {
    let resource: Value = serde_json::from_str(json).unwrap();
    let xml = crate::xml::from_json(&resource, served().1.read().unwrap().schema());
    let back = json_of(&xml);
    assert_eq!(back, resource, "{xml}");
    assert_eq!(back.to_string(), resource.to_string(), "{xml}");
    xml
}

#[tokio::test]
async fn the_xml_of_r4_is_what_its_json_is_written_as() {
    // The XML here is that of the specification. A mistake that the writer and the reader share
    // would pass a test that only goes there and back.
    for (xml, json) in [
        example!("patient-example"),
        example!("medicationexample0301"),
        example!("bundle-request-medsallergies"),
        example!("parameters-example"),
    ] {
        assert_eq!(said(&goes_there_and_back(&json.to_string())), said(xml));
    }
}

#[tokio::test]
async fn a_history_and_the_outcome_of_an_entry_are_written() {
    let xml = goes_there_and_back(
        r#"{"resourceType": "Bundle", "type": "history", "total": 3, "entry": [
            {"fullUrl": "http://example.org/Observation/a",
                "resource": {"resourceType": "Observation", "id": "a", "status": "final",
                    "code": {"text": "t"}, "valueQuantity": {"value": 38.60}},
                "request": {"method": "PUT", "url": "Observation/a"},
                "response": {"status": "200", "etag": "W/\"2\"", "lastModified": "2026-12-31T10:00:00Z"}},
            {"fullUrl": "http://example.org/Observation/a",
                "request": {"method": "DELETE", "url": "Observation/a"},
                "response": {"status": "204", "outcome": {"resourceType": "OperationOutcome",
                    "issue": [{"severity": "information", "code": "informational", "diagnostics": "gone"}]}}}]}"#,
    );
    assert!(xml.contains("<value value=\"38.60\"/>"), "{xml}");
    assert!(
        xml.contains(
            "<outcome><OperationOutcome><issue><severity value=\"information\"/><code value="
        ),
        "{xml}"
    );
}

#[tokio::test]
async fn a_narrative_keeps_all_that_it_has() {
    let xml = goes_there_and_back(
        r#"{"resourceType": "Patient", "text": {"id": "n",
            "extension": [{"url": "http://example.org/e", "valueBoolean": true}],
            "status": "extensions", "_status": {"id": "s"},
            "div": "<div xmlns=\"http://www.w3.org/1999/xhtml\" lang=\"en\">a <b>b</b>&#160;c\n</div>"}}"#,
    );
    assert!(
        xml.contains("<text id=\"n\"><extension url=\"http://example.org/e\"><valueBoolean value=\"true\"/></extension><status id=\"s\" value=\"extensions\"/><div xmlns=\"http://www.w3.org/1999/xhtml\" lang=\"en\">a <b>b</b>&#160;c\n</div></text>"),
        "{xml}"
    );
}
