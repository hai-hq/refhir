# Security policy

ReFHIR stores and serves clinical data. We take reports about its security seriously.

## Supported versions

ReFHIR is pre-1.0. We make security fixes on the latest release and on `main`. We do not patch
older releases.

## Reporting a vulnerability

**Do not open a public issue, pull request, or discussion for a vulnerability.**

Report it privately through GitHub. Open the repository's **Security** tab, and click
**Report a vulnerability**. You can also go directly to the
[private reporting form](https://github.com/hai-hq/refhir/security/advisories/new).
Only the project maintainers can see what you submit.

Include this information:

- The ReFHIR version or commit, and how you run it (Docker, Helm, or from source).
- The database (SQLite, in-memory, or Postgres), and whether `--smart` is on.
- The smallest configuration and request sequence that shows the problem.
- What an attacker gains: whose data, which operation, and what scope or role they started with.

**Do not include real patient data** in a report, a log excerpt, or a proof of concept. Use
synthetic resources such as those in [`fixtures/mock-fhir`](fixtures/mock-fhir/README.md).

We acknowledge your report. We tell you whether we consider it a vulnerability. We keep you
informed while we fix it, and we agree on a disclosure date with you. We credit reporters in the
release notes unless you prefer not to be named.

## What is in scope

- Bypassing authentication or SMART scope and compartment enforcement, on REST, GraphQL, or
  `/sync`. This includes reading or writing another patient's resources.
- Evading, falsifying, or silently truncating the audit trail
  ([governance](docs/governance.md)), or evading rate limits and quotas.
- Injection through search parameters, GraphQL, FHIRPath, CQL, or the mapping language.
- Server-side request forgery or arbitrary file access through package installation,
  terminology, or export.
- Remote code execution, memory-safety problems, and requests that make the server do
  disproportionate work for their size.
- Secrets leaking into logs, responses, or the database.

## What is out of scope

- `--smart-demo-login`. It accepts any username and verifies nothing. It exists only for local
  testing and conformance runs.
- A server running **without** `--smart` on an untrusted network. Without it, every endpoint
  is open, as documented.
- Attacks that need write access to the database. As
  [docs/governance.md](docs/governance.md#rate-limits-quotas-metering-and-audit) says, the audit
  chain narrows where such an attacker can hide. It does not remove those places.
- Findings in dependencies that do not affect ReFHIR. Report those upstream. We track
  advisories with Dependabot and `cargo deny`.

For how to run ReFHIR safely, see [deploy/production.md](deploy/production.md).
