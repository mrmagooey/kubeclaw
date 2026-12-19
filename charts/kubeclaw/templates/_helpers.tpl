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
