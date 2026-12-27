{{- define "refhir.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" }}
{{- end }}

{{- define "refhir.fullname" -}}
{{- if .Values.fullnameOverride }}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- $name := default .Chart.Name .Values.nameOverride }}
{{- if contains $name .Release.Name }}
{{- .Release.Name | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- printf "%s-%s" .Release.Name $name | trunc 63 | trimSuffix "-" }}
{{- end }}
{{- end }}
{{- end }}

{{- define "refhir.labels" -}}
app.kubernetes.io/name: {{ include "refhir.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{- define "refhir.image" -}}
{{ .Values.image.repository }}:{{ .Values.image.tag | default .Chart.AppVersion }}
{{- end }}

{{/*
The chart Secret's data as YAML: secretEnv, and database.postgresUrl as REFHIR_POSTGRES_URL.
*/}}
{{- define "refhir.secretData" -}}
{{- $data := dict -}}
{{- range $key, $value := (.Values.secretEnv | default dict) -}}
{{- if $value -}}
{{- $_ := set $data $key (toString $value) -}}
{{- end -}}
{{- end -}}
{{- if and (eq .Values.database.kind "postgres") .Values.database.postgresUrl -}}
{{- $_ := set $data "REFHIR_POSTGRES_URL" .Values.database.postgresUrl -}}
{{- end -}}
{{- toYaml $data -}}
{{- end }}

{{/*
A change to the ConfigMap or the Secret changes these, so `helm upgrade` replaces the pods.
*/}}
{{- define "refhir.podAnnotations" -}}
checksum/config: {{ include (print .Template.BasePath "/configmap.yaml") . | sha256sum }}
checksum/secret: {{ include "refhir.secretData" . | sha256sum }}
{{- end }}

{{/*
The refhir container and pod volumes. Called with a dict: root (the chart context), role
("" for the single-process install, "writer" or "replica" in cluster mode), and data ("pvc" or
"empty").
*/}}
{{- define "refhir.pod" -}}
{{- $root := .root -}}
{{- $secretData := include "refhir.secretData" $root | fromYaml -}}
automountServiceAccountToken: false
securityContext:
  {{- toYaml $root.Values.podSecurityContext | nindent 2 }}
containers:
  - name: refhir
    image: {{ include "refhir.image" $root | quote }}
    imagePullPolicy: {{ $root.Values.image.pullPolicy }}
    securityContext:
      {{- toYaml $root.Values.securityContext | nindent 6 }}
    env:
      - name: REFHIR_CONFIG
        value: /etc/refhir/refhir.toml
      - name: REFHIR_PACKAGE_CACHE
        value: /data/package-cache
      {{- if eq .role "writer" }}
      - name: REFHIR_ROLE
        value: standby
      {{- else if eq .role "replica" }}
      - name: REFHIR_ROLE
        value: replica
      - name: REFHIR_PRIMARY_URL
        value: {{ default (printf "http://%s-primary:%v" (include "refhir.fullname" $root) $root.Values.service.port) $root.Values.cluster.primaryUrl | quote }}
      {{- end }}
      {{- range $key, $value := $secretData }}
      - name: {{ $key }}
        valueFrom:
          secretKeyRef:
            name: {{ include "refhir.fullname" $root }}-secrets
            key: {{ $key }}
      {{- end }}
      {{- with $root.Values.smart.signingKeyPassphrase }}
      {{- if .existingSecret }}
      - name: REFHIR_SIGNING_KEY_PASSPHRASE
        valueFrom:
          secretKeyRef:
            name: {{ .existingSecret }}
            key: {{ .key }}
      {{- end }}
      {{- end }}
    ports:
      - name: http
        containerPort: 8080
    # Ready means "send traffic here": 200 from the live writer and from a replica that is
    # keeping up, 503 from a standby and from a replica that has fallen behind.
    readinessProbe:
      httpGet:
        path: /healthz
        port: http
      periodSeconds: 2
      failureThreshold: 2
    # A standby is up and answering long before it is ready, so liveness only checks the port.
    livenessProbe:
      tcpSocket:
        port: http
      periodSeconds: 10
      failureThreshold: 6
    startupProbe:
      tcpSocket:
        port: http
      periodSeconds: 5
      failureThreshold: 120
    volumeMounts:
      - name: config
        mountPath: /etc/refhir
        readOnly: true
      - name: data
        mountPath: /data
      - name: tmp
        mountPath: /tmp
      {{- if $root.Values.database.tlsSecret }}
      - name: postgres-tls
        mountPath: /etc/refhir-pg-tls
        readOnly: true
      {{- end }}
    resources:
      {{- toYaml $root.Values.resources | nindent 6 }}
volumes:
  - name: config
    configMap:
      name: {{ include "refhir.fullname" $root }}
  - name: data
    {{- if and (eq .data "pvc") $root.Values.persistence.enabled }}
    persistentVolumeClaim:
      claimName: {{ include "refhir.fullname" $root }}
    {{- else }}
    emptyDir: {}
    {{- end }}
  - name: tmp
    emptyDir: {}
  {{- if $root.Values.database.tlsSecret }}
  - name: postgres-tls
    secret:
      secretName: {{ $root.Values.database.tlsSecret }}
  {{- end }}
{{- end }}

{{- define "refhir.checkCluster" -}}
{{- if and .Values.cluster.enabled (ne .Values.database.kind "postgres") -}}
{{- fail "cluster.enabled needs database.kind: postgres (SQLite cannot be shared between pods)" -}}
{{- end -}}
{{- if and .Values.database.tenant (ne .Values.database.kind "postgres") -}}
{{- fail "database.tenant needs database.kind: postgres (tenants share one Postgres database)" -}}
{{- end -}}
{{- $secretEnv := .Values.secretEnv | default dict -}}
{{- if and .Values.database.postgresUrl (index $secretEnv "REFHIR_POSTGRES_URL") -}}
{{- fail "set database.postgresUrl or secretEnv.REFHIR_POSTGRES_URL, not both" -}}
{{- end -}}
{{- if and .Values.smart.oidc.issuer (not .Values.smart.enabled) -}}
{{- fail "smart.oidc is set but smart.enabled is false: nobody signs in, so it protects nothing" -}}
{{- end -}}
{{- if and .Values.smart.signingKeyPassphrase.existingSecret (index $secretEnv "REFHIR_SIGNING_KEY_PASSPHRASE") -}}
{{- fail "set smart.signingKeyPassphrase.existingSecret or secretEnv.REFHIR_SIGNING_KEY_PASSPHRASE, not both" -}}
{{- end -}}
{{- $passphrase := or .Values.smart.signingKeyPassphrase.existingSecret (index $secretEnv "REFHIR_SIGNING_KEY_PASSPHRASE") -}}
{{- if and .Values.smart.enabled (not $passphrase) (not .Values.smart.allowUnencryptedSigningKey) -}}
{{- fail "smart.enabled needs smart.signingKeyPassphrase.existingSecret or secretEnv.REFHIR_SIGNING_KEY_PASSPHRASE, or smart.allowUnencryptedSigningKey: true" -}}
{{- end -}}
{{- if and .Values.server.trustedProxyHops (not .Values.server.trustedProxyPeers) -}}
{{- fail "server.trustedProxyHops needs server.trustedProxyPeers: the networks the proxies connect from" -}}
{{- end -}}
{{- end }}
