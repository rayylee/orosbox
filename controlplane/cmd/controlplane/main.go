package main

import (
	"context"
	"flag"
	"log/slog"
	"net"
	"net/http"
	"os"
	"os/signal"
	"syscall"
	"time"

	"google.golang.org/grpc"
	"google.golang.org/grpc/reflection"

	registryv1 "github.com/orosbox/controlplane/gen/registry/v1"
	"github.com/orosbox/controlplane/internal/api"
	"github.com/orosbox/controlplane/internal/events"
	"github.com/orosbox/controlplane/internal/metrics"
	"github.com/orosbox/controlplane/internal/nodeclient"
	"github.com/orosbox/controlplane/internal/noderegistry"
	"github.com/orosbox/controlplane/internal/postgres"
	"github.com/orosbox/controlplane/internal/reconcile"
	"github.com/orosbox/controlplane/internal/registrygrpc"
	"github.com/orosbox/controlplane/internal/scheduler"
	"github.com/orosbox/controlplane/internal/store"
	"github.com/orosbox/controlplane/internal/tracing"
	"github.com/orosbox/controlplane/internal/webhook"
	"go.opentelemetry.io/contrib/instrumentation/google.golang.org/grpc/otelgrpc"
)

func main() {
	httpAddr := flag.String("http-addr", ":8080", "HTTP API listen address")
	grpcAddr := flag.String("grpc-addr", ":9090", "node registry gRPC listen address")
	nodeTTL := flag.Duration("node-ttl", 5*time.Second, "node heartbeat TTL")
	schedulerK := flag.Int("scheduler-k", 3, "best-of-K sample size")
	redisAddr := flag.String("redis-addr", "", "Redis address; empty uses the in-memory store")
	postgresDSN := flag.String("postgres-dsn", "", "Postgres DSN; empty disables the template catalog and audit")
	secretsMasterKey := flag.String("secrets-master-key", "", "base64 32-byte AES key for secrets at rest; empty disables secrets")
	authMode := flag.String("auth-mode", "none", "auth mode: none or apikey")
	bootstrapAdminKey := flag.String("bootstrap-admin-key", "", "raw admin API key to upsert at startup (requires --postgres-dsn)")
	ingressPort := flag.Int("ingress-port", 8080, "sandbox ingress port used by routing records")
	teamConcurrencyLimit := flag.Int("team-concurrency-limit", 0, "max concurrent sandboxes per team; 0 = unlimited")
	reservationResultTTL := flag.Duration("reservation-result-ttl", 30*time.Second, "reservation result TTL")
	reservationStaleTTL := flag.Duration("reservation-stale-ttl", 90*time.Second, "stale pending-create TTL")
	idempotencyTTL := flag.Duration("idempotency-ttl", 24*time.Hour, "idempotency key TTL")
	reconcileInterval := flag.Duration("reconcile-interval", 5*time.Second, "reconcile loop interval")
	reconcileGrace := flag.Duration("reconcile-grace", 30*time.Second, "grace period before cleaning missing sandboxes")
	ttlSweepInterval := flag.Duration("ttl-sweep-interval", 5*time.Second, "how often expired sandboxes are reaped")
	exitedTTL := flag.Duration("exited-ttl", 10*time.Minute, "how long exited sandboxes stay inspectable before the reaper deletes them")
	otelEndpoint := flag.String("otel-endpoint", "", "OTLP gRPC endpoint for trace export (host:port); empty disables tracing")
	otelInsecure := flag.Bool("otel-insecure", true, "use an insecure OTLP gRPC connection")
	otelSampleRatio := flag.Float64("otel-sample-ratio", 1.0, "trace sampling ratio when the caller has no trace context")
	flag.Parse()

	logger := slog.New(slog.NewJSONHandler(os.Stdout, nil))
	slog.SetDefault(logger)

	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()

	shutdownTracing, err := tracing.Init(ctx, tracing.Config{
		Endpoint:    *otelEndpoint,
		ServiceName: "orosbox-controlplane",
		Insecure:    *otelInsecure,
		SampleRatio: *otelSampleRatio,
	})
	if err != nil {
		logger.Error("otel init failed", "err", err)
		os.Exit(1)
	}
	defer func() {
		shutdownTracing(context.Background())
	}()

	registry := noderegistry.New(*nodeTTL)
	sched := scheduler.New(registry, *schedulerK)
	var st store.Store = store.NewMemory()
	var reservations store.ReservationStore = store.NewMemoryReservation()
	if *redisAddr != "" {
		redisStore, err := store.NewRedis(ctx, *redisAddr)
		if err != nil {
			logger.Error("redis init failed", "addr", *redisAddr, "err", err)
			os.Exit(1)
		}
		st = redisStore
		defer redisStore.Close()
		reservations = store.NewRedisReservation(
			redisStore.Client(),
			*reservationResultTTL,
			*reservationStaleTTL,
			*idempotencyTTL,
		)
		logger.Info("redis store enabled", "addr", *redisAddr)
	}

	var pg *postgres.DB
	if *postgresDSN != "" {
		var err error
		pg, err = postgres.New(ctx, *postgresDSN, *secretsMasterKey)
		if err != nil {
			logger.Error("postgres init failed", "err", err)
			os.Exit(1)
		}
		defer pg.Close()
		logger.Info("postgres enabled")
	}
	var templates api.TemplateCatalog
	var auditor api.Auditor
	var auth api.AuthStore
	var secrets api.SecretStore
	var webhooks api.WebhookStore
	if pg != nil {
		templates = pg
		auditor = pg
		auth = pg
		secrets = pg
		webhooks = pg
	}
	if *secretsMasterKey != "" && pg == nil {
		logger.Error("--secrets-master-key requires --postgres-dsn")
		os.Exit(1)
	}
	if *authMode != "none" && *authMode != "apikey" {
		logger.Error("invalid --auth-mode", "mode", *authMode)
		os.Exit(1)
	}
	if *authMode == "apikey" && auth == nil {
		logger.Error("--auth-mode=apikey requires --postgres-dsn")
		os.Exit(1)
	}
	if *bootstrapAdminKey != "" {
		if pg == nil {
			logger.Error("--bootstrap-admin-key requires --postgres-dsn")
			os.Exit(1)
		}
		if err := pg.EnsureAPIKey(ctx, "default", "bootstrap-admin", []string{"admin", "sandbox"}, *bootstrapAdminKey); err != nil {
			logger.Error("bootstrap admin key failed", "err", err)
			os.Exit(1)
		}
		logger.Info("bootstrap admin key ensured")
	}

	clients := nodeclient.NewPool()
	defer clients.Close()

	go registry.Run(ctx, time.Second)

	metricsServer := metrics.New(st, registry)

	var emitter events.Emitter = events.Noop{}
	if pg != nil {
		dispatcher := webhook.NewDispatcher(pg, 4, metricsServer)
		dispatcher.Start(ctx)
		defer dispatcher.Stop()
		emitter = dispatcher
	}

	reconciler := reconcile.New(st, registry, reservations, *ingressPort, *reconcileInterval, *reconcileGrace, metricsServer)
	reconciler.SetExitedTTL(*exitedTTL)
	reconciler.SetEventEmitter(emitter)
	go reconciler.Run(ctx)

	grpcServer := grpc.NewServer(grpc.StatsHandler(otelgrpc.NewServerHandler()))
	registryv1.RegisterNodeRegistryServer(grpcServer, registrygrpc.New(registry))
	reflection.Register(grpcServer)

	go func() {
		lis, err := net.Listen("tcp", *grpcAddr)
		if err != nil {
			logger.Error("node registry listen failed", "addr", *grpcAddr, "err", err)
			os.Exit(1)
		}
		logger.Info("node registry listening", "addr", *grpcAddr)
		if err := grpcServer.Serve(lis); err != nil {
			logger.Error("node registry serve failed", "err", err)
		}
	}()

	apiSrv := api.NewServer(st, sched, clients, registry, templates, auditor, reservations, auth, secrets, webhooks, metricsServer, emitter, *authMode, *teamConcurrencyLimit, *ingressPort)
	go apiSrv.RunReaper(ctx, *ttlSweepInterval)

	apiServer := &http.Server{
		Addr:              *httpAddr,
		Handler:           apiSrv.Routes(),
		ReadHeaderTimeout: 5 * time.Second,
	}

	go func() {
		lis, err := net.Listen("tcp", *httpAddr)
		if err != nil {
			logger.Error("http listen failed", "addr", *httpAddr, "err", err)
			os.Exit(1)
		}
		logger.Info("http api listening", "addr", *httpAddr)
		if err := apiServer.Serve(lis); err != nil && err != http.ErrServerClosed {
			logger.Error("http serve failed", "err", err)
		}
	}()

	<-ctx.Done()
	logger.Info("shutting down")

	shutdownCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	_ = apiServer.Shutdown(shutdownCtx)
	grpcServer.GracefulStop()
}
