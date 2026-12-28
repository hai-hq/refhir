# Mock FHIR fixtures

JSON files used by the seed command (`clients/go/cmd/seed`). Each file is either:

- one FHIR resource with `resourceType` and `id`, or
- a FHIR **Bundle** (typical Synthea output). The loader takes `entry[].resource` and skips nested bundles.

Files can live in subfolders, for example `Patient/alice.json` and `Organization/org.json`. Duplicate `resourceType/id` values are deduped (the last file wins).

## Seed the server

The files name their own ids and refer to each other by `Type/id`. For this reason, the seed command loads them with `PUT [type]/[id]`. A server assigns the id of a resource that it creates, unless it starts with `--update-as-create` (or `update_as_create = true` under `[conformance]`). Start the server that way:

```bash
REFHIR_PACKAGE_DOWNLOAD=true cargo run -p refhir -- --memory --update-as-create

cd clients/go
go run ./cmd/seed -url http://127.0.0.1:8080

# explicit directory (path relative to clients/go)
go run ./cmd/seed -dir ../../fixtures/mock-fhir/library -url http://127.0.0.1:8080
```

Flags: `-dir`, `-url`, `-token`, `-batch` (resources per transaction, default 40), and `-timeout`.

When you re-seed the same ids, use a **fresh** database. Synthea re-runs produce the same logical patients only if you fix the random seed.

## Checked-in library

`library/` holds a small hand-written set (multiple patients, related persons, org, services, practitioner, encounter, and observation). It is good for quick local demos without installing Synthea.

## Synthea (~100 patients)

[Synthea](https://github.com/synthetichealth/synthea) exports one FHIR R4 **Bundle per patient** under `output/fhir/`. Point the seed command at that folder. You do not need to split bundles into per-type files.

```bash
# Install Synthea (Java), then from a working directory:
java -jar synthea-with-dependencies.jar -p 100 Massachusetts

# Seed ReFHIR from generated bundles
cd clients/go && go run ./cmd/seed \
  -dir /path/to/output/fhir \
  -url http://127.0.0.1:8080 \
  -batch 40
```

### Custom organization name

Synthea picks hospitals from `providers/hospitals.csv` (and related provider CSVs). To use **your** facility names, edit or replace those CSVs before you generate data. You can also post-process exports with **Flexporter**.

This example Flexporter mapping (`flexporter-rename-org.yaml` in this folder) sets `Organization.name` for hospital-type orgs:

```yaml
---
name: Rename hospitals
actions:
  - name: Hospital name
    set_values:
      - applicability: Organization.where(type.coding.code = 'hospital')
        fields:
          - location: Organization.name
            value: "Riverside Community Health"
```

To run the mapping on export, wire it in `synthea.properties` (see [Synthea Flexporter wiki](https://github.com/synthetichealth/synthea/wiki/Flexporter)). You can also run Flexporter on existing bundles.

### What ReFHIR accepts

Stock Synthea bundles include many R4 types. ReFHIR validates against its installed packages and reference rules. Some resources may fail validation or reference checks if dependencies are missing or narrative invariants fail on standalone POST. If a batch fails, the seed command stops and prints the `OperationOutcome`. Reduce `-batch` or filter bundles (Flexporter `keep_resources`) to the types you care about.

Start with the small `library/` set. Then scale up with Synthea, and tune the mappings.
