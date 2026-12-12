{{- define "aur.fullname" -}}
{{- if contains .Chart.Name .Release.Name }}{{ .Release.Name | trunc 63 | trimSuffix "-" }}{{ else }}{{ printf "%s-%s" .Release.Name .Chart.Name | trunc 63 | trimSuffix "-" }}{{ end }}
{{- end }}

{{- define "aur.labels" -}}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
app.kubernetes.io/part-of: atomic-usb
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
{{ include "aur.selectorLabels" . }}
{{- end }}

{{- define "aur.selectorLabels" -}}
app.kubernetes.io/name: {{ .Chart.Name }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{- define "aur.computersSecret" -}}
{{- default (printf "%s-computers" (include "aur.fullname" .)) .Values.existingComputersSecret }}
{{- end }}

{{- define "aur.tlsSecret" -}}
{{- default (printf "%s-tls" (include "aur.fullname" .)) .Values.tls.existingSecret }}
{{- end }}
