{{/*
Resolve the namespace for all kubeclaw resources.

Uses .Values.namespace when explicitly set (legacy override path), otherwise
falls back to .Release.Namespace (the --namespace flag passed to helm install/upgrade).
This ensures that two Helm releases installed into different namespaces never
share resources — fixing the multi-release collision described in Story 165.

Usage: {{ include "kubeclaw.namespace" . }}
*/}}
{{- define "kubeclaw.namespace" -}}
{{- .Values.namespace | default .Release.Namespace -}}
{{- end -}}

{{/*
Full image reference for a named kubeclaw image.
Usage: include "kubeclaw.image" (dict "root" . "name" "kubeclaw-orchestrator")
*/}}
{{- define "kubeclaw.image" -}}
{{- $root := .root -}}
{{- $name := .name -}}
{{- if $root.Values.image.registry -}}
{{ $root.Values.image.registry }}/{{ $name }}:{{ $root.Values.image.tag }}
{{- else -}}
{{ $name }}:{{ $root.Values.image.tag }}
{{- end -}}
{{- end }}

{{/*
imagePullPolicy — defaults to Always when a registry is set, Never otherwise.
Override with image.pullPolicy.
*/}}
{{- define "kubeclaw.pullPolicy" -}}
{{- if .Values.image.pullPolicy -}}
{{ .Values.image.pullPolicy }}
{{- else if .Values.image.registry -}}
Always
{{- else -}}
Never
{{- end -}}
{{- end }}

{{/*
Storage class annotation block — omitted entirely when storageClass is empty
so the cluster default is used.
*/}}
{{- define "kubeclaw.storageClassName" -}}
{{- if .Values.storage.storageClass -}}
storageClassName: {{ .Values.storage.storageClass }}
{{- end -}}
{{- end }}

{{/*
Resolve the kubeclaw-secrets Secret name: existing or the one we create.
*/}}
{{- define "kubeclaw.secretName" -}}
{{- if .Values.secrets.existingSecret -}}
{{ .Values.secrets.existingSecret }}
{{- else -}}
kubeclaw-secrets
{{- end -}}
{{- end }}

{{/*
credentialSidecarContainer renders the Envoy sidecar container.
Caller must have already gated on .Values.credentialInjection.mode == "sidecar".
*/}}
{{- define "kubeclaw.credentialSidecarContainer" -}}
- name: credential-sidecar
  image: {{ .Values.credentialInjection.sidecar.image }}
  imagePullPolicy: IfNotPresent
  args: ["-c", "/etc/envoy/envoy.yaml"]
  ports:
    - name: proxy
      containerPort: {{ .Values.credentialInjection.sidecar.listenPort }}
  volumeMounts:
    - { name: envoy-config, mountPath: /etc/envoy, readOnly: true }
    - { name: broker-token, mountPath: /var/run/secrets/tokens, readOnly: true }
    # The egress CA is deliberately NOT mounted here (nor anywhere else). Mounting
    # a Secret volume at /etc/ssl/certs replaces the directory, deleting
    # ca-certificates.crt — which is exactly the file kubeclaw-infra's
    # envoy-sidecar-config.yaml's validation_context.trusted_ca reads. Envoy never references the private CA
    # (no tls_certificate on the downstream listener), and the workload doesn't
    # need it either — see src/credential-injection/workload-env.ts.
  resources: {{ toYaml .Values.credentialInjection.sidecar.resources | nindent 4 }}
  securityContext:
    runAsNonRoot: true
    runAsUser: 1337
    allowPrivilegeEscalation: false
    readOnlyRootFilesystem: true
    capabilities: { drop: [ALL] }
{{- end -}}

{{- define "kubeclaw.credentialSidecarVolumes" -}}
- name: envoy-config
  configMap:
    name: kubeclaw-envoy-sidecar
- name: broker-token
  projected:
    sources:
      - serviceAccountToken:
          audience: kubeclaw-credential-broker
          expirationSeconds: 600
          path: broker-token
{{/*
  No egress-ca volume: neither Envoy (no tls_certificate/private_key on the
  downstream listener in kubeclaw-infra's envoy-sidecar-config.yaml — it never MITMs TLS) nor
  the workload (built-in/catalog destinations are rewritten to http:// base
  URLs; see kubeclaw.llmBrokerEnv and workload-env.ts) ever reads the private
  CA.
*/}}
{{- end -}}

{{- define "kubeclaw.credentialSidecarEnv" -}}
- { name: HTTPS_PROXY,        value: "http://127.0.0.1:{{ .Values.credentialInjection.sidecar.listenPort }}" }
- { name: HTTP_PROXY,         value: "http://127.0.0.1:{{ .Values.credentialInjection.sidecar.listenPort }}" }
{{/* keep in sync with src/credential-injection/workload-env.ts workloadEnvForSidecar */}}
- { name: NO_PROXY,           value: "localhost,127.0.0.1,kubeclaw-redis,{{ include "kubeclaw.brokerAddress" . }},ollama,.svc,.svc.cluster.local,.cluster.local" }
{{- end -}}

{{/*
kubeclaw.brokerAddress — the credential broker's cluster DNS name. Defaults
to the bare Service name (resolves via the pod's own-namespace DNS search
path, same as kubeclaw-redis below); override credentialInjection.broker.address
if kubeclaw-infra's broker lives elsewhere (different release name or namespace).
*/}}
{{- define "kubeclaw.brokerAddress" -}}
{{- if .Values.credentialInjection.broker.address -}}
{{ .Values.credentialInjection.broker.address }}
{{- else -}}
kubeclaw-credential-broker
{{- end -}}
{{- end }}

{{/*
kubeclaw.llmBrokerEnv — LLM provider envs when credential injection is active
(sidecar or istio, not auditOnly). Channel pods are multi-group → operator-fallback
sentinel KC_PH_FALLBACK_<id> (MUST match FALLBACK_SENTINEL_PREFIX in
src/k8s/job-runner.ts) + http:// base URLs (TLS origination). Base URLs MUST match
the catalog's baseUrlEnvs in kubeclaw-infra's values.yaml (that chart now owns
the operator-curated catalog this broker publishes).
*/}}
{{- define "kubeclaw.llmBrokerEnv" -}}
- { name: OPENAI_API_KEY,      value: "KC_PH_FALLBACK_openai" }
- { name: OPENAI_BASE_URL,     value: "http://api.openai.com/v1" }
- { name: ANTHROPIC_API_KEY,   value: "KC_PH_FALLBACK_anthropic" }
- { name: ANTHROPIC_BASE_URL,  value: "http://api.anthropic.com" }
- { name: OPENROUTER_API_KEY,  value: "KC_PH_FALLBACK_openrouter" }
- { name: OPENROUTER_BASE_URL, value: "http://openrouter.ai/api/v1" }
- { name: VOYAGE_API_KEY,      value: "KC_PH_FALLBACK_voyage" }
- { name: VOYAGE_BASE_URL,     value: "http://api.voyageai.com" }
{{- end -}}

{{/*
Data volume source: a PVC reference normally, emptyDir when storage.ephemeral.
Call with (dict "root" $ "claim" "<pvc-name>").
*/}}
{{- define "kubeclaw.dataVolumeSource" -}}
{{- if .root.Values.storage.ephemeral -}}
emptyDir: {}
{{- else -}}
persistentVolumeClaim:
  claimName: {{ .claim }}
{{- end -}}
{{- end }}
