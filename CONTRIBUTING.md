# Contributing to ReFHIR

Thanks for helping. ReFHIR stores and serves clinical data. We review changes for correctness and
safety first, and for speed second.

- **Found a security problem?** Do not open an issue. Follow [SECURITY.md](SECURITY.md).
- **Found a bug or want a feature?** Search the [issues](https://github.com/hai-hq/refhir/issues)
  first. Then open one with the template. For anything large, open an issue *before* you write
  code, so that we can agree on the approach.
- **Fixing a typo or a small bug?** Send the pull request directly.

We expect everyone who takes part to follow the [Code of Conduct](CODE_OF_CONDUCT.md).

## Set up

You need Rust 1.89 (`rustup` installs it from `rust-toolchain.toml`). You need Go 1.27+ and
Node 20+ only for the clients. You need Docker only for the image and the Postgres TLS tests. The
full list is in [docs/development.md](docs/development.md).

```bash
git clone https://github.com/hai-hq/refhir.git
cd refhir
just check            # or: cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace
```

## Before you open a pull request

CI runs these, so run them first:

| Change touches | Run |
|----------------|-----|
| Rust | `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` |
| Postgres code | the Postgres tests, with `REFHIR_TEST_POSTGRES_URL` set ([how](docs/development.md#tests-that-need-a-database)) |
| `clients/go` | `cd clients/go && go vet ./... && go test ./...` |
| `clients/ts` | `cd clients/ts && npm ci && npm run build && npm test` |
| Markdown | `python3 scripts/check-doc-links.py` |

A pull request runs the fast checks: formatting, clippy, build and test, dependency policy, the
Helm chart, and the docs links. The slower checks run on `main`: the Postgres and multi-process
tests, the release build, the container image, and the SMART Inferno conformance run. If your
change touches the database code, the Dockerfile, or SMART, run those checks on your branch first.
You can run them from the Actions tab (*CI → Run workflow*, and *SMART Inferno smoke → Run
workflow*). You can also run them locally with the instructions in
[docs/development.md](docs/development.md).

Then:

1. **Add a test** that fails without your change. Handlers and the engine have unit tests next to
   them. Tests for behavior over HTTP and `/sync` are in `crates/server/src/tests.rs`. Tests for
   multi-process behavior are in `crates/refhir/tests/`.
2. **Update the docs** if a flag, endpoint, setting, or behavior changes. Setting names live in
   [`refhir.toml.example`](refhir.toml.example). That file should document every setting. The
   website publishes these docs. [site/README.md](site/README.md) tells you how to preview or add a
   page.
3. **Add a line to [CHANGELOG.md](CHANGELOG.md)** under *Unreleased*, in the section that fits
   (Added, Changed, Fixed, Security). Say what a user notices, not how you did it.
4. **Keep the change focused.** A bug fix does not need a refactor alongside it. Send a refactor
   separately.

Write commit messages as a short imperative sentence ("Add /readyz probe"). When the *why* is not
obvious, put the detail in the body. We use squash merging, so the pull request title becomes the
commit message.

## Things that need extra care

- **Schema changes.** Migrations are forward-only, and shipped migrations are frozen. If a
  migration's checksum changed, a database refuses to start. Add a new numbered migration to
  **both** SQLite and Postgres. Never edit an old one. Read [Changing the schema](docs/development.md#changing-the-schema).
- **The `/sync` protocol and HTTP API.** Existing clients depend on them. Add fields rather than
  change or remove them. Note any break in the changelog.
- **Authorization.** Anything that reads or writes a resource must go through scope and
  compartment enforcement. Anything that touches a record belongs in the audit trail. A new
  endpoint needs a test that checks that the server refuses a token without the scope.
- **Secrets.** Never commit `refhir.toml`, tokens, keys, or real patient data. Use synthetic data.
  The examples in [`fixtures/mock-fhir`](fixtures/mock-fhir/README.md) are safe to copy.

## Licensing of contributions

ReFHIR is licensed under the [Apache License 2.0](LICENSE). Unless you say otherwise, a
contribution you submit is licensed under the same terms, as section 5 of that license provides.
Only submit code you wrote, or that you have the right to submit under that license. If you copy
anything, say in the pull request where it came from. Keep its notices.
