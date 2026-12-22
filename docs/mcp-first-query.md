# First query from an AI client

This page takes you from no server to a live answer in an AI client. You start ReFHIR with sample
data, connect your client to its MCP endpoint, and paste a prompt. You need Docker, `curl`, and an
AI client that supports MCP servers over HTTP.

## 1. Start a server with sample data

1. Start a server that keeps its data in memory:

   ```bash
   docker run --rm -p 127.0.0.1:8080:8080 -e REFHIR_ALLOW_UNAUTHENTICATED=1 \
     ghcr.io/hai-hq/refhir:0.1.2 --memory --update-as-create
   ```

   SMART is off and the port is open on your machine only. `--update-as-create` lets the sample
   data keep its own ids.

2. In a second terminal, wait until the server is ready:

   ```bash
   until curl -sf http://127.0.0.1:8080/readyz; do sleep 1; done
   ```

3. Load one patient, two observations, and an allergy:

   ```bash
   curl -s -X POST http://127.0.0.1:8080/ -H 'Content-Type: application/fhir+json' -d @- <<'JSON'
   {"resourceType": "Bundle", "type": "transaction", "entry": [
     {"request": {"method": "PUT", "url": "Patient/sam"},
      "resource": {"resourceType": "Patient", "id": "sam", "active": true,
        "name": [{"family": "Lee", "given": ["Sam"]}], "gender": "male", "birthDate": "1990-05-01"}},
     {"request": {"method": "PUT", "url": "Observation/sam-bp"},
      "resource": {"resourceType": "Observation", "id": "sam-bp", "status": "final",
        "code": {"coding": [{"system": "http://loinc.org", "code": "8480-6", "display": "Systolic blood pressure"}]},
        "subject": {"reference": "Patient/sam"}, "effectiveDateTime": "2026-12-01",
        "valueQuantity": {"value": 118, "unit": "mmHg", "system": "http://unitsofmeasure.org", "code": "mm[Hg]"}}},
     {"request": {"method": "PUT", "url": "Observation/sam-hr"},
      "resource": {"resourceType": "Observation", "id": "sam-hr", "status": "final",
        "code": {"coding": [{"system": "http://loinc.org", "code": "8867-4", "display": "Heart rate"}]},
        "subject": {"reference": "Patient/sam"}, "effectiveDateTime": "2026-12-01",
        "valueQuantity": {"value": 72, "unit": "/min", "system": "http://unitsofmeasure.org", "code": "/min"}}},
     {"request": {"method": "PUT", "url": "AllergyIntolerance/sam-penicillin"},
      "resource": {"resourceType": "AllergyIntolerance", "id": "sam-penicillin",
        "clinicalStatus": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/allergyintolerance-clinical", "code": "active"}]},
        "code": {"text": "Penicillin"}, "patient": {"reference": "Patient/sam"}}}
   ]}
   JSON
   ```

   The server answers with a `transaction-response` Bundle that has four `201 Created` entries.

To load the larger sample set in `fixtures/mock-fhir`, use the seed command in
[Test data](../fixtures/mock-fhir/README.md). The prompts on this page use the patient `sam`.

## 2. Connect your client

For Claude Code, enter:

```bash
claude mcp add --transport http refhir http://localhost:8080/mcp
```

For Cursor, Claude Desktop, Codex, and VS Code, see
[Connect your AI client](mcp.md#connect-your-ai-client). Then start a new chat, so that the client
loads the `refhir` tools.

## 3. Paste a prompt

Paste one of these prompts into the chat. Each tool call is a read. The client can ask you to
approve the first call.

- **Summary.**

  ```text
  Use the refhir MCP server. Summarize patient sam: name, age, active allergies, and the latest
  value of each observation.
  ```

- **One value, with its source.**

  ```text
  Use the refhir MCP server. What is the latest heart rate of patient sam, and when was it taken?
  Show the basis line that the tool returned.
  ```

- **Search.**

  ```text
  Use the refhir MCP server. Find every patient with a penicillin allergy. Use fhir_search on
  AllergyIntolerance, and tell me the search that you ran.
  ```

- **The whole record.**

  ```text
  Use the refhir MCP server. Read fhir://Patient/sam/$everything and count the resources of each
  type.
  ```

Each tool result ends with a basis line, such as `basis: Observation/sam-hr@1`. It names each
resource that the answer used, at its version.

## 4. Watch a result change

ReFHIR tells a client when a result that it watches changes. An agent hears of the change only if
its client watches the URI and gives the change to the model. Claude Code can do this with the MCP
events extension, which is in beta. Many other AI clients read MCP resources but do not watch them
yet. If your client does not, use the watch script at the end of this section.

1. If you use Claude Code, start it again with the events extension on:

   ```bash
   CLAUDE_CODE_EXPERIMENTAL_MCP_EVENTS=1 claude
   ```

2. Paste this prompt:

   ```text
   Use the refhir MCP server. Watch fhir://Observation?patient=Patient/sam. When the server says
   that it changed, read it again and tell me which observation is new.
   ```

3. In the second terminal, record a new heart rate:

   ```bash
   curl -s -X POST http://127.0.0.1:8080/Observation -H 'Content-Type: application/fhir+json' \
     -d '{"resourceType": "Observation", "status": "final",
          "code": {"coding": [{"system": "http://loinc.org", "code": "8867-4", "display": "Heart rate"}]},
          "subject": {"reference": "Patient/sam"}, "effectiveDateTime": "2026-12-22",
          "valueQuantity": {"value": 128, "unit": "/min", "system": "http://unitsofmeasure.org", "code": "/min"}}'
   ```

4. The server tells the client that the result changed. A client with the events extension
   receives a `fhir.resource.changed` event. A client that watches with `subscriptions/listen` or
   `resources/subscribe` receives `notifications/resources/updated`. The client reads the URI
   again, and the agent reports the new heart rate.

To see the stream without a client that subscribes, run the watch script from a clone of the
repository. Then repeat step 3.

```bash
node docs/examples/mcp-watch.mjs 'fhir://Observation?patient=Patient/sam'
```

It prints a line when it reads the URI, and a line each time the server reports a change:

```text
2026-12-22T02:13:52.390Z read: 2 resource(s) Observation/sam-bp@1 Observation/sam-hr@1
watching fhir://Observation?patient=Patient/sam
2026-12-22T02:13:54.271Z changed: 3 resource(s) Observation/27d8264d-554e-4c8c-bd94-9b5ea95edb28@2 Observation/sam-bp@1 Observation/sam-hr@1
```

## Next

- [MCP](mcp.md) describes the tools, the resources, the de-identified view, and guarded writes.
- [Why the event stream matters](mcp.md#why-the-event-stream-matters) explains what the
  notifications give an agent.
- [SMART on FHIR](smart.md) explains how to turn on sign-in and scopes.
