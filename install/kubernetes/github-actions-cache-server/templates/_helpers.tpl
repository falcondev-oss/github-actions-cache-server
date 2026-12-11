{{/*
Expand the name of the chart.
*/}}
{{- define "github-actions-cache-server.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/*
Create a default fully qualified app name.
We truncate at 63 chars because some Kubernetes name fields are limited to this (by the DNS naming spec).
If release name contains chart name it will be used as a full name.
*/}}
{{- define "github-actions-cache-server.fullname" -}}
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

{{/*
Create chart name and version as used by the chart label.
*/}}
{{- define "github-actions-cache-server.chart" -}}
{{- printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/*
Common labels
*/}}
{{- define "github-actions-cache-server.labels" -}}
helm.sh/chart: {{ include "github-actions-cache-server.chart" . }}
{{ include "github-actions-cache-server.selectorLabels" . }}
{{- if .Chart.AppVersion }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
{{- end }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end }}

{{/*
Selector labels
*/}}
{{- define "github-actions-cache-server.selectorLabels" -}}
app.kubernetes.io/name: {{ include "github-actions-cache-server.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{/*
Create the name of the service account to use
*/}}
{{- define "github-actions-cache-server.serviceAccountName" -}}
{{- if .Values.serviceAccount.create }}
{{- default (include "github-actions-cache-server.fullname" .) .Values.serviceAccount.name }}
{{- else }}
{{- default "default" .Values.serviceAccount.name }}
{{- end }}
{{- end }}

{{/*
PVC name
*/}}
{{- define "github-actions-cache-server.pvcName" -}}
{{ include "github-actions-cache-server.fullname" . }}-data
{{- end }}

{{/*
Determine if PVC should be enabled.
If persistentVolumeClaim.enabled is explicitly set (true/false), use that value.
Otherwise, auto-enable when storage driver is "filesystem" or db driver is "sqlite".
*/}}
{{- define "github-actions-cache-server.pvcEnabled" -}}
{{- if kindIs "bool" .Values.persistentVolumeClaim.enabled -}}
  {{- .Values.persistentVolumeClaim.enabled -}}
{{- else -}}
  {{- or (eq .Values.config.storage.driver "filesystem") (eq .Values.config.db.driver "sqlite") -}}
{{- end -}}
{{- end }}

{{/*
Check if multiple replicas are possible (autoscaling enabled or replicaCount > 1).
*/}}
{{- define "github-actions-cache-server.multipleReplicas" -}}
{{- if or (and .Values.autoscaling.enabled (gt (.Values.autoscaling.maxReplicas | int) 1)) (gt (.Values.replicaCount | int) 1) -}}
true
{{- else -}}
false
{{- end -}}
{{- end }}

{{/*
Effective PVC access modes.
Automatically switches to ReadWriteMany when multiple replicas are possible
and the filesystem storage driver is used, to prevent errors when multiple
pods attach to the same volume.
*/}}
{{- define "github-actions-cache-server.pvcAccessModes" -}}
{{- if and (eq (include "github-actions-cache-server.multipleReplicas" .) "true") (eq .Values.config.storage.driver "filesystem") -}}
- ReadWriteMany
{{- else -}}
{{ toYaml .Values.persistentVolumeClaim.accessModes }}
{{- end -}}
{{- end }}

{{/*
Deployment update strategy. An explicit .Values.strategy wins. Otherwise a
single pod with a PVC stops before its replacement is created: the default
maxSurge would start the new pod first, and it would wait forever for a
ReadWriteOnce volume the old pod holds on another node. This stays a
RollingUpdate, because Kubernetes defaults rollingUpdate on existing
Deployments and server-side apply (Helm 4) cannot remove that unowned field,
so a switch to Recreate fails on upgrade.
*/}}
{{- define "github-actions-cache-server.strategy" -}}
{{- if .Values.strategy -}}
{{ toYaml .Values.strategy }}
{{- else if and (eq (include "github-actions-cache-server.pvcEnabled" .) "true") (ne (include "github-actions-cache-server.multipleReplicas" .) "true") -}}
type: RollingUpdate
rollingUpdate:
  maxSurge: 0
  maxUnavailable: 1
{{- end -}}
{{- end }}

{{/*
Validate configuration. Fails if incompatible settings are detected.
*/}}
{{- define "github-actions-cache-server.validate" -}}
{{- if and (eq .Values.config.db.driver "sqlite") (eq (include "github-actions-cache-server.multipleReplicas" .) "true") -}}
{{- fail "SQLite database driver cannot be used with multiple replicas (autoscaling enabled or replicaCount > 1). SQLite does not support concurrent access from multiple pods. Please switch to 'postgres' or 'mysql' database driver." -}}
{{- end -}}
{{- end }}

{{/*
Generate environment variables from config values.
*/}}
{{- define "github-actions-cache-server.env" -}}
- name: PORT
  value: "3000"
- name: API_BASE_URL
  value: {{ default (printf "http://%s.%s.svc.cluster.local:%v" (include "github-actions-cache-server.fullname" .) .Release.Namespace .Values.service.port) .Values.config.apiBaseUrl | quote }}
- name: ENABLE_DIRECT_DOWNLOADS
  value: {{ .Values.config.enableDirectDownloads | quote }}
- name: DIRECT_DOWNLOAD_URL_TTL_SECONDS
  value: {{ .Values.config.directDownloadUrlTtlSeconds | quote }}
- name: EAGER_MERGE
  value: {{ .Values.config.eagerMerge | quote }}
- name: MAX_CONCURRENT_MERGES
  value: {{ .Values.config.maxConcurrentMerges | quote }}
