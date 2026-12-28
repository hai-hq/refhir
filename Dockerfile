# syntax=docker/dockerfile:1

# rust:1.89-bookworm. Dependabot updates the digest.
FROM rust:1.89-bookworm@sha256:948f9b08a66e7fe01b03a98ef1c7568292e07ec2e4fe90d88c07bb14563c84ff AS builder
WORKDIR /app
COPY rust-toolchain.toml Cargo.toml Cargo.lock ./
COPY crates ./crates
# The cache mounts keep the registry and the compiled dependencies between builds, so a change to
# the source compiles only the crates it touches. The binary is copied out of the mounted target.
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,target=/app/target,sharing=locked \
    cargo build --release --locked -p refhir \
    && cp target/release/refhir /app/refhir
# The release's FHIR packages, read and expanded once here, so that the first start of a container
# stores them instead of downloading and reading them. This needs the network at build time only
# (packages.fhir.org, or the registry REFHIR_PACKAGE_REGISTRY names). The build stops unless the
# SHA-256 of each downloaded tarball is the one in deploy/fhir-packages.sha256.
COPY deploy/fhir-packages.sha256 scripts/verify-package-bundle.sh ./
RUN --mount=type=cache,target=/app/package-cache,sharing=locked \
    ./refhir package-bundle --out /app/refhir-packages.bundle --cache /app/package-cache \
    && sh ./verify-package-bundle.sh /app/refhir-packages.bundle ./fhir-packages.sha256

# debian:bookworm-slim. Dependabot updates the digest.
FROM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
# A numeric user, so that Kubernetes can check runAsNonRoot.
RUN groupadd -r -g 10001 refhir \
    && useradd -r -u 10001 -g 10001 -m refhir
WORKDIR /app
COPY --from=builder /app/refhir /usr/local/bin/refhir
# Found without being named: `../share/refhir/` from the binary.
COPY --from=builder /app/refhir-packages.bundle /usr/local/share/refhir/refhir-packages.bundle
COPY deploy/docker/refhir.toml /etc/refhir/refhir.toml
COPY refhir.toml.example /etc/refhir/refhir.toml.example
RUN mkdir -p /data /data/export /data/package-cache \
    && chown -R 10001:10001 /data
USER 10001:10001
ENV REFHIR_CONFIG=/etc/refhir/refhir.toml
VOLUME ["/data"]
EXPOSE 8080
ENTRYPOINT ["refhir"]
CMD []
