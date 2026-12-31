# Getting started

Pick one path. **Docker** is for running a server (your machine, VM, or cluster) without installing Rust. **From source** is for running ReFHIR from a clone of the repository.

| | Docker | From source |
|---|--------|-------------------|
| **You need** | Docker (and optionally Docker Compose) | Rust 1.89 ([rust-toolchain.toml](../rust-toolchain.toml)), Git |
| **You get** | A `refhir` process in a container | `cargo run -p refhir` from a clone |
| **Config** | `refhir.toml` on the host (recommended) | `refhir.toml` in the clone, command-line flags, or both |
| **Data** | Docker volume (for example, `/data`) | `refhir.sqlite` in the clone, or `--memory` |

Configuration is a `refhir.toml` file plus command-line flags. For the file search order, the packages installed on first start, and every flag, see [Configuration](configuration.md). For a production deployment, start from [deploy/production.md](../deploy/production.md).

## Docker

Use this when you only want to **run** ReFHIR, not build it from source.

**1. Get an image**

- **Release image**: `ghcr.io/hai-hq/refhir:latest`, or pin a version such as `ghcr.io/hai-hq/refhir:0.3.0`
- **Build from the repo** (no registry needed):

  ```bash
  git clone https://github.com/hai-hq/refhir.git
  cd refhir
  docker build -t refhir:local .
  ```

**2. Create configuration (recommended)**

```bash
cp refhir.toml.example refhir.toml
```

Edit `refhir.toml` for bind address, database path under `/data`, optional `packages` (IGs), SMART, and terminology. The image ships a minimal default at `/etc/refhir/refhir.toml`. If you mount your own file, it replaces the default.

**3. Run**

Compose (builds the image from the clone and mounts the example config):

```bash
docker compose up --build
```

Or run the release image with persistent data and your config:

```bash
docker run --rm -p 127.0.0.1:8080:8080 \
  -e REFHIR_ALLOW_UNAUTHENTICATED=1 \
  -v refhir-data:/data \
  -v "$PWD/refhir.toml:/etc/refhir/refhir.toml:ro" \
  -e REFHIR_PACKAGE_CACHE=/data/package-cache \
  ghcr.io/hai-hq/refhir:latest
```

If you built locally, use `refhir:local` instead of `ghcr.io/hai-hq/refhir:latest`.

**Kubernetes:** [deploy/helm/refhir](../deploy/helm/refhir/README.md).

## From source

Use this when you want to run ReFHIR from a clone of the repository.

**1. Clone and toolchain**

```bash
git clone https://github.com/hai-hq/refhir.git
cd refhir
# rustup installs 1.89 from rust-toolchain.toml
```

**2. Configuration (optional)**

```bash
cp refhir.toml.example refhir.toml
```

For a quick try, you can skip the file and pass flags only (next step).

**3. Run the server**

A build from source has no prepared packages file. For this reason, these commands set `REFHIR_PACKAGE_DOWNLOAD=true`. This setting lets the first start download the R4 packages. Without it, the server downloads nothing. `refhir package-bundle` makes the file once. After that, you do not need the setting. See [deploy/production.md](../deploy/production.md#preparing-the-packages).

A SQLite file in the clone:

```bash
REFHIR_PACKAGE_DOWNLOAD=true cargo run -p refhir -- --sqlite refhir.sqlite
```

In memory (no file, good for trying things):

```bash
REFHIR_PACKAGE_DOWNLOAD=true cargo run -p refhir -- --memory
```

**4. Load demo data (optional)**

The demo files name their own ids, so the seed script loads them with `PUT [type]/[id]`. A server
accepts that only when it starts with `--update-as-create` (or `update_as_create = true` under
`[conformance]`). Start the server that way:

```bash
REFHIR_PACKAGE_DOWNLOAD=true cargo run -p refhir -- --memory --update-as-create
```

Then, with Go 1.27+ installed:

```bash
cd clients/go && go run ./cmd/seed -url http://127.0.0.1:8080
```

See [fixtures/mock-fhir/README.md](../fixtures/mock-fhir/README.md) and [clients/go/README.md](../clients/go/README.md#demo-data-seed-script).

**Packages at runtime:** To add IGs after the `[fhir].version` defaults, use `[conformance].packages` or repeat `--package`. After startup, `POST /ImplementationGuide/$install` can install `name@version` from the registry when SMART is enabled (`system/*.write`). To override the package source, set `REFHIR_PACKAGE_REGISTRY`. Its value is a registry or mirror URL, or `s3://bucket/prefix` for a bundle that you host yourself. You build that bundle with `scripts/package-bundle.py` (see [deploy/production.md](../deploy/production.md#package-source)). Release archives and container images carry the release defaults in a prepared file (`refhir-packages.bundle`, beside the binary). Their first start needs no network. The server downloads nothing unless `[conformance].package_download = true`. For a binary that you built yourself, make the file with `refhir package-bundle` (see [deploy/production.md](../deploy/production.md#preparing-the-packages)). Alternatively, turn on that setting, and the binary downloads the packages from the source above on its first start.

## Verify the server

The base URL defaults to **http://127.0.0.1:8080** (or the host/port in `refhir.toml` / `--bind`).

```bash
curl -s http://127.0.0.1:8080/metadata
```

## HTTP examples

```bash
# The server assigns the id of a resource it creates (see fhir-api.md#resource-ids).
ID=$(curl -s -X POST http://127.0.0.1:8080/Patient \
  -H 'Content-Type: application/fhir+json' \
  -d '{"resourceType":"Patient","active":true,"name":[{"family":"Ann"}]}' | jq -r .id)

curl -s "http://127.0.0.1:8080/Patient/$ID"
curl -s 'http://127.0.0.1:8080/Patient?name=ann'
curl -s "http://127.0.0.1:8080/Patient/$ID/_history"

curl -s -X POST http://127.0.0.1:8080/Observation \
  -H 'Content-Type: application/fhir+json' \
  -d "{\"resourceType\":\"Observation\",\"subject\":{\"reference\":\"Patient/$ID\"},\"code\":{\"coding\":[{\"code\":\"8480-6\"}]},\"effectiveDateTime\":\"2020-01-02\"}"
```