- name: DOWNLOAD_IDLE_TIMEOUT_MS
  value: {{ .Values.config.downloadIdleTimeoutMs | quote }}
- name: CACHE_CLEANUP_OLDER_THAN_DAYS
  value: {{ .Values.config.cacheCleanupOlderThanDays | quote }}
{{- if .Values.config.cacheMaxSizeBytes }}
- name: CACHE_MAX_SIZE_BYTES
  value: {{ .Values.config.cacheMaxSizeBytes | quote }}
{{- end }}
- name: CACHE_FILESYSTEM_MAX_USAGE_PERCENT
  value: {{ .Values.config.cacheFilesystemMaxUsagePercent | quote }}
- name: ORPHANED_STORAGE_GRACE_PERIOD_HOURS
  value: {{ .Values.config.orphanedStorageGracePeriodHours | quote }}
{{- if .Values.config.disableCleanupJobs }}
- name: DISABLE_CLEANUP_JOBS
  value: "true"
{{- end }}
{{- if .Values.config.debug }}
- name: DEBUG
  value: "true"
{{- end }}
{{- if .Values.config.managementApiKey }}
- name: MANAGEMENT_API_KEY
  value: {{ .Values.config.managementApiKey | quote }}
{{- end }}
{{/* Storage driver */}}
- name: STORAGE_DRIVER
  value: {{ .Values.config.storage.driver | quote }}
{{- if eq .Values.config.storage.driver "filesystem" }}
- name: STORAGE_FILESYSTEM_PATH
  value: {{ .Values.config.storage.filesystem.path | quote }}
{{- else if eq .Values.config.storage.driver "s3" }}
{{- with .Values.config.storage.s3 }}
{{- if .bucket }}
- name: STORAGE_S3_BUCKET
  value: {{ .bucket | quote }}
{{- end }}
{{- if .region }}
- name: AWS_REGION
  value: {{ .region | quote }}
{{- end }}
{{- if .endpointUrl }}
- name: AWS_ENDPOINT_URL
  value: {{ .endpointUrl | quote }}
{{- end }}
{{- if .accessKeyId }}
- name: AWS_ACCESS_KEY_ID
  value: {{ .accessKeyId | quote }}
{{- end }}
{{- if .secretAccessKey }}
- name: AWS_SECRET_ACCESS_KEY
  value: {{ .secretAccessKey | quote }}
{{- end }}
- name: STORAGE_S3_SOCKET_TIMEOUT_MS
  value: {{ .socketTimeoutMs | quote }}
{{- end }}
{{- else if eq .Values.config.storage.driver "gcs" }}
{{- with .Values.config.storage.gcs }}
{{- if .bucket }}
- name: STORAGE_GCS_BUCKET
  value: {{ .bucket | quote }}
{{- end }}
{{- if .serviceAccountKey }}
- name: STORAGE_GCS_SERVICE_ACCOUNT_KEY
  value: {{ .serviceAccountKey | quote }}
{{- end }}
{{- if .endpoint }}
- name: STORAGE_GCS_ENDPOINT
  value: {{ .endpoint | quote }}
{{- end }}
{{- end }}
{{- else if eq .Values.config.storage.driver "azblob" }}
{{- with .Values.config.storage.azblob }}
{{- if .account }}
- name: STORAGE_AZBLOB_ACCOUNT
  value: {{ .account | quote }}
{{- end }}
{{- if .container }}
- name: STORAGE_AZBLOB_CONTAINER
  value: {{ .container | quote }}
{{- end }}
{{- if .endpoint }}
- name: STORAGE_AZBLOB_ENDPOINT
  value: {{ .endpoint | quote }}
{{- end }}
{{- end }}
{{- end }}
{{/* Database driver */}}
- name: DB_DRIVER
  value: {{ .Values.config.db.driver | quote }}
{{- if eq .Values.config.db.driver "sqlite" }}
- name: DB_SQLITE_PATH
  value: {{ .Values.config.db.sqlite.path | quote }}
{{- else if eq .Values.config.db.driver "postgres" }}
{{- with .Values.config.db.postgres }}
{{- if .url }}
- name: DB_POSTGRES_URL
  value: {{ .url | quote }}
{{- else }}
{{- if .database }}
- name: DB_POSTGRES_DATABASE
  value: {{ .database | quote }}
{{- end }}
{{- if .host }}
- name: DB_POSTGRES_HOST
  value: {{ .host | quote }}
{{- end }}
{{- if .port }}
- name: DB_POSTGRES_PORT
  value: {{ .port | quote }}
{{- end }}
{{- if .user }}
- name: DB_POSTGRES_USER
  value: {{ .user | quote }}
{{- end }}
{{- if .password }}
- name: DB_POSTGRES_PASSWORD
  value: {{ .password | quote }}
{{- end }}
{{- end }}
{{- end }}
{{- else if eq .Values.config.db.driver "mysql" }}
{{- with .Values.config.db.mysql }}
{{- if .database }}
- name: DB_MYSQL_DATABASE
  value: {{ .database | quote }}
{{- end }}
{{- if .host }}
- name: DB_MYSQL_HOST
  value: {{ .host | quote }}
{{- end }}
{{- if .port }}
- name: DB_MYSQL_PORT
  value: {{ .port | quote }}
{{- end }}
{{- if .user }}
- name: DB_MYSQL_USER
  value: {{ .user | quote }}
{{- end }}
{{- if .password }}
- name: DB_MYSQL_PASSWORD
  value: {{ .password | quote }}
{{- end }}
{{- end }}
{{- end }}
{{- end }}
