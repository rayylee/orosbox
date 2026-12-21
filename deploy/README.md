# Observability stack

This directory contains a self-contained Prometheus + Grafana + OpenTelemetry
Collector + Jaeger stack for Orosbox.

## Layout

```
deploy/
├── docker-compose.observability.yml
├── prometheus/prometheus.yml          # scrapes the control plane
├── otelcol/config.yaml                # OTLP gRPC -> Jaeger + debug
└── grafana/
    ├── dashboards/orosbox-overview.json
    └── provisioning/
        ├── datasources/prometheus.yaml
        ├── dashboards/orosbox.yaml
        └── alerting/
            ├── orosbox-alerts.yaml     # six provisioned alert rules
            ├── contact-points.yaml
            └── notification-policies.yaml
```

## Run

```bash
docker compose -f deploy/docker-compose.observability.yml up -d
```

- Grafana: http://localhost:3000 (anonymous admin)
- Prometheus: http://localhost:9090
- Jaeger: http://localhost:16686
- OTLP: `127.0.0.1:4317`

Start the control plane and node agent with tracing enabled and the HTTP API
reachable from the containers:

```bash
controlplane --http-addr 0.0.0.0:8080 --otel-endpoint 127.0.0.1:4317 --otel-insecure
nodeagent --otel-endpoint http://127.0.0.1:4317
```

The Prometheus scrape config uses `host.docker.internal:8080`; if the control
plane binds to `127.0.0.1` only, the container cannot reach it.

## Alerts

Six alert rules are provisioned under the **Orosbox** folder:

| Rule | Condition |
|---|---|
| HTTP 5xx ratio | 5xx / total > 5% for 5m |
| HTTP p99 latency | > 5s for 5m |
| No healthy nodes | `orosbox_healthy_nodes == 0` for 2m |
| Webhook failures | failure rate > 0 for 5m |
| Placement failures | rate > 0 for 5m |
| Reconcile cleanup | cleaned sandboxes rate > 0 for 5m |

Alerts route to the `orosbox-webhook` contact point. Edit
`grafana/provisioning/alerting/contact-points.yaml` and point it at your
Slack/PagerDuty/Teams webhook, then restart Grafana.

## Verify provisioning

```bash
curl -s localhost:3000/api/dashboards/uid/orosbox-overview | jq '.dashboard.title'
curl -s localhost:3000/api/v1/provisioning/alert-rules | jq '.[].title'
```

## Pinning images

The compose file uses `latest` tags for readability. Pin explicit versions in
production, for example:

```yaml
image: grafana/grafana-oss:13.4.0
image: prom/prometheus:v3.17.0
image: otel/opentelemetry-collector-contrib:0.167.0
image: jaegertracing/all-in-one:1.70.0
```
