{{- /*
Hand-written (never touched by scripts/chart/generate.py). The coordinator.ha.* checks; the generated Deployment includes them.
*/ -}}

{{- /* The drain window in seconds: coordinator.ha.drainSeconds, 0..=600. Also the base of terminationGracePeriodSeconds (drain + 45). */ -}}
{{- define "kubeclaw.coordinator.drain" -}}
{{- $raw := .Values.coordinator.ha.drainSeconds -}}
{{- if kindIs "string" $raw -}}
{{- fail (printf "coordinator.ha.drainSeconds: %q is not a number of seconds (0 to 600)" $raw) -}}
{{- end -}}
{{- $d := int64 $raw -}}
{{- if or (lt $d 0) (gt $d 600) -}}
{{- fail (printf "coordinator.ha.drainSeconds: %v is outside 0 to 600" $raw) -}}
{{- end -}}
{{- $d -}}
{{- end -}}

{{- /* The coordinator replica count: 1 unless coordinator.ha.enabled, then coordinator.ha.replicas (at least 2). */ -}}
{{- define "kubeclaw.coordinator.replicas" -}}
{{- if .Values.coordinator.ha.enabled -}}
{{- $n := int64 .Values.coordinator.ha.replicas -}}
{{- if lt $n 2 -}}
{{- fail (printf "coordinator.ha.replicas: %v is below 2; active/active needs at least two coordinators (leave coordinator.ha.enabled false for one)" .Values.coordinator.ha.replicas) -}}
{{- end -}}
{{- $n -}}
{{- else -}}
1
{{- end -}}
{{- end -}}

{{- /* The broker's pod binding mode (KUBECLAW_BROKER_POD_BINDING): off, audit or enforce. */ -}}
{{- define "kubeclaw.broker.podBinding" -}}
{{- $m := .Values.broker.podBinding -}}
{{- if not (and (kindIs "string" $m) (has $m (list "off" "audit" "enforce"))) -}}
{{- fail (printf "broker.podBinding: %v must be off, audit or enforce" $m) -}}
{{- end -}}
{{- $m -}}
{{- end -}}

{{- /* The registry stale grace in seconds (KUBECLAW_BROKER_JOB_REGISTRY_GRACE_SECONDS), 0 to 900. */ -}}
{{- define "kubeclaw.broker.jobRegistryGrace" -}}
{{- $raw := .Values.broker.jobRegistryGraceSeconds -}}
{{- if not (or (kindIs "float64" $raw) (kindIs "int64" $raw) (kindIs "int" $raw)) -}}
{{- fail (printf "broker.jobRegistryGraceSeconds: %v is not a number of seconds (0 to 900)" $raw) -}}
{{- end -}}
{{- $g := int64 $raw -}}
{{- if or (lt $g 0) (gt $g 900) -}}
{{- fail (printf "broker.jobRegistryGraceSeconds: %v is outside 0 to 900" $raw) -}}
{{- end -}}
{{- $g -}}
{{- end -}}

{{- /* The install warning: task network policies are switched on through coordinator.extraEnv while the binding mode is not enforce. Empty otherwise. */ -}}
{{- define "kubeclaw.podBindingWarning" -}}
{{- $mode := include "kubeclaw.broker.podBinding" . -}}
{{- if ne $mode "enforce" -}}
{{- range .Values.coordinator.extraEnv -}}
{{- if and (eq .name "KUBECLAW_TASK_NETWORK_POLICIES") (eq (toString .value) "true") -}}
Task network policies are on but broker.podBinding is "{{ $mode }}": scoped tasks are always bound to their pod, other job tokens only when it is "enforce". Read kubeclaw_broker_pod_binding_total before switching.
{{- end -}}
{{- end -}}
{{- end -}}
{{- end -}}
