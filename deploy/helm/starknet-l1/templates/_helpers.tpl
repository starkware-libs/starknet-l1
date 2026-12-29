{{/* The prefix of every resource's name: the release's. */}}
{{- define "spq.name" -}}
{{- .Release.Name | trunc 40 | trimSuffix "-" -}}
{{- end -}}

{{/* The labels of every resource. */}}
{{- define "spq.labels" -}}
app.kubernetes.io/name: starknet-l1
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version }}
{{- end -}}

{{/* The selector of one kind of pod: (dict "root" $ "app" "spq-producer"). */}}
{{- define "spq.selector" -}}
app: {{ .app }}
app.kubernetes.io/instance: {{ .root.Release.Name }}
{{- end -}}

{{/* An image, {repository, tag}, both required: (dict "image" .Values.images.producer "name" "producer"). */}}
{{- define "spq.image" -}}
{{- $repository := required (printf "images.%s.repository is required" .name) .image.repository -}}
{{- $tag := required (printf "images.%s.tag is required" .name) .image.tag -}}
{{- printf "%s:%s" $repository $tag -}}
{{- end -}}

{{/* A number of the values as the text a process parses. Helm reads a number written without
quotes as a float, and prints a float of a million or more as 1e+06, which no binary takes: a
whole number is given in digits. From 2^53 on a float no longer holds every whole number, so
the digits that were written may be lost, and the render fails: such a number is written in
quotes. A string, and anything else that is set, is given as it is, and null as nothing. */}}
{{- define "spq.plainNumber" -}}
{{- if and (kindIs "float64" .) (eq . (floor .)) -}}
{{- if or (ge . 9007199254740992.0) (le . -9007199254740992.0) -}}
{{- fail (printf "the number %s must be written in quotes: without them, a number of 2^53 or more can lose digits" (toJson .)) -}}
{{- end -}}
{{- int64 . -}}
{{- else if not (kindIs "invalid" .) -}}
{{- . -}}
{{- end -}}
{{- end -}}

{{/* This cluster's producer, 1 to network.producers. */}}
{{- define "spq.producerNumber" -}}
{{- $number := required "producer.number is required: this cluster's producer, 1 to network.producers" .Values.producer.number | int -}}
{{- if or (lt $number 1) (gt $number (int .Values.network.producers)) -}}
{{- fail (printf "producer.number must be 1 to network.producers (%d), got %d" (int .Values.network.producers) $number) -}}
{{- end -}}
{{- $number -}}
{{- end -}}

