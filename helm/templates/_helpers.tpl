{{- define "ai-agents-carrier.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- define "ai-agents-carrier.fullname" -}}
{{- if .Values.fullnameOverride -}}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- $name := default .Chart.Name .Values.nameOverride -}}
{{- if contains $name .Release.Name -}}
{{- .Release.Name | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- printf "%s-%s" .Release.Name $name | trunc 63 | trimSuffix "-" -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{/*
ServiceAccount the pod runs as.  Defaults to the release fullname; override
`serviceAccount.name` to run under one managed elsewhere — e.g. a
terraform-created Workload Identity account, whose GSA annotation this chart
must not own.
*/}}
{{- define "ai-agents-carrier.serviceAccountName" -}}
{{- default (include "ai-agents-carrier.fullname" .) .Values.serviceAccount.name -}}
{{- end -}}

{{/*
Non-empty when the app ConfigMap has anything in it. The ConfigMap and the
deployment's envFrom ask here, so that neither exists without the other.
*/}}
{{- define "ai-agents-carrier.hasConfig" -}}
{{- if or .Values.config .Values.llmIntegrations .Values.mcpIntegrations (.Values.gbrain).url (.Values.sentry).org (.Values.sentry).kmsKey (.Values.integrations).kmsKey (.Values.sandbox).namespace (.Values.agents).namespace (.Values.agentIdentity).enabled -}}
true
{{- end -}}
{{- end -}}

{{/*
Env var carrying one MCP server's bearer token. Explicit `apiKeyEnv` wins;
otherwise <NAME>_MCP_API_KEY, so a single secret-ref is enough per server.
Call with the integration entry as the context.
*/}}
{{- define "ai-agents-carrier.mcpApiKeyEnv" -}}
{{- default (printf "%s_MCP_API_KEY" (upper (replace "-" "_" .name))) .apiKeyEnv -}}
{{- end }}
