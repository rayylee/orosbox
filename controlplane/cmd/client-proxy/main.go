package main

import (
	"context"
	"encoding/json"
	"errors"
	"flag"
	"log/slog"
	"net"
	"net/http"
	"net/http/httputil"
	"net/url"
	"os"
	"os/signal"
	"strconv"
	"strings"
	"syscall"
	"time"

	"github.com/redis/go-redis/v9"

	"github.com/orosbox/controlplane/internal/model"
)

var errRoutingNotFound = errors.New("routing not found")

// RoutingStore looks up the routing record for a sandbox ID.
type RoutingStore interface {
	GetRouting(ctx context.Context, sandboxID string) (model.Routing, error)
}

type redisRoutingStore struct {
	client *redis.Client
}

func (r *redisRoutingStore) GetRouting(ctx context.Context, sandboxID string) (model.Routing, error) {
	data, err := r.client.Get(ctx, "sandbox:routing:"+sandboxID).Result()
	if errors.Is(err, redis.Nil) {
		return model.Routing{}, errRoutingNotFound
	}
	if err != nil {
		return model.Routing{}, err
	}
	var routing model.Routing
	if err := json.Unmarshal([]byte(data), &routing); err != nil {
		return model.Routing{}, err
	}
	return routing, nil
}

func newProxy(store RoutingStore, domain string, defaultPort int) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		host := r.Host
		if parsed, _, err := net.SplitHostPort(host); err == nil {
			host = parsed
		}
		if !strings.HasSuffix(host, domain) {
			http.Error(w, "unknown host", http.StatusNotFound)
			return
		}
		sandboxID := strings.TrimSuffix(host, domain)
		if sandboxID == "" {
			http.Error(w, "unknown sandbox", http.StatusNotFound)
			return
		}

		routing, err := store.GetRouting(r.Context(), sandboxID)
		if errors.Is(err, errRoutingNotFound) {
			http.Error(w, "sandbox not found", http.StatusNotFound)
			return
		}
		if err != nil {
			http.Error(w, "routing lookup failed", http.StatusBadGateway)
			return
		}

		port := routing.Port
		if port == 0 {
			port = defaultPort
		}
		target := &url.URL{
			Scheme: "http",
			Host:   net.JoinHostPort(routing.SandboxIP, strconv.Itoa(port)),
		}
		proxy := httputil.NewSingleHostReverseProxy(target)
		proxy.ServeHTTP(w, r)
	})
}

func main() {
	listen := flag.String("listen", ":18081", "HTTP listen address")
	redisAddr := flag.String("redis-addr", "127.0.0.1:6379", "Redis address")
	domain := flag.String("domain", ".sandbox.local", "sandbox Host suffix")
	defaultPort := flag.Int("default-port", 8080, "sandbox ingress port when routing has no port")
	flag.Parse()

	logger := slog.New(slog.NewJSONHandler(os.Stdout, nil))
	slog.SetDefault(logger)

	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()

	client := redis.NewClient(&redis.Options{Addr: *redisAddr})
	if err := client.Ping(ctx).Err(); err != nil {
		logger.Error("redis ping failed", "addr", *redisAddr, "err", err)
		os.Exit(1)
	}
	defer client.Close()

	store := &redisRoutingStore{client: client}
	mux := http.NewServeMux()
	mux.HandleFunc("GET /healthz", func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte("ok"))
	})
	mux.Handle("/", newProxy(store, *domain, *defaultPort))

	server := &http.Server{
		Addr:              *listen,
		Handler:           mux,
		ReadHeaderTimeout: 5 * time.Second,
	}

	go func() {
		listener, err := net.Listen("tcp", *listen)
		if err != nil {
			logger.Error("client-proxy listen failed", "addr", *listen, "err", err)
			os.Exit(1)
		}
		logger.Info(
			"client-proxy listening",
			"addr", *listen,
			"redis", *redisAddr,
			"domain", *domain,
			"default_port", *defaultPort,
		)
		if err := server.Serve(listener); err != nil && err != http.ErrServerClosed {
			logger.Error("client-proxy serve failed", "err", err)
		}
	}()

	<-ctx.Done()
	logger.Info("shutting down")
	shutdownCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	_ = server.Shutdown(shutdownCtx)
	_ = client.Close()
}
