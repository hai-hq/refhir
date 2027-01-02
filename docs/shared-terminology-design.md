# Design note: large terminology that every tenant shares

Status: option A is implemented. The baseline below is from ReFHIR 0.1.2, before the change.

A host that serves many tenants (`--all-tenants`) holds the release's HL7 packages once, and every
tenant links to them in milliseconds. A package from a directory, such as an ICD-10 and ICD-11
package, does not get that treatment. Each tenant stores its own copy and compiles a catalog of its
own. This note says why, and how to make such packages work like the HL7 packages.

## How sharing works now

Sharing has two layers. The first saves disk and install time. The second saves memory and compile
time.

### One stored copy for each database

In the shared Postgres layout, a package can be stored once under `instance_id = 0`:

| What | Where | Shared or per tenant |
|------|-------|----------------------|
| StructureDefinitions | `structure_definitions`, instance 0 | Shared |
| CodeSystems, ValueSets, ConceptMaps, Questionnaires | `terminology`, instance 0 | Shared |
| Search parameters | `base_search_parameters`, instance 0 | Shared, with a tenant's differences in its `search_parameters` |
| Value set expansions | `base_expansions`, instance 0 | Shared, with a tenant's differences in its `value_set_expansion` |
| The link | `tenant_packages` (`owner = 0`) | Per tenant |

Row-level security lets every tenant read instance 0. Only the transaction that builds a shared
package can write it (`refhir.shared_writer`).

A package goes this way only when the installer gives the store a **content digest**. The first
tenant builds the shared copy under an advisory lock (`build_shared` in
`crates/postgres/src/conformance_store.rs`). Each later tenant gets it from `give_shared_package` →
`activate_shared`, which writes the link and what the tenant has that differs, and reads nothing of
the package. Then `finish_staging` in `crates/fhir/src/package.rs` logs `installed …@… from the catalog
the tenants share, without reading it; linked 8–290ms`.

Two installers give a digest today:

- `install_prepared` (`crates/fhir/src/prepared.rs`), for the packages in `refhir-packages.bundle`.
  The digest is the tarball's SHA-256 and the bundle format.
- `install_builtin_terminology` (`crates/fhir/src/builtin.rs`), for ISO 4217.

### One compiled catalog for each process

`Catalog::open` (`crates/fhir/src/catalog.rs`) asks the store `shared_catalog()`. The store says yes
only when every package of the tenant but `refhir.local` is a shared one, and its own extra
expansions are few (`sql_shared_catalog`). The key names the database, the shared
package ids, a hash of the tenant's search parameters, and a hash of the extras. `SharedCores`
compiles one `Core` for each key and hands the same `Arc` to every tenant with that key. The core
holds the types, the schema, and the terminology index, and its loader caches.

A tenant with rows in `refhir.local` (the terminology and search parameters written through the API)
has the same key, and the store names that package beside it (`SharedCatalog::own`). The core is
compiled without its rows. `Catalog::open_beside` adds them to a copy of the core that reads from the
tenant's own rows. Every canonical URL is answered from the rows of that URL alone, so the copy is
the catalog that reading everything gives, and it costs what the tenant wrote and not what the
packages hold. When the tenant and a package both have rows of one URL, everything is read.

A tenant that fails the test compiles and holds a `Core` of its own.

### What a tenant keeps of its own

Up to 0.2.1 each tenant had a copy of the search parameters and expansions of every package: 13 MB for
the packages of R4, for a tenant with no records. Two things were behind it. A search parameter's
status follows the tenant's own indexing (`pending` until its records are indexed), and an expansion
can change for one tenant when it adds a code system or another package. Almost no row did differ. From
version 10 of the shared layout, a tenant reads the shared rows in place and stores only the
differences (`crates/postgres/src/overlay.rs`):

- A row of the tenant's in `search_parameters` or `value_set_expansion` takes the place of the shared
  row with the same key. One marked `removed` says that the tenant does not have the shared row.
- `tenant_packages.waiting` lists the resource types whose shared search parameters the tenant has
  still to index. Status was the one column that differed as a rule, and it changes for a whole type at
  a time, so it is kept for each type and not for each parameter.
