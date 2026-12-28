# Patient summary

`Patient/$summary` returns an [International Patient Summary](https://hl7.org/fhir/uv/ips/) (IPS) of
one patient. The summary is a FHIR document Bundle. It holds the patient, the parts of their record
that matter to someone meeting them for the first time, and a readable table of each. Give it to a
clinician, to an app, or put it behind a [health link](health-links.md).

The server builds the summary when you ask for it, from what it holds at that moment. The server
does not store the summary.

## Ask for one

By the patient's id, with `GET` or `POST`:

```bash
curl -H "Authorization: Bearer $TOKEN" 'http://localhost:8080/Patient/p1/$summary'
```

Or, from a client that is not tied to one patient, by identifier (`system|value`), as a query
parameter or as an `identifier` string in a `Parameters` body:

```bash
curl -H "Authorization: Bearer $TOKEN" \
  'http://localhost:8080/Patient/$summary?identifier=http://hospital.example|mrn-1'
```

If no patient has that identifier, the server returns a `404`. If more than one patient has it, the
server returns a `412`. A request that names neither an id nor an identifier gets a `400`. The
server accepts a `profile` parameter, but the summary is always the IPS one.

## What is in it

A section holds the patient's resources of the kinds it takes, chosen by these rules:

| Section | LOINC code | Holds | Chosen |
|---|---|---|---|
| Allergies and Intolerances | `48765-2` | `AllergyIntolerance` | Not inactive, resolved, refuted, or entered in error |
| Problem List | `11450-4` | `Condition` | Not inactive, resolved, refuted, or entered in error |
| Medication Summary | `10160-0` | `MedicationStatement`, `MedicationRequest` | Statements that are active, intended, or on hold. Requests that are active or on hold. |
| Immunizations | `11369-6` | `Immunization` | Completed |
| Results | `30954-2` | `Observation`, `DiagnosticReport` | Laboratory results (an observation in the `laboratory` category, a report in `LAB`) that are final, amended, or corrected (a report may also be appended) |
| History of Procedures | `47519-4` | `Procedure` | Not entered in error and not "not done" |

The IPS profile requires the first three sections. When one of them has nothing to show, it is
still there and says so. Its text reads that no information is available, and its `emptyReason` is
`unavailable`. When the other three sections are empty, the summary leaves them out.

A patient with a very long record gets the latest of it. A section holds the 100 resources most
recently written. The server chooses them from the 2,000 most recently written resources of that
kind.

Each section carries a table in its `text`, so a person can read the summary without opening a
single resource. The table shows a medication that points at a `Medication` resource by that
resource's code.

Along with the patient's own resources, the summary holds what they point at. Every reference in
the summary then resolves inside it. The summary holds the practitioners, organizations, locations,
medications, devices, and specimens that the resources name. It also holds the observations that a
diagnostic report lists as its results. It never holds another patient. The summary leaves a link
from this patient to another (`Patient.link`) out of the patient. Anything else that belongs to
someone else stays out too.

## The document

The Bundle is a `document`. It has an `identifier` and a `timestamp`. The Composition is its first
entry. Every entry has a `urn:uuid` `fullUrl` that the references inside it point at. The Bundle
names the IPS profile in `meta.profile`, and so does the Composition.

## Who can ask

The caller needs to be able to read `Patient`. The summary then holds only the kinds of resource
that their scopes let them read. For example, a token with `patient/Patient.rs` and
`patient/Condition.rs` gets the patient and their problems. The other sections say that nothing is
available. Under SMART, a token that is tied to one patient asks by the patient's id. If it asks
for another patient, or asks by identifier, it gets a `403`. See [SMART on FHIR](smart.md).

`$everything` and `$document` follow the same rule. They hold only what the caller's scopes let
them read. A token that is tied to one patient also gets a `$document` that holds nothing of another
patient. The server leaves out a resource that points at a different patient.

## Check it against the IPS profiles

The server builds the summary whether or not the IPS package is installed. To check summaries
against the profiles, install the package:

```toml
[conformance]
package_download = true
packages = ["hl7.fhir.uv.ips@2.0.1"]
```

The IPS package depends on other packages, such as the IPA package. Installing it fetches them, so
downloads have to be on while it installs. See
[Package source](../deploy/production.md#package-source) and
[Configuration](configuration.md#configuration-file).

Then post a summary to `[base]/Bundle/$validate`. The summary names its own profile, so the server
checks it against the IPS profile. Some codes come from a code system that the server holds only in
part or not at all. SNOMED CT is the usual one. The server cannot check such a code against a value
set. The server reports this as a warning, and the warning does not make the summary invalid. See
[Terminology](fhir-api.md#terminology).

## What it covers

The summary has the six sections above. It does not include the other IPS sections (medical
devices, advance directives, alerts, functional status, past problems, pregnancy history, patient
story, plan of care, social history, and vital signs).
