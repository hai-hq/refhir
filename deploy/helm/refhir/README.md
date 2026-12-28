# ReFHIR Helm chart

```bash
helm install refhir ./deploy/helm/refhir \
  --set image.repository=ghcr.io/hai-hq/refhir \
  --set image.tag=latest \
  --set fhir.version=r4 \
  --set conformance.packages[0]=hl7.fhir.us.core@6.1.0
```

Production notes (Postgres URL, SMART secrets, and export storage): [../production.md](../../production.md).

When SMART is enabled behind an ingress, set `server.publicUrl`. Put credentials in `secretEnv`. It creates a Secret and wires env vars.

## Several processes on one database

With `cluster.enabled=true`, the chart runs a writers Deployment and a replicas Deployment against
one Postgres database, instead of a single pod. SQLite cannot be shared between pods, so
`database.kind` must be `postgres`.

```bash
helm install refhir ./deploy/helm/refhir \
  --set database.kind=postgres \
  --set secretEnv.REFHIR_POSTGRES_URL='postgresql://refhir:...@postgres:5432/refhir?sslmode=verify-full&sslrootcert=/etc/refhir-pg-tls/ca.crt' \
  --set database.tlsSecret=postgres-ca \
  --set cluster.enabled=true \
  --set cluster.writers=2 \
  --set cluster.replicas=2
```

- **Writers** all start as standbys. One takes the writer lease and serves. The others wait, and
  take over within a couple of seconds if it goes away. A rolling update or a lost node pauses
  writes only for that handover.
- **Replicas** serve reads from the same database. They send writes, `$export`, and
  `ImplementationGuide/$install` to the live writer through the `<release>-primary` Service.
- Readiness is `GET /healthz`. The live writer and a replica that is keeping up answer 200. A
  standby and a replica that has fallen behind answer 503. The main Service therefore only ever
  routes to pods that can answer. `<release>-primary` only ever has the live writer behind it.
- To read their own writes from a replica, clients may send `X-Refhir-Min-Ts` with the
  `X-Refhir-Commit-Ts` that they last saw. The Go and TypeScript clients do this on their own.
- Without `smart.enabled`, a pod refuses to start, because anyone who reaches it could change every
  resource. The exception is `server.allowUnauthenticated=true`, which says that a gateway in front
  decides who gets through.
- With `smart.enabled`, set `REFHIR_SMART_DCR_TOKEN` and `REFHIR_SMART_CONFIDENTIAL_SECRET` in
  `secretEnv`. Every pod must use the same values, and a pod refuses to start without them.
- Each pod keeps its own package cache and export directory on an `emptyDir`. The writer that
  accepted an export job tracks it.
