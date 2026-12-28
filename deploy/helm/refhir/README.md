# ReFHIR Helm chart

```bash
helm install refhir ./deploy/helm/refhir \
  --set fhir.version=r4 \
  --set conformance.packages[0]=hl7.fhir.us.core@6.1.0
```

The image tag is the chart's `appVersion` unless you set `image.tag`.

Production notes (Postgres URL, SMART secrets, and export storage): [../production.md](../../production.md).

When SMART is enabled behind an ingress, set `server.publicUrl`. Put credentials in `secretEnv`. It creates a Secret and wires env vars.

## Values that the chart checks

The chart has a `values.schema.json`. `helm install` and `helm upgrade` stop when a value has a name
that the chart does not know, or a value of the wrong type. The chart also stops in these cases:

- `smart.oidc.issuer` is set and `smart.enabled` is false.
- `smart.enabled` is true and the chart has no signing key passphrase.
- `server.trustedProxyHops` is above 0 and `server.trustedProxyPeers` is empty.
- Both `database.postgresUrl` and `secretEnv.REFHIR_POSTGRES_URL` are set.

## Secrets

The chart keeps secrets out of the ConfigMap:

- `database.postgresUrl` goes into the chart's Secret and reaches the server as
  `REFHIR_POSTGRES_URL`.
- Each key of `secretEnv` goes into the same Secret and becomes an environment variable.
- `smart.signingKeyPassphrase.existingSecret` names a Secret that you create. Its key
  `smart.signingKeyPassphrase.key` becomes `REFHIR_SIGNING_KEY_PASSPHRASE`, which encrypts the
  signing keys that the server stores in the database.

To create the passphrase Secret and use it, run these commands:

```bash
kubectl create secret generic refhir-signing-key --from-literal=passphrase="$(openssl rand -hex 32)"
helm install refhir ./deploy/helm/refhir \
  --set smart.enabled=true \
  --set smart.signingKeyPassphrase.existingSecret=refhir-signing-key
```

Keep the passphrase. Without it, the server cannot read the stored keys and does not start.

A change to the ConfigMap or the Secret changes the pod annotations `checksum/config` and
`checksum/secret`, so `helm upgrade` replaces the pods.

## Pod security

The pods run as user and group 10001 with a read-only root file system. The server writes only to
`/data` and `/tmp`, which are volumes. The container drops all capabilities, cannot gain
privileges, and uses the `RuntimeDefault` seccomp profile. The pods do not mount a service account
token. To change these settings, set `podSecurityContext` and `securityContext`.

## Network policy

To let in only the traffic you name, set `networkPolicy.enabled=true`. The policy lets in the peers
in `networkPolicy.ingressFrom` and the pods of the release, on the HTTP port. It refuses all other
incoming traffic. Your cluster needs a network plugin that enforces NetworkPolicy.

```yaml
networkPolicy:
  enabled: true
  ingressFrom:
    - namespaceSelector:
        matchLabels:
          kubernetes.io/metadata.name: ingress-nginx
```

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
  resource. The pod starts when `REFHIR_GATEWAY_TOKENS` in `secretEnv` gives it the secret of the
  gateway in front ([Gateway tokens](../../../docs/configuration.md#gateway-tokens)). It also starts
  with `server.allowUnauthenticated=true`, which says that the network lets only a gateway through.
- With `smart.enabled`, set `REFHIR_SMART_DCR_TOKEN` and `REFHIR_SMART_CONFIDENTIAL_SECRET` in
  `secretEnv`. Every pod must use the same values, and a pod refuses to start without them. Every
  pod must also use the same signing key passphrase.
- Each pod keeps its own package cache and export directory on an `emptyDir`. The writer that
  accepted an export job tracks it.
