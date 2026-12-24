{{- define "preci.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 52 | trimSuffix "-" -}}
{{- end -}}

{{/* 52 characters leaves room for the suffixes Kubernetes and this chart add. */}}
{{- define "preci.fullname" -}}
{{- if .Values.fullnameOverride -}}
{{- .Values.fullnameOverride | trunc 52 | trimSuffix "-" -}}
{{- else -}}
{{- $name := include "preci.name" . -}}
{{- if contains $name .Release.Name -}}
{{- .Release.Name | trunc 52 | trimSuffix "-" -}}
{{- else -}}
{{- printf "%s-%s" .Release.Name $name | trunc 52 | trimSuffix "-" -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{/* What a selector matches, so it must never change between versions. */}}
{{- define "preci.selectorLabels" -}}
app.kubernetes.io/name: {{ include "preci.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end -}}

{{- define "preci.labels" -}}
{{ include "preci.selectorLabels" . }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | quote }}
{{- end -}}

{{- define "preci.image" -}}
{{- printf "%s:%s" .Values.image.repository (default .Chart.AppVersion .Values.image.tag) | quote -}}
{{- end -}}

{{/* Stops the install with a sentence when a value can't work. */}}
{{- define "preci.validate" -}}
{{- if not .Values.publicUrl -}}
{{- fail "publicUrl is required: it is the address people and GitHub use to reach preci. Add --set publicUrl=https://preci.example.com" -}}
{{- end -}}
{{- if not (regexMatch "^https?://[^/?#@ ]+(/[^?# ]*)?$" .Values.publicUrl) -}}
{{- fail "publicUrl must start with http:// or https:// and have no user name or query. Add --set publicUrl=https://preci.example.com" -}}
{{- end -}}
{{- if or (lt (int .Values.replicas) 0) (gt (int .Values.replicas) 1) -}}
{{- fail "replicas must be 0 or 1: the server's background jobs assume there is only one server. Add --set replicas=1" -}}
{{- end -}}
{{- if or (hasKey .Values.database "url") (hasKey .Values.database "password") -}}
{{- fail "The chart takes no database address or password, because it would be stored with the release. Put the address in a Secret and add --set database.existingSecret=<name>" -}}
{{- end -}}
{{- if contains "PRIVATE KEY" .Values.database.caCertificate -}}
{{- fail "database.caCertificate holds a private key. Give it only the authority's certificate: --set-file database.caCertificate=ca.crt" -}}
{{- end -}}
{{- end -}}
