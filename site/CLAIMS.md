# Landing page claims

Every factual statement on the landing page (`src/pages/index.astro` and `src/components/landing/`)
and where the repository backs it. If a source changes, change the page; if you cannot find a
source for a sentence, remove the sentence.

`scripts/check-built.mjs` enforces the negative half of this file at build time: the built page
may not use certain words (certification, benchmark, throughput and similar claims), and no page
may load anything from another origin. That includes video: a video and its poster are served from
the site itself, under `/media/`.

Code on the page is not copied by hand. `src/lib/repo.ts` reads the snippets from the README when
the site builds, so they are what the project ships.

The page is visual first. At the project owner's request the page no longer carries its caveats: the "where it
stands" section, the hero's facts line and feature strip, the "simulation" and "illustration" captions, the
npm note and the agents note are all gone. That makes the "must not say" table below more important, not less:
the page still must not claim certification, stable APIs, performance figures or a comparison with another FHIR
server. The TypeScript client is on npm (`@haihq/refhir` 0.0.4 on 2026-11-27; `npm view @haihq/refhir version` shows the latest). The page
tells one story, one section at a time. It starts with the problem with a plain FHIR search, then shows how
ReFHIR solves it. Next it compares live queries with Subscriptions, explains why they matter for agents, shows
how to try ReFHIR, and lists what else the server has. A demo, two drawings, a figure, a table, and a loop carry
the story, with a short paragraph in each section. Each claim below has a source.

## What the page must not say

| Do not claim | Why | Source |
|---|---|---|
| That ReFHIR holds or locks data while an agent decides | Assumptions refuse a write after a change; nothing is held | `docs/fhir-api.md` ("Writes that rest on what a query returned") |
| ReFHIR is certified or "SMART conformant" | It is "not a certified product"; SMART validation is a CI smoke run | `README.md` (Status) |
| Stable APIs | 0.x, no stability promise | `README.md` (Status) |
| Any throughput, latency or capacity figure | The measurements come from one loaded laptop and say they are "not capacity" | `docs/perf/baseline.md` (Setup) |
| A comparison with another FHIR server | The repository makes none; the page contrasts only with FHIR's standard API and its Subscriptions | `docs/design.md` |
| That existing FHIR clients keep working unchanged | A few defaults are strict (405 on PUT to a missing id, 400 on unknown search parameters, strict references); the page says software that speaks FHIR "can use it" | `docs/fhir-api.md` |
| That a client is told it missed changes after a reconnect | It is not told | `docs/sync-protocol.md` ("Reconnect and recovery", step 6) |
| The FHIR flame, HL7 or FHIR logos, or anything implying HL7 endorsement | FHIR® is HL7's trademark | `NOTICE`, `docs/brand/README.md` |

## What the page says

| Section | Claim | Source |
|---|---|---|
| Hero | Run a FHIR search once, and ReFHIR keeps its result current: the app gets each new answer without polling or refresh code | `README.md` (intro), `docs/design.md` ("Product thesis") |
| Hero demo | The four changes and what each panel shows. The demo opens after the first change. A transaction arrives as one step. The demo runs in the browser with example data and no server; the page does not say so | `docs/design.md` ("Transaction consistency"), `docs/concepts/vs-subscriptions` |
| The problem | A plain search answers once; to see changes, a team builds polling, Subscription handling, a cache and refresh logic around the server | `docs/design.md` ("Product thesis"), `README.md` ("Queries, not events") |
| How it works | ReFHIR remembers what a live query read; a write runs again only the queries it could change, and each gets the whole new result. The figure uses example queries | `docs/design.md` ("How a write becomes a live-query update"), `docs/sync-protocol.md` |
| How it works | A transaction Bundle reaches a subscriber all at once, never in part | `docs/sync-protocol.md` ("Transactions") |
| How it works | A REST read after a write waits until a replica has that write | `README.md` ("What is in it", Live sync) |
| Compare | ReFHIR supports FHIR Subscriptions. A Subscription says that something changed, so the app searches again; a live query sends the whole new answer | `README.md` ("What is in it", "Queries, not events"), `docs/design.md` |
| Compare | The table: a Subscription sends a ping per matching record created or updated, nothing when a record stops matching, one per record in a transaction; a live query sends the whole answer each time and a transaction as one step. The rows are the tutorial's scenario | `docs/concepts/vs-subscriptions` (side-by-side table), `site/src/content/docs/docs/tutorial.mdx`, checked against a running server |
| Build with it | `git clone`, `docker compose up --build`; the image build downloads and prepares the FHIR packages, so the first start needs no network | `README.md` ("Quick start", read at build time) |
| Build with it | TypeScript, React, Go and raw `/sync` examples, read at build time | `README.md`, `clients/ts/README.md`, `clients/go/README.md` |
| AI agents | The four-step loop, and that a write is refused if what it rests on changed, so the agent can look again; the printed lines | `docs/concepts/agents` (run against a live server), `docs/fhir-api.md` ("Writes that rest on what a query returned") |
| AI agents | AI clients connect over MCP at `/mcp`; the link to the first-query page | `docs/mcp.md` ("Connecting"), `docs/mcp-first-query.md` (run against a live server) |
| What is inside | R4, search, transactions, `$everything`, `$export`, GraphQL, Subscriptions, SMART 2.2, validation, SDC, SQLite or Postgres with TLS and forward-only migrations, Docker, Helm, binary, health probes, standby and replicas, audit trail, metering, every version kept | `README.md` ("What is in it"), `docs/fhir-api.md`, `docs/clustering.md`, `docs/governance.md`, `docs/migrations.md`, `docs/design.md` |
| What is inside | The literal names under the tiles: `4.0.1`, `_has _include _revinclude`, `batch transaction`, `$export`, `rest-hook websocket`, `_history vread`, `$validate` | `README.md` ("What is in it"), `docs/fhir-api.md` |
| What is inside | Software that already speaks FHIR can use ReFHIR as well | `docs/fhir-api.md` |
| Footer | Copyright line and the FHIR trademark sentence | `NOTICE`, `README.md` (License) |

## Search and sharing metadata

The landing page's `<head>` carries structured data, and `scripts/check-built.mjs` checks it against the repository.

| Where | Claim | Source |
|---|---|---|
| Title and description | ReFHIR is an open-source FHIR server, written in Rust, that keeps query results live, in real time: ask once, and the new answer arrives when the data changes | `README.md` (intro), `rust-toolchain.toml` |
| JSON-LD `SoftwareApplication` | Version, Apache-2.0 license, free, application category, a Linux container image or a build from source, the GitHub repository | `Cargo.toml` (compared at build time), `LICENSE`, `docs/releasing.md` (artifacts) |
| JSON-LD `Organization` | HAIHQ's own description of itself | haihq.org |
| Share image | The wordmark, the headline with a faded echo behind "updates itself.", and "An open-source FHIR server with live queries" | `README.md` (intro) |
