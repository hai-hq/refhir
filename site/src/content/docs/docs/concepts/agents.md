---
title: Live queries for AI agents
description: How an agent can notice that the state it reasoned from has changed, and have the server refuse a write that rests on state that has changed since.
---

An agent reads a record, reasons about it, calls tools, and may act. That takes seconds or minutes,
and other systems can change the record the whole time. The usual result is an agent that acts on
a snapshot that stopped being true while it was thinking.

ReFHIR is the data layer, not an agent framework: planning, tool use and clinical safety checks belong to
the runtime above it. It gives that runtime two things to build on: a way to **hear that the state it depends on changed**, and a way to
**refuse a write that rests on state that has changed since**.

## The pattern

1. **Keep a live query for each piece of state the plan depends on.** For example, the patient's
   recorded allergies.
2. **Take an assumption from each when the agent decides.** It is the query and a fingerprint of
   the result: which resources, at which versions.
3. **Check it before acting, to notice early.** If the live result no longer matches, re-plan.
4. **Write with the assumptions.** The server runs each query again as it commits the write, and
   refuses the write if any result has changed.

```js
import { dial, fingerprint, OutcomeError } from "@haihq/refhir";

const client = await dial("http://127.0.0.1:8080");
// `patient` is a resource the agent has already read, and `prescription` what it means to write.

// 1. The agent keeps a live query for the state its plan depends on.
const allergies = await client.search("AllergyIntolerance", { patient: `Patient/${patient.id}` });

// 2. As it decides, it takes what the decision rests on.
const basis = await allergies.assumption();
console.log(`agent sees ${allergies.latest().total} allergy record(s) and decides to prescribe`);

// ... the agent reasons and calls tools. Meanwhile a nurse records an allergy. ...

// 3. Before acting, a local check notices the change if it has arrived.
if ((await fingerprint(allergies.latest())) !== basis.fingerprint) {
  console.log(`context changed: now ${allergies.latest().total} allergy record(s)`);
}

// 4. The write carries what it rests on, and the server refuses it if that changed.
try {
  await client.create("MedicationRequest", prescription, { assume: [basis] });
} catch (error) {
  if (!(error instanceof OutcomeError)) throw error;
  console.log(`write refused: ${error.outcome.issue[0].diagnostics}`);
}
```

Run against a real server, with a nurse's client recording the allergy while the agent decides, it
prints:

```text
agent sees 0 allergy record(s) and decides to prescribe
context changed: now 1 allergy record(s)
write refused: assumption 1 no longer holds: the result of AllergyIntolerance?patient=Patient/989c5566-6c75-4206-a465-cb2e6cf0d5ba has changed since it was read
```

The refusal does not depend on step 3. If the allergy had not reached the agent yet, or had been
recorded after the check, the server would still refuse the prescription: it checks the query in
the same transaction that would write, so nothing can land between the check and the write. The
refusal is an `OperationOutcome` with the issue code `conflict` (`412` over REST), raised as an
`OutcomeError` whose `outcome` property holds it, and nothing is written.

`latest()` is the newest result the client has received. It is synchronous and never throws, so it
is cheap to call right before every action. `assumption()` reads it when it is called, which is
why the agent takes it as it decides and not as it writes: taken at the write, it would rest the
write on a change the agent never saw.

:::note
The allergy has no version the prescription could match with `ifMatch`: it did not exist when the
agent read. An assumption covers that, because it is about the query's whole result. Use `ifMatch`
as well when the write changes a resource the agent read: the server refuses a stale one with a
`412`.
:::

## What ReFHIR gives an agent

- **Live working context.** A query result that keeps itself current, instead of a copy from a
  minute ago.
- **Writes that rest on what was read.** A write can carry the queries it rests on and is refused
  if their results changed, including a resource that newly matches.
- **Versions you can check.** Every resource carries `meta.versionId`, and an `If-Match` that does
  not match is refused with a `412`.
- **Consistent steps.** A transaction Bundle moves live results from one snapshot to the next as a
  unit, so an agent never sees half of a change it needs both halves of. A transaction with
  assumptions commits or is refused as a whole.
- **Scopes that apply to live queries.** SMART scopes are enforced on `/sync` as on REST, so a
  query sees only what its token may read. An assumption's query runs with the same scopes.

## Keep in mind

- **Assumptions refuse a write; they do not hold the data.** Nothing is locked while the agent
  thinks. What to do after a refusal, decide again or ask a person, is up to the runtime.
- **A search is fingerprinted whole, up to 1000 matches.** The server runs an assumed search
  without a default page, so the fingerprint covers every match, and refuses one that matches more
  than 1000. A live query has every match too, so take assumptions from live queries, or name the
  `_count` of the page you read.
- **A write carries at most 16 assumptions** unless the server sets another limit, and each is a
  search the server runs when the write commits.
- **`latest()` is the newest result received, not the newest committed.** A push is asynchronous,
  so a change can be committed and not yet received. The local check in step 3 can miss it; the
  server's check cannot.
- **After a reconnect** the clients resubscribe and the next result is the current one. Treat every
  result as the whole truth and re-evaluate.

## Next

- [How live FHIR queries work](/docs/concepts/how-it-works/) explains the machinery.
- [The TypeScript client](/docs/sdks/typescript/) covers `latest()`, `next()` and errors.
- [Real-time FHIR: live queries and Subscriptions](/docs/concepts/vs-subscriptions/) explains how this differs from
  notifications.