- `index_backfills.covers_shared` says that a job indexes the shared parameters of its type.
  `backfill_parameter` then lists only the tenant's own.
- A row that comes to equal the shared one is dropped again.
- A key that a package defines twice is always a row of the tenant's own, which says which definition
  the tenant has.

Measured on Postgres 17 with the packages of R4, an empty tenant took 13.0 MB before and 0.07 MB after.

## Why a directory package does not use it

`--package` and a tenant's `packages` list both reach `install_extra_packages`
(`crates/refhir/src/main.rs`). That calls `install_package` → `install_tree` →
`stage_package_deferred` → `stage_new_package` → `store.install_package` for each package
(`crates/fhir/src/npm.rs`, `crates/fhir/src/package.rs`). No digest is given, so:

1. The package is stored under the tenant's own instance id. This happens for every tenant, also
   when the package comes from the host's `--package`.
2. The tenant now has a package of its own, so `shared_catalog()` says no.
3. `install_extra_packages` calls `install_package` once for each spec. Each call ends with
   `finish_install` → `publish`, which compiles the tenant's **private** catalog from all its
   packages, the HL7 ones included.

The extra seconds are these compiles, not the package. The log of one tenant with
`["/packages/boolbyte", "/packages/icd"]`:

| Step | Time |
|------|------|
| Link the 7 shared HL7 packages | 0.2–0.4 s |
| Rebuild the catalog (shared core, already compiled) | 0.2–0.35 s |
| Expand 7 value sets that wait for a package | 0.3–0.6 s |
| Read and store `health.boolbyte.core` | 0.02–0.06 s |
| **Compile a private catalog** | **5.2–10.6 s** |
| Read and store `health.boolbyte.icd` (read 0.36–0.62 s, store 0.15–0.27 s) | 0.5–0.9 s |
| **Compile a private catalog again** | **6.2–10.8 s** |

Nothing is expanded or indexed for ICD at install: the package has no value sets, and the code
systems are indexed only when first used.

## How the terminology operations find a code system

`CodeSystem/$validate-code`, `$lookup`, `$subsumes`, and `ValueSet/$expand` go to
`terms::operation` (`crates/fhir/src/terms.rs`). It reads the tenant catalog's `MemoryTerminology`
(`crates/validate/src/terminology.rs`):

1. `Systems::by_url[url][version]` gives the variants of a code system. With no version, the
   release's version wins, then the latest. For the same URL and version, the package loaded last
   wins. A tenant's own `refhir.local` loads last.
2. A variant that is not held in memory is read through the `Loader` from a `TermSource`, then
   indexed and kept in a cache. Each cache has a budget of 8 MB, and the newest entry is always kept.
3. For a shared core, the `TermSource` reads the instance-0 rows (`base_view`). The index and the
   caches belong to the core, so every tenant of that core uses them.

So the operations already read from a database-wide store and a process-wide index. They do so for
every package that is installed with a digest. No change to the operations is necessary.

## Measured baseline

ReFHIR 0.1.2 image, Postgres 18 in Docker, one host with `--all-tenants --update-as-create`. Four
tenants were made one after another in each scenario. The machine is a 4-core laptop with other
containers running, so compare the rows, not the absolute numbers.

| Scenario | Host warm-up | Tenant made in (t1, t2, t3, t4) | Host memory added for each tenant |
|----------|--------------|----------------------------------|-----------------------------------|
| No packages | 20.3 s | 1.6, 1.7, 2.0, 1.9 s | about 12 MB |
| Tenants list Boolbyte's package | 19.4 s | 5.7, 6.9, 7.9, 8.1 s | about 53 MB |
| Tenants list Boolbyte's and ICD | 25.2 s | 25.6, 16.1, 25.6, 23.5 s | about 49 MB |
| Host `--package` both, tenants list none | 33.9 s | 15.1, 14.9, 17.5, 22.9 s | about 50 MB |

- `--package` does not make a package host-wide. The host adds it to every tenant's list, and the
  warm-up tenant compiles a private catalog that no tenant can use.
- Disk is not the problem. Four ICD copies added about 3 MB to `terminology`, because Postgres
  compresses the JSON.
