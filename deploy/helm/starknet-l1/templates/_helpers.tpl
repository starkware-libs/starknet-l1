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
SignatureScheme::ALL in starknet-pq-ledger-core. Whether the network accepts them is not
checked. */}}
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
restarts it. */}}
{{- define "spq.nodeProbes" -}}
startupProbe:
  tcpSocket:
    port: p2p
  periodSeconds: 10
  failureThreshold: 90
livenessProbe:
  tcpSocket:
    port: p2p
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
