.PHONY: proto build test e2e e2e-gvisor e2e-firecracker e2e-state e2e-reservation e2e-reconcile e2e-auth e2e-pause e2e-sdk-python e2e-sdk-typescript e2e-lifecycle e2e-tracing e2e-secrets e2e-quota e2e-observability e2e-files e2e-pty run-controlplane run-nodeagent clean

GO ?= go
CARGO ?= cargo
GOBIN := $(shell $(GO) env GOPATH)/bin
export PATH := $(GOBIN):$(PATH)

# Build envd for the guest as a static binary (x86_64-unknown-linux-musl).
ENVD_TARGET ?= x86_64-unknown-linux-musl
ENVD_BIN := envd/target/$(ENVD_TARGET)/release/envd

proto:
	protoc \
		-I proto \
		--go_out=controlplane/gen --go_opt=paths=source_relative \
		--go-grpc_out=controlplane/gen --go-grpc_opt=paths=source_relative \
		proto/node/v1/node.proto proto/registry/v1/registry.proto

build: proto
	cd controlplane && $(GO) build ./...
	cd nodeagent && $(CARGO) build

envd:
	cd envd && $(CARGO) build --release --target $(ENVD_TARGET)

template-ext4: envd
	./scripts/build-template-ext4.sh alpine

test: build
	cd controlplane && $(GO) test ./...
	cd nodeagent && $(CARGO) test
	cd envd && $(CARGO) test
	cd sdk/python && python3 -m unittest discover -s tests

e2e: build
	./scripts/e2e.sh

e2e-gvisor: build
	./scripts/e2e-gvisor.sh

e2e-firecracker: build
	./scripts/e2e-firecracker.sh

e2e-state: build
	./scripts/e2e-state.sh

e2e-reservation: build
	./scripts/e2e-reservation.sh

e2e-reconcile: build
	./scripts/e2e-reconcile.sh

e2e-auth: build
	./scripts/e2e-auth.sh

e2e-pause: build
	./scripts/e2e-pause.sh

e2e-sdk-python: build
	./scripts/e2e-sdk-python.sh

e2e-sdk-typescript: build
	./scripts/e2e-sdk-typescript.sh

e2e-lifecycle: build
	./scripts/e2e-lifecycle.sh

e2e-tracing: build
	./scripts/e2e-tracing.sh

e2e-secrets: build
	./scripts/e2e-secrets.sh

e2e-quota: build
	./scripts/e2e-quota.sh

e2e-observability: build
	./scripts/e2e-observability.sh

e2e-files: build
	./scripts/e2e-files.sh

e2e-pty: build
	./scripts/e2e-pty.sh

run-controlplane:
	cd controlplane && $(GO) run ./cmd/controlplane --http-addr :8080 --grpc-addr :9090 --node-ttl 5s

run-nodeagent:
	cd nodeagent && $(CARGO) run -- --listen 127.0.0.1:9091 --controlplane 127.0.0.1:9090 --node-id node-1

clean:
	rm -rf controlplane/gen nodeagent/target