- Terminology calls on a tenant with ICD (private catalog): ICD-10 `$validate-code` takes 90–171 ms
  the first time and 12–38 ms after. ICD-11 `$lookup` takes 241–379 ms. ICD-10 `$subsumes` after
  an ICD-11 call takes 151–211 ms.
- The two ICD indexes do not fit in the 8 MB code system cache together, so they evict each
  other. On one tenant: ICD-10 `$validate-code` 41 ms, 33 ms, then ICD-11 `$lookup` 376 ms, 24 ms,
  then ICD-10 `$validate-code` 185 ms. Every change of code system reads and indexes the row
  again.

To run it again, see [the appendix](#appendix-run-the-baseline-again).

## Options

### A. Give every package a content digest (recommended)

Compute a digest for a package from a directory, a `.tgz`, or a registry, and install it with
`stage_given_package` and `stage_package_in_pieces`, as `install_prepared` does.

- **Opt-in for each tenant.** A tenant that lists `/packages/icd` links to the stored copy in
  milliseconds. A tenant that does not list it does not see it.
- **Host-wide.** `--package` already adds the package to every tenant's list. With a digest, each
  tenant links to the one copy. The warm-up tenant then compiles the shared core for that package
  set, so the first real tenant does not.
- **One compiled catalog for each package set.** All packages of such a tenant are shared, so
  `shared_catalog()` says yes. A process holds one core for each distinct set, for example
  `{HL7}` and `{HL7, Boolbyte, ICD}`.
- **No new storage model.** The tables, the row-level security, the advisory lock, the damage
  check (`row_counts`), and the removal of an old version already exist and have tests.
- **A cache that fits.** With a shared core, all tenants of a package set use one code system
  cache. Calls that alternate between ICD-10 and ICD-11, from one tenant or from several, then
  evict each other on every call. Size `SYSTEM_CACHE_BYTES` to hold the largest code systems
  together, or keep the code systems of shared packages in the core once they are read. One copy
  for each process is affordable when it is not one copy for each tenant.

Estimate (not measured): a tenant with Boolbyte's and ICD opens in about the time of a tenant with
no packages, and adds about 12 MB, not 50 MB. The first tenant of a new package set in a process
compiles the core once, in 5 to 6 s.

The digest (`package_digest` in `crates/fhir/src/package.rs`) is the SHA-256 of every `.json`
file in the package root, in name order (name, length, bytes), and the bundle's `FORMAT`. These
are the files that `read_package` reads, so one digest gives one set of rows. A directory, a
`.tgz`, and a registry download of one package get the same digest.

### B. A host terminology layer outside the tenants' packages

A host flag loads code systems into one process-wide index, and every tenant's terminology falls
back to it.

- No per-tenant rows at all.
- The tenant's package list (`GET /admin/tenants/{name}`) does not show it. `$install` and
  `PATCH packages` do not apply to it.
- It needs a new precedence rule between the layer and each tenant's packages.
- Each process (primary, standby, replica) must have the same flag, or the tenant answers
  differently on each.
- It duplicates what instance 0 already does.

Not recommended.

### C. Keep ICD on one terminology tenant

Engine already sends its ICD-10 checks to Boolbyte's tenant. Customer tenants then open in about
2 s with no change to ReFHIR. A customer server cannot check ICD codes itself, for example against
a profile that binds `Condition.code` to ICD-10. This is a deployment choice, and it works with A.

### D. Install a tenant's listed packages with one rebuild

`install_extra_packages` rebuilds the catalog once for each spec. One rebuild for the whole list
saves 5 to 10 s for a tenant with two packages. The catalog stays private, so memory does not
change. This is part of A, not a substitute for it.

## Isolation and precedence

- A tenant cannot write instance 0 (row-level security and the `guard_shared` trigger).
- A tenant reads the shared rows of a package only when it has the package (migration 7). The
  catalog that tenants share reads as instance 0, and reads all of them. Any tenant can still see
  which packages have a shared copy (`packages`), but not their content.
- A tenant that writes a CodeSystem with the URL and version of a shared one gets its own catalog
  (`Catalog::detach_from_shared`). Its own copy loads last and answers for that tenant only. The
  other tenants keep the shared core.
- A tenant's CodeSystem with the same URL and another version is kept next to the shared one. A
  call that names a version gets that version. A call with no version gets the latest.
- One package name and version with other content (a directory edited without a new version)
  gets a shared copy of its own. Migration 7 makes a shared copy unique by name, version, and
  digest. Before, the first copy kept the place, and other content got a private copy.
- Removing a tenant removes the shared copies that no other tenant has (`purge_rows` calls
  `drop_unlinked_shared`). The host's warm-up tenant keeps them for the tenants that follow.

## Upgrades

- A tenant that lists `health.boolbyte.icd@0.2.0` gets a new shared copy (built by the first
  tenant, then linked). The older version is superseded for that tenant (`replaced_by`).
- The shared copy of 0.1.0 is removed when the last tenant gives it up and the process starts
  again (`collect_superseded`).
- A host-wide upgrade: mount the new directory and restart. Each tenant links the newer version
  as it opens.

## Memory and disk with hundreds of tenants

| | Today, with ICD | With option A |
|---|---|---|
| Rows for each tenant | The package (about 0.8 MB compressed for ICD), search parameters, expansions | Link, and the search parameters and expansions that differ |
| Memory for each tenant | A private catalog, about 50 MB | About 12 MB |
| Memory for each process | One core for each tenant with packages | One core for each distinct package set |
| ICD index and cache | One for each tenant | One for each package set |

At 300 tenants, today's private catalogs need about 15 GB on one host. With A they need about
3.6 GB plus one core for each package set.

## FHIR R4 conformance

The operations read the same `MemoryTerminology` from the same rows, whether the core is shared or
private. The answers do not change. The tests below compare a shared catalog with one read whole
(`Catalog::open_whole`), as the existing shared-core tests do.

## Not covered: SNOMED CT

A code system is one `terminology` row, read and indexed whole on a cache miss. SNOMED CT has
about 350,000 active concepts, hundreds of megabytes of JSON. Option A stores it once, but:

- `read_package` holds the parsed code system at install, which is several times its size.
- The index does not fit the 8 MB cache, so a lookup after an eviction reads and indexes it again.

SNOMED CT needs its own design: an index that the shared core always holds, or concepts stored as
rows. Do that after A.

## What changed for option A

| File | Change |
|------|--------|
| `crates/fhir/src/package.rs` | `stage_package` computes the digest, links a stored copy with `stage_given_package`, and else reads the package and stores it with `stage_package_in_pieces`. `package_digest` |
| `crates/fhir/src/prepared.rs` | `feed_package` hands a read package to the store in the bundle's pieces. `FORMAT` is shared |
| `crates/fhir/src/npm.rs` | `install_packages` stages a list of packages and loads the catalog once. `check_with` does not read a package whose stored copy has the same digest |
| `crates/persistence/src/lib.rs`, `crates/postgres/src/conformance_store.rs` | `shared_package_digests`. `activate_shared` and `build_shared` find a shared copy by name, version, and digest |
| `crates/postgres/migrations-shared/0007_shared_package_copies.sql` | A tenant reads only the shared packages it has. A shared copy is unique by name, version, and digest |
| `crates/postgres/src/tenant.rs` | `purge_rows` removes the shared copies that no other tenant has |
| `crates/refhir/src/main.rs` | `install_extra_packages` calls `install_packages` |
| `crates/validate/src/terminology.rs` | `SYSTEM_CACHE_BYTES` is 32 MB |
| `crates/fhir/src/catalog.rs` | A compiled catalog that a tenant holds does not count toward the 2 kept |

## Measured after the change

`scripts/perf-tenant-packages.sh` ran on the same 4-core laptop. It ran the 0.1.2 binary, then this
build, with the same prepared packages file. During the run after the last fix, the load average
was about 7, so its wall-clock times are high. The host logs count the work itself: catalogs
compiled, and time spent loading catalogs.

| Tenant | 0.1.2 | After the change |
|--------|-------|------------------|
| First with Boolbyte's package | 2 catalogs compiled | 2 catalogs compiled |
| Each later one, Boolbyte's package | 4.6 s of catalog loads | 0 compiled, 0.8–1.1 s of catalog loads |
| Each later one, Boolbyte's and ICD | 9.2 s of catalog loads | 0 compiled, 0.6–1.2 s of catalog loads |
| Each later one, both with `--package` | 9.1–12.2 s of catalog loads | 0 compiled, 0.5–0.8 s of catalog loads |
| Host memory after 4 tenants, Boolbyte's package | 332 MB | 228 MB |

| Terminology call, measured without load | 0.1.2 | After the change |
|-----------------------------------------|-------|------------------|
| ICD-10 `$validate-code` after an ICD-11 call | 100 ms | 10 ms |
| ICD-10 `$validate-code`, first call on another tenant | 77 ms | 9 ms |

The first measurement after the change found that each later tenant still compiled 2 catalogs.
The process keeps at most 2 compiled catalogs that no tenant holds. A tenant with an extra
package passes through 3 catalogs, so they pushed each other out. A catalog that a tenant holds
now takes no place among the 2 (`Retained::admit` in `crates/fhir/src/catalog.rs`).

## Tests

| Test | Where |
|------|-------|
| The digest is the same in any order and in the nested layout, ignores files that are not read, and changes with one byte or a renamed file | `crates/fhir/src/package.rs` |
| The rows that a fixture package gives are frozen with `FORMAT`, so a change to them needs a new `FORMAT` | `crates/fhir/src/package.rs` |
| Other content under the same version gets a shared copy of its own, which a third tenant links | `crates/postgres/src/tenancy_catalog_tests.rs` |
| Under row-level security, a tenant reads only the shared rows of the packages it has. Removing the last tenant that has a package removes it | `crates/postgres/src/tenancy_rls_tests.rs` |
| Two tenants install a directory package: one stored copy, one compiled catalog, and `$lookup`, `$validate-code` (code system and value set, `abstract=false`), `$subsumes`, and `$expand` answer as `Catalog::open_whole` does. Other files under the same version are another shared copy. A list of packages loads the catalog once | `crates/fhir/tests/shared_catalog.rs` |
| Two code systems of 5 MB and 11 MB used in turn are each read once | `crates/validate/src/terminology.rs` |
| A host serves two tenants given one directory package: the second links to it, compiles no catalog, and both hold the shared catalog | `crates/refhir/tests/tenants_host.rs` |
| The 2 catalogs kept are the 2 that no tenant holds, asked for last | `crates/fhir/src/catalog.rs` |

Precedence and upgrades are unchanged, and their existing tests cover them
(`tenancy_catalog_tests.rs`, `shared_core_postgres.rs`).

## Known limits

- A copy from the release's prepared file and a copy from the same package's files have other
  digests (the tarball's against the files'). They do not meet, so a database can hold both. This
  happens only when a host without the prepared file stored the release's packages first.
- A process of 0.1.2 or earlier fails to install a package that has two shared copies. Upgrade
  every process of a deployment together.

## Decisions

1. **ReFHIR: option A.** A digest for every package, so that any package that several tenants
   list is stored once and linked. Tenants choose their own packages. Nothing is given to every
   tenant by default.
2. **Boolbyte: one terminology tenant.** One tenant holds ICD-10, ICD-11, and later SNOMED CT.
   Boolbyte's services send their terminology calls to it. Customer tenants are not given these
   packages. Option C is therefore the deployment, not an interim step.

Still open:

1. SNOMED CT: a separate design after A. The terminology tenant needs it, because one tenant also
   hits the cache and the read limits.

## Appendix: run the baseline again

`scripts/perf-tenant-packages.sh` starts Postgres and a ReFHIR host in Docker, makes four tenants
for each scenario, and removes every container at the end. It times each `POST /admin/tenants`
until the tenant serves `/metadata`, reads `docker stats` after each tenant, and times the
terminology calls. `PKG_A` is the small package and `PKG_B` the terminology package:

```bash
PKG_A=/path/to/fhir-package PKG_B=/path/to/icd-package scripts/perf-tenant-packages.sh
```

To measure a local build, set `REFHIR_IMAGE` to its image. To measure a binary on this machine,
set `REFHIR_BIN` to the binary and `REFHIR_PACKAGE_BUNDLE` to its prepared packages file.