{{/* Fails unless simulator.schemeProbabilities is unset, empty, or a map of schemes to whole
percentages totaling 100: the simulator does not start on anything else. The schemes are
SignatureScheme::ALL in starknet-pq-ledger-core. */}}
{{- define "spq.checkSchemeProbabilities" -}}
{{- $probabilities := .Values.simulator.schemeProbabilities -}}
{{- if not (or (kindIs "map" $probabilities) (kindIs "invalid" $probabilities)) -}}
{{- fail (printf "simulator.schemeProbabilities must be a map of schemes to percentages, got %s" (toJson $probabilities)) -}}
{{- end -}}
{{- with $probabilities -}}
{{- $schemes := list "SLH-DSA-SHA2-128s" "SLH-BLAKE2s-128s" "SLH-BLAKE2s-128f" "SLH-DSA-SHA2-128f" -}}
{{- $total := 0 -}}
{{- range $scheme, $percent := . -}}
{{- if not (has $scheme $schemes) -}}
{{- fail (printf "simulator.schemeProbabilities names the unknown scheme %s, not one of %s" $scheme (join ", " $schemes)) -}}
{{- end -}}
{{- if not (regexMatch "^(0|[1-9][0-9]?|100)$" (toJson $percent)) -}}
{{- fail (printf "simulator.schemeProbabilities.%s must be a whole number from 0 to 100, got %s" $scheme (toJson $percent)) -}}
{{- end -}}
{{- $total = add $total (int $percent) -}}
{{- end -}}
{{- if ne (int $total) 100 -}}
{{- fail (printf "simulator.schemeProbabilities must total 100, got %d" (int $total)) -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{/* This cluster's producer's P2P address by its pod's name, for the nodes of the cluster. */}}
{{- define "spq.localProducer" -}}
{{- printf "%s-producer-0.%s-producers:9000" (include "spq.name" .) (include "spq.name" .) -}}
{{- end -}}

{{/* The peers of a node of this cluster that is not the producer: the producer here, then
the producers of the other clusters. */}}
{{- define "spq.nodePeers" -}}
{{- join " " (prepend (.Values.peers | default list) (include "spq.localProducer" .)) -}}
{{- end -}}

{{/* The pod's security context, as deploy/k8s. */}}
{{- define "spq.podSecurityContext" -}}
securityContext:
  runAsNonRoot: true
  runAsUser: 10001
  fsGroup: 10001
{{- end -}}

{{/* A private key from the secret store, for one pod. The three helpers below take one dict:
"root", the chart's context; "name", the Secret's name without the release and the hash; "file",
the name of the file the pod reads; "key", the key's name in the store; "neededBy", the value
that makes the store required; "namespace", if it is not the release's.

The Secret has a name of its own per store and key: the process reads the key only at startup, so
naming another one restarts the pod, which then waits for that key and never mounts the old
one. */}}
{{- define "spq.keySecretName" -}}
{{- printf "%s-%s-%s" (include "spq.name" .root) .name (toJson (list .root.Values.externalSecrets.store .key) | sha256sum | trunc 8) -}}
{{- end -}}

{{- define "spq.keyExternalSecret" -}}
# The operator makes a Secret of the same name, with the key's line, from the secret store.
apiVersion: external-secrets.io/v1
kind: ExternalSecret
metadata:
  name: {{ include "spq.keySecretName" . }}
  {{- with .namespace }}
  namespace: {{ . | quote }}
  {{- end }}
  labels:
    {{- include "spq.labels" .root | nindent 4 }}
spec:
  secretStoreRef:
    name: {{ required (printf "externalSecrets.store is required with %s" .neededBy) .root.Values.externalSecrets.store | quote }}
    kind: ClusterSecretStore
  data:
    - secretKey: {{ .file }}
      remoteRef:
        key: {{ .key | quote }}
{{- end -}}

{{- define "spq.keyVolume" -}}
# Readable by root and the pod's group (fsGroup) alone.
- name: {{ .file }}
  secret:
    secretName: {{ include "spq.keySecretName" . }}
    defaultMode: 0440
{{- end -}}

{{/* The annotations with which the cert-manager ClusterIssuer of the given name fills the Secret of
an Ingress's certificate. */}}
{{- define "spq.issuerAnnotations" -}}
cert-manager.io/cluster-issuer: {{ . | quote }}
acme.cert-manager.io/http01-edit-in-place: "true"
cert-manager.io/issue-temporary-certificate: "true"
{{- end -}}

{{/* Keeps a pod off the machine families in .families: N4 cannot attach the pd-balanced
Persistent Disks of the default storage class, and some N1 lack the AVX2 the prover is built
for. */}}
{{- define "spq.affinity" -}}
affinity:
  nodeAffinity:
    requiredDuringSchedulingIgnoredDuringExecution:
      nodeSelectorTerms:
        - matchExpressions:
            - key: cloud.google.com/machine-family
              operator: NotIn
              values: {{ toJson .families }}
{{- end -}}

{{/* For a Prometheus that finds its targets by annotation; Google Managed Prometheus takes the
PodMonitoring instead. */}}
{{- define "spq.scrapeAnnotations" -}}
prometheus.io/scrape: "true"
prometheus.io/port: {{ .Values.ports.metrics | quote }}
prometheus.io/path: /metrics
{{- end -}}

{{/* A node's probes: its P2P port opens once it has derived the two genesis keys and
read its chain back, which takes minutes on a long chain; after 15 minutes the kubelet
restarts it. From then on the kubelet connects to the metrics port, not the P2P port: a node
whose inbound slots are full closes a peer's connection for each new one before it reads a
byte, the kubelet's too. */}}
{{- define "spq.nodeProbes" -}}
startupProbe:
  tcpSocket:
    port: p2p
  periodSeconds: 10
  failureThreshold: 90
livenessProbe:
  tcpSocket:
    port: metrics
  periodSeconds: 30
{{- end -}}

{{/* The data volume of a StatefulSet: (dict "storage" .Values.producer.storage). */}}
{{- define "spq.dataVolumeClaim" -}}
volumeClaimTemplates:
  - metadata:
      name: data
    spec:
      accessModes: [ReadWriteOnce]
      {{- with .storage.className }}
      storageClassName: {{ . }}
      {{- end }}
      resources:
        requests:
          storage: {{ .storage.size }}
{{- end -}}
