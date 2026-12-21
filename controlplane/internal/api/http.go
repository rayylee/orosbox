package api

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"sort"
	"strings"
	"time"

	"github.com/google/uuid"

	"go.opentelemetry.io/otel/attribute"

	nodev1 "github.com/orosbox/controlplane/gen/node/v1"
	"github.com/orosbox/controlplane/internal/events"
	"github.com/orosbox/controlplane/internal/metrics"
	"github.com/orosbox/controlplane/internal/model"
	"github.com/orosbox/controlplane/internal/nodeclient"
	"github.com/orosbox/controlplane/internal/noderegistry"
	"github.com/orosbox/controlplane/internal/postgres"
	"github.com/orosbox/controlplane/internal/scheduler"
	"github.com/orosbox/controlplane/internal/secrets"
	"github.com/orosbox/controlplane/internal/store"
	"github.com/orosbox/controlplane/internal/tracing"
)

type createRequest struct {
	TemplateID    string            `json:"template_id"`
	CPUMillicores uint32            `json:"cpu_millicores"`
	MemoryMB      uint64            `json:"memory_mb"`
	Env           map[string]string `json:"env"`
	Command       []string          `json:"command"`
	NetworkPolicy *networkPolicy    `json:"network_policy"`
	SecretNames   []string          `json:"secret_names"`
	// TTLSeconds is the sandbox lifetime. Zero means no expiry.
	TTLSeconds uint32 `json:"ttl_seconds"`
}

type networkPolicy struct {
	Allow    []networkRule `json:"allow"`
	AllowAll bool          `json:"allow_all"`
}

type networkRule struct {
	Host string `json:"host"`
	CIDR string `json:"cidr"`
	Port uint32 `json:"port"`
}

type createResponse struct {
	SandboxID string `json:"sandbox_id"`
	NodeID    string `json:"node_id"`
	ProxyURL  string `json:"proxy_url"`
}

type execRequest struct {
	Command   []string `json:"command"`
	TimeoutMS uint32   `json:"timeout_ms"`
}

type execResponse struct {
	ExitCode int32  `json:"exit_code"`
	Stdout   string `json:"stdout"`
	Stderr   string `json:"stderr"`
}

type nodeView struct {
	ID                  string            `json:"id"`
	Address             string            `json:"address"`
	Status              string            `json:"status"`
	CPU                 uint32            `json:"cpu_millicores"`
	MemoryMB            uint64            `json:"memory_mb"`
	AllocatableCPU      uint32            `json:"allocatable_cpu_millicores"`
	AllocatableMemoryMB uint64            `json:"allocatable_memory_mb"`
	SandboxesRunning    uint64            `json:"sandboxes_running"`
	InFlightCreates     uint64            `json:"in_flight_creates"`
	Labels              map[string]string `json:"labels,omitempty"`
	Templates           []string          `json:"templates,omitempty"`
	SandboxIDs          []string          `json:"sandbox_ids"`
}

type TemplateCatalog interface {
	GetTemplate(ctx context.Context, id string) (model.Template, error)
}

type Auditor interface {
	Audit(ctx context.Context, event, sandboxID, nodeID string, detail map[string]any) error
}

type AuthStore interface {
	LookupAPIKey(ctx context.Context, rawKey string) (model.APIKey, error)
	GetTeam(ctx context.Context, teamID string) (model.Team, error)
	CreateTeam(ctx context.Context, team model.Team) error
	CreateAPIKey(ctx context.Context, teamID, name string, scopes []string) (model.APIKey, string, error)
	ListTeams(ctx context.Context) ([]model.Team, error)
}

// WebhookStore manages team-owned lifecycle webhook endpoints.
type WebhookStore interface {
	CreateWebhook(ctx context.Context, teamID, url string) (model.Webhook, error)
	ListWebhooks(ctx context.Context, teamID string) ([]model.Webhook, error)
	DeleteWebhook(ctx context.Context, teamID, id string) error
}

type SecretStore interface {
	CreateSecret(ctx context.Context, teamID, name, plaintext string) (model.Secret, error)
	ListSecrets(ctx context.Context, teamID string) ([]model.Secret, error)
	DeleteSecret(ctx context.Context, teamID, name string) error
	GetSecretValues(ctx context.Context, teamID string, names []string) (map[string]string, error)
}

type contextKey string

const (
	ctxAPIKey contextKey = "api_key"
	ctxTeamID contextKey = "team_id"
)

type Server struct {
	store             store.Store
	scheduler         *scheduler.Scheduler
	clients           *nodeclient.Pool
	registry          *noderegistry.Registry
	templates         TemplateCatalog
	auditor           Auditor
	reservations      store.ReservationStore
	auth              AuthStore
	secrets           SecretStore
	webhooks          WebhookStore
	metrics           *metrics.Metrics
	events            events.Emitter
	authMode          string
	teamLimit         int
	ingressPort       int
	maxCreateAttempts int
	createBackoff     time.Duration
}

func NewServer(
	st store.Store,
	sched *scheduler.Scheduler,
	clients *nodeclient.Pool,
	reg *noderegistry.Registry,
	templates TemplateCatalog,
	auditor Auditor,
	reservations store.ReservationStore,
	auth AuthStore,
	secrets SecretStore,
	webhooks WebhookStore,
	metrics *metrics.Metrics,
	emitter events.Emitter,
	authMode string,
	teamLimit int,
	ingressPort int,
) *Server {
	return &Server{
		store:             st,
		scheduler:         sched,
		clients:           clients,
		registry:          reg,
		templates:         templates,
		auditor:           auditor,
		reservations:      reservations,
		auth:              auth,
		secrets:           secrets,
		webhooks:          webhooks,
		metrics:           metrics,
		events:            emitter,
		authMode:          authMode,
		teamLimit:         teamLimit,
		ingressPort:       ingressPort,
		maxCreateAttempts: 3,
		createBackoff:     100 * time.Millisecond,
	}
}

func (s *Server) Routes() http.Handler {
	mux := http.NewServeMux()
	mux.HandleFunc("GET /healthz", s.handleHealth)
	mux.HandleFunc("POST /v1/sandboxes", s.handleCreate)
	mux.HandleFunc("GET /v1/sandboxes", s.handleListSandboxes)
	mux.HandleFunc("GET /v1/sandboxes/{id}", s.handleGet)
	mux.HandleFunc("DELETE /v1/sandboxes/{id}", s.handleDelete)
	mux.HandleFunc("POST /v1/sandboxes/{id}/exec", s.handleExec)
	mux.HandleFunc("POST /v1/sandboxes/{id}/pause", s.handlePause)
	mux.HandleFunc("POST /v1/sandboxes/{id}/resume", s.handleResume)
	mux.HandleFunc("POST /v1/sandboxes/{id}/files/read", s.handleReadFile)
	mux.HandleFunc("POST /v1/sandboxes/{id}/files/write", s.handleWriteFile)
	mux.HandleFunc("POST /v1/sandboxes/{id}/files/list", s.handleListFiles)
	mux.HandleFunc("POST /v1/sandboxes/{id}/files/delete", s.handleDeleteFile)
	mux.HandleFunc("POST /v1/sandboxes/{id}/pty", s.handlePtyCreate)
	mux.HandleFunc("POST /v1/sandboxes/{id}/pty/{pty_id}/read", s.handlePtyRead)
	mux.HandleFunc("POST /v1/sandboxes/{id}/pty/{pty_id}/write", s.handlePtyWrite)
	mux.HandleFunc("POST /v1/sandboxes/{id}/pty/{pty_id}/resize", s.handlePtyResize)
	mux.HandleFunc("DELETE /v1/sandboxes/{id}/pty/{pty_id}", s.handlePtyClose)
	mux.HandleFunc("GET /v1/nodes", s.handleNodes)
	mux.HandleFunc("POST /v1/secrets", s.handleCreateSecret)
	mux.HandleFunc("GET /v1/secrets", s.handleListSecrets)
	mux.HandleFunc("DELETE /v1/secrets/{name}", s.handleDeleteSecret)
	mux.HandleFunc("POST /v1/webhooks", s.handleCreateWebhook)
	mux.HandleFunc("GET /v1/webhooks", s.handleListWebhooks)
	mux.HandleFunc("DELETE /v1/webhooks/{id}", s.handleDeleteWebhook)
	mux.HandleFunc("POST /v1/admin/teams", s.handleAdminCreateTeam)
	mux.HandleFunc("GET /v1/admin/teams", s.handleAdminListTeams)
	mux.HandleFunc("POST /v1/admin/api-keys", s.handleAdminCreateAPIKey)
	if s.metrics != nil {
		mux.Handle("GET /metrics", s.metrics.Handler())
	}

	var handler http.Handler = mux
	handler = tracing.HTTPMiddleware(func(r *http.Request) string {
		return metrics.RouteLabel(r.URL.Path)
	})(handler)
	if s.metrics != nil {
		handler = s.metrics.Instrument(handler)
	}
	return s.withAuth(handler)
}

func (s *Server) withAuth(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if s.authMode != "apikey" || r.URL.Path == "/healthz" || r.URL.Path == "/metrics" {
			next.ServeHTTP(w, r)
			return
		}
		if s.auth == nil {
			writeError(w, http.StatusNotImplemented, "auth store not configured")
			return
		}

		raw := strings.TrimSpace(r.Header.Get("X-API-Key"))
		if raw == "" {
			writeError(w, http.StatusUnauthorized, "missing API key")
			return
		}
		apiKey, err := s.auth.LookupAPIKey(r.Context(), raw)
		if err != nil {
			if errors.Is(err, postgres.ErrNotFound) {
				writeError(w, http.StatusUnauthorized, "invalid API key")
				return
			}
			writeError(w, http.StatusBadGateway, err.Error())
			return
		}
		if strings.HasPrefix(r.URL.Path, "/v1/admin/") && !hasScope(apiKey.Scopes, "admin") {
			writeError(w, http.StatusForbidden, "admin scope required")
			return
		}

		ctx := context.WithValue(r.Context(), ctxAPIKey, apiKey.ID)
		ctx = context.WithValue(ctx, ctxTeamID, apiKey.TeamID)
		next.ServeHTTP(w, r.WithContext(ctx))
	})
}

func hasScope(scopes []string, want string) bool {
	for _, scope := range scopes {
		if scope == want {
			return true
		}
	}
	return false
}

func (s *Server) authorize(w http.ResponseWriter, r *http.Request, sandbox model.Sandbox) bool {
	if s.authMode != "apikey" {
		return true
	}
	teamID, _ := r.Context().Value(ctxTeamID).(string)
	if teamID == "" || sandbox.TeamID != teamID {
		writeError(w, http.StatusForbidden, "sandbox belongs to another team")
		return false
	}
	return true
}

func (s *Server) teamForRequest(w http.ResponseWriter, r *http.Request) (string, bool) {
	teamID := sanitizeTeamID(r.Header.Get("X-Team-ID"))
	if s.authMode == "apikey" {
		teamID, _ = r.Context().Value(ctxTeamID).(string)
		if teamID == "" {
			writeError(w, http.StatusUnauthorized, "missing team")
			return "", false
		}
	}
	return teamID, true
}

func (s *Server) handleHealth(w http.ResponseWriter, _ *http.Request) {
	writeJSON(w, http.StatusOK, map[string]string{"status": "ok"})
}

func (s *Server) handleCreate(w http.ResponseWriter, r *http.Request) {
	var req createRequest
	if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
		writeError(w, http.StatusBadRequest, "invalid JSON body")
		return
	}
	if req.CPUMillicores == 0 {
		req.CPUMillicores = 1000
	}
	if req.MemoryMB == 0 {
		req.MemoryMB = 512
	}
	if req.TemplateID == "" {
		writeError(w, http.StatusBadRequest, "template_id is required")
		return
	}
	if s.templates != nil {
		if _, err := s.templates.GetTemplate(r.Context(), req.TemplateID); err != nil {
			if errors.Is(err, postgres.ErrNotFound) {
				writeError(w, http.StatusBadRequest, "template not found")
				return
			}
			writeError(w, http.StatusBadGateway, err.Error())
			return
		}
	}

	teamID, ok := s.teamForRequest(w, r)
	if !ok {
		return
	}
	tracing.SetAttributes(r.Context(),
		attribute.String("team.id", teamID),
		attribute.String("sandbox.template_id", req.TemplateID),
	)
	teamLimit := s.teamLimit
	cpuLimit := uint32(0)
	memoryLimit := uint64(0)
	if s.auth != nil {
		team, err := s.auth.GetTeam(r.Context(), teamID)
		if err == nil {
			teamLimit = team.ConcurrencyLimit
			cpuLimit = uint32(team.CPUMillicoresLimit)
			memoryLimit = uint64(team.MemoryMBLimit)
		} else if !errors.Is(err, postgres.ErrNotFound) {
			writeError(w, http.StatusBadGateway, err.Error())
			return
		} else if s.authMode == "apikey" {
			writeError(w, http.StatusForbidden, "team not found")
			return
		}
	}
	if len(req.SecretNames) > 0 {
		if s.secrets == nil {
			writeError(w, http.StatusNotImplemented, "secrets are disabled")
			return
		}
		names := dedupeStrings(req.SecretNames)
		for _, name := range names {
			if !validSecretName(name) {
				writeError(w, http.StatusBadRequest, "invalid secret name")
				return
			}
		}
		values, err := s.secrets.GetSecretValues(r.Context(), teamID, names)
		if err != nil {
			if errors.Is(err, postgres.ErrNotFound) {
				writeError(w, http.StatusBadRequest, "secret not found")
				return
			}
			if errors.Is(err, secrets.ErrDisabled) {
				writeError(w, http.StatusNotImplemented, "secrets are disabled")
				return
			}
			writeError(w, http.StatusBadGateway, err.Error())
			return
		}
		if req.Env == nil {
			req.Env = make(map[string]string, len(values))
		}
		for name, value := range values {
			req.Env[name] = value
		}
		req.SecretNames = names
	}

	idempotencyKey := strings.TrimSpace(r.Header.Get("Idempotency-Key"))
	if idempotencyKey != "" && !validIdempotencyKey(idempotencyKey) {
		writeError(w, http.StatusBadRequest, "invalid Idempotency-Key")
		return
	}

	var expiresAt *time.Time
	if req.TTLSeconds > 0 {
		deadline := time.Now().Add(time.Duration(req.TTLSeconds) * time.Second).UTC()
		expiresAt = &deadline
	}

	sandboxID := uuid.NewString()
	dropIdempotencyKey := func() {
		if idempotencyKey != "" {
			_ = s.reservations.DeleteIdempotency(context.Background(), teamID, idempotencyKey)
		}
	}
	if idempotencyKey != "" {
		existing, err := s.reservations.GetIdempotency(r.Context(), teamID, idempotencyKey)
		switch {
		case err == nil && existing != "":
			// A previous request may still be creating the sandbox. If it is
			// already visible, replay it; otherwise join the reservation.
			if sbx, storeErr := s.store.Get(r.Context(), existing); storeErr == nil {
				writeJSON(w, http.StatusOK, createResponse{
					SandboxID: sbx.ID,
					NodeID:    sbx.NodeID,
					ProxyURL:  sbx.ProxyURL,
				})
				return
			} else if !errors.Is(storeErr, store.ErrNotFound) {
				writeError(w, http.StatusBadGateway, storeErr.Error())
				return
			}
			sandboxID = existing
		case err != nil && !errors.Is(err, store.ErrNotFound):
			writeError(w, http.StatusBadGateway, err.Error())
			return
		default:
			winner, err := s.reservations.SetIdempotency(r.Context(), teamID, idempotencyKey, sandboxID)
			if err != nil {
				writeError(w, http.StatusBadGateway, err.Error())
				return
			}
			sandboxID = winner
		}
	}

	result, existingResult, err := s.reservations.Reserve(
		r.Context(),
		teamID,
		sandboxID,
		store.Resources{CPUMillicores: req.CPUMillicores, MemoryMB: req.MemoryMB},
		store.Quota{Concurrency: teamLimit, CPUMillicores: cpuLimit, MemoryMB: memoryLimit},
	)
	if err != nil {
		dropIdempotencyKey()
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	switch result {
	case store.ReservationQuota:
		if s.metrics != nil {
			s.metrics.QuotaExceeded.Inc()
		}
		dropIdempotencyKey()
		writeError(w, http.StatusTooManyRequests, "team quota exceeded")
		return
	case store.ReservationWait:
		winner, err := s.reservations.WaitForStart(r.Context(), teamID, sandboxID)
		if err != nil {
			dropIdempotencyKey()
			writeError(w, http.StatusConflict, err.Error())
			return
		}
		s.writeExisting(w, r, winner)
		return
	case store.ReservationDone:
		winner, err := store.ParseReservationResult(existingResult)
		if err != nil {
			dropIdempotencyKey()
			writeError(w, http.StatusConflict, err.Error())
			return
		}
		s.writeExisting(w, r, winner)
		return
	}

	fail := func(message string) {
		ctx := context.Background()
		_ = s.reservations.FinishStart(ctx, teamID, sandboxID, "err:"+message, false, store.Resources{
			CPUMillicores: req.CPUMillicores,
			MemoryMB:      req.MemoryMB,
		})
		dropIdempotencyKey()
	}

	var policyProto *nodev1.NetworkPolicy
	if req.NetworkPolicy != nil {
		rules := make([]*nodev1.NetworkRule, 0, len(req.NetworkPolicy.Allow))
		for _, rule := range req.NetworkPolicy.Allow {
			rules = append(rules, &nodev1.NetworkRule{
				Host: rule.Host,
				Cidr: rule.CIDR,
				Port: rule.Port,
			})
		}
		policyProto = &nodev1.NetworkPolicy{
			Allow:    rules,
			AllowAll: req.NetworkPolicy.AllowAll,
		}
	}

	var lastErr error
	for attempt := 0; attempt < s.maxCreateAttempts; attempt++ {
		node, release, err := s.scheduler.Place(r.Context(), scheduler.Request{
			CPUMillicores: req.CPUMillicores,
			MemoryMB:      req.MemoryMB,
			TemplateID:    req.TemplateID,
		})
		if err != nil {
			if s.metrics != nil {
				s.metrics.PlacementFailures.WithLabelValues("no_capacity").Inc()
			}
			fail("no capacity")
			writeError(w, http.StatusServiceUnavailable, "no capacity")
			return
		}

		snap := node.Snapshot()
		client, err := s.clients.Get(snap.Address)
		if err != nil {
			release()
			lastErr = err
			if !sleepCtx(r.Context(), s.createBackoff) {
				fail("request cancelled")
				writeError(w, http.StatusRequestTimeout, "request cancelled")
				return
			}
			continue
		}

		resp, err := client.CreateSandbox(r.Context(), &nodev1.CreateSandboxRequest{
			SandboxId:     sandboxID,
			TemplateId:    req.TemplateID,
			CpuMillicores: req.CPUMillicores,
			MemoryMb:      req.MemoryMB,
			Env:           req.Env,
			Command:       req.Command,
			NetworkPolicy: policyProto,
		})
		// The in-flight reservation covers the create RPC only. The node's
		// next heartbeat carries the actual allocation.
		release()

		if err == nil && resp.GetOk() {
			tracing.SetAttributes(r.Context(), attribute.String("sandbox.id", sandboxID))
			sandbox := model.Sandbox{
				ID:            sandboxID,
				TeamID:        teamID,
				TemplateID:    req.TemplateID,
				NodeID:        snap.ID,
				SandboxIP:     resp.GetSandboxIp(),
				ProxyURL:      resp.GetProxyUrl(),
				CPUMillicores: req.CPUMillicores,
				MemoryMB:      req.MemoryMB,
				Status:        model.SandboxRunning,
				ExpiresAt:     expiresAt,
				CreatedAt:     time.Now().UTC(),
			}
			routing := model.Routing{
				SandboxID:   sandboxID,
				NodeID:      snap.ID,
				NodeAddress: snap.Address,
				SandboxIP:   resp.GetSandboxIp(),
				Port:        s.ingressPort,
			}
			if err := s.store.Add(r.Context(), sandbox); err != nil {
				s.cleanupCreated(client, sandboxID)
				fail("store sandbox failed")
				writeError(w, http.StatusBadGateway, "store sandbox failed")
				return
			}
			if err := s.store.SetRouting(r.Context(), routing); err != nil {
				s.cleanupCreated(client, sandboxID)
				fail("store routing failed")
				writeError(w, http.StatusBadGateway, "store routing failed")
				return
			}
			_ = s.reservations.FinishStart(context.Background(), teamID, sandboxID, "ok:"+sandboxID, true, store.Resources{
				CPUMillicores: req.CPUMillicores,
				MemoryMB:      req.MemoryMB,
			})
			s.emit(events.Event{
				Type:      events.TypeSandboxCreated,
				TeamID:    teamID,
				SandboxID: sandboxID,
				NodeID:    snap.ID,
				Template:  req.TemplateID,
				Status:    string(model.SandboxRunning),
				Timestamp: time.Now().UTC(),
			})
			if s.auditor != nil {
				apiKeyID, _ := r.Context().Value(ctxAPIKey).(string)
				_ = s.auditor.Audit(r.Context(), "create", sandboxID, snap.ID, map[string]any{
					"team_id":        teamID,
					"api_key_id":     apiKeyID,
					"template_id":    req.TemplateID,
					"cpu_millicores": req.CPUMillicores,
					"memory_mb":      req.MemoryMB,
					"proxy_url":      resp.GetProxyUrl(),
					"secret_names":   req.SecretNames,
				})
			}
			writeJSON(w, http.StatusCreated, createResponse{
				SandboxID: sandboxID,
				NodeID:    snap.ID,
				ProxyURL:  resp.GetProxyUrl(),
			})
			return
		}

		if err != nil {
			lastErr = err
		} else {
			lastErr = errors.New(resp.GetError())
		}
		if s.metrics != nil {
			s.metrics.PlacementFailures.WithLabelValues("create_error").Inc()
		}
		if !sleepCtx(r.Context(), s.createBackoff) {
			fail("request cancelled")
			writeError(w, http.StatusRequestTimeout, "request cancelled")
			return
		}
	}

	message := fmt.Sprintf("create failed: %v", lastErr)
	fail(message)
	writeError(w, http.StatusBadGateway, message)
}

func (s *Server) writeExisting(w http.ResponseWriter, r *http.Request, sandboxID string) {
	sbx, err := s.store.Get(r.Context(), sandboxID)
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			writeError(w, http.StatusNotFound, "sandbox not found")
			return
		}
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	writeJSON(w, http.StatusOK, createResponse{
		SandboxID: sbx.ID,
		NodeID:    sbx.NodeID,
		ProxyURL:  sbx.ProxyURL,
	})
}

func sanitizeTeamID(value string) string {
	value = strings.TrimSpace(value)
	if value == "" || len(value) > 64 {
		return "default"
	}
	for _, ch := range value {
		if !(ch == '-' || ch == '_' || ch == '.' ||
			(ch >= '0' && ch <= '9') ||
			(ch >= 'a' && ch <= 'z') ||
			(ch >= 'A' && ch <= 'Z')) {
			return "default"
		}
	}
	return value
}

func validIdempotencyKey(value string) bool {
	if value == "" || len(value) > 128 {
		return false
	}
	for _, ch := range value {
		if !(ch == '-' || ch == '_' || ch == '.' ||
			(ch >= '0' && ch <= '9') ||
			(ch >= 'a' && ch <= 'z') ||
			(ch >= 'A' && ch <= 'Z')) {
			return false
		}
	}
	return true
}

func (s *Server) handleGet(w http.ResponseWriter, r *http.Request) {
	sbx, err := s.store.Get(r.Context(), r.PathValue("id"))
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			writeError(w, http.StatusNotFound, "sandbox not found")
			return
		}
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	if !s.authorize(w, r, sbx) {
		return
	}
	writeJSON(w, http.StatusOK, sbx)
}

func (s *Server) handleExec(w http.ResponseWriter, r *http.Request) {
	sbx, err := s.store.Get(r.Context(), r.PathValue("id"))
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			writeError(w, http.StatusNotFound, "sandbox not found")
			return
		}
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	if !s.authorize(w, r, sbx) {
		return
	}

	var req execRequest
	if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
		writeError(w, http.StatusBadRequest, "invalid JSON body")
		return
	}
	if len(req.Command) == 0 {
		writeError(w, http.StatusBadRequest, "command is required")
		return
	}

	node, ok := s.registry.Get(sbx.NodeID)
	if !ok {
		writeError(w, http.StatusBadGateway, "sandbox node is not registered")
		return
	}
	snap := node.Snapshot()
	client, err := s.clients.Get(snap.Address)
	if err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}

	resp, err := client.Exec(r.Context(), &nodev1.ExecRequest{
		SandboxId: sbx.ID,
		Command:   req.Command,
		TimeoutMs: req.TimeoutMS,
	})
	if err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	if resp.GetError() != "" {
		writeError(w, http.StatusBadGateway, resp.GetError())
		return
	}

	writeJSON(w, http.StatusOK, execResponse{
		ExitCode: resp.GetExitCode(),
		Stdout:   resp.GetStdout(),
		Stderr:   resp.GetStderr(),
	})
}

func (s *Server) handleListSandboxes(w http.ResponseWriter, r *http.Request) {
	teamID, ok := s.teamForRequest(w, r)
	if !ok {
		return
	}
	sandboxes, err := s.store.List(r.Context())
	if err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	out := make([]model.Sandbox, 0, len(sandboxes))
	for _, sbx := range sandboxes {
		if teamID != "" && sbx.TeamID != teamID {
			continue
		}
		out = append(out, sbx)
	}
	sort.Slice(out, func(i, j int) bool {
		return out[i].CreatedAt.After(out[j].CreatedAt)
	})
	writeJSON(w, http.StatusOK, out)
}

// deleteSandbox tears down the node-side sandbox, the running-state records,
// and the team quota. It is shared by the delete endpoint and the TTL reaper.
func (s *Server) deleteSandbox(ctx context.Context, sbx model.Sandbox, eventType, apiKeyID string) error {
	if node, ok := s.registry.Get(sbx.NodeID); ok {
		snap := node.Snapshot()
		if client, err := s.clients.Get(snap.Address); err == nil {
			_, _ = client.DeleteSandbox(ctx, &nodev1.DeleteSandboxRequest{SandboxId: sbx.ID})
		}
	}
	if err := s.store.Delete(ctx, sbx.ID); err != nil {
		return err
	}
	if err := s.store.DeleteRouting(ctx, sbx.ID); err != nil {
		return err
	}
	if s.reservations != nil && sbx.TeamID != "" {
		if err := s.reservations.DeleteSandbox(ctx, sbx.TeamID, sbx.ID); err != nil {
			return err
		}
	}
	if eventType != "" {
		s.emit(events.Event{
			Type:      eventType,
			TeamID:    sbx.TeamID,
			SandboxID: sbx.ID,
			NodeID:    sbx.NodeID,
			Template:  sbx.TemplateID,
			Status:    string(sbx.Status),
			ExitCode:  sbx.ExitCode,
			Timestamp: time.Now().UTC(),
		})
	}
	if s.auditor != nil {
		auditEvent := "delete"
		if eventType == events.TypeSandboxExpired {
			auditEvent = "expire"
		}
		_ = s.auditor.Audit(ctx, auditEvent, sbx.ID, sbx.NodeID, map[string]any{
			"team_id":    sbx.TeamID,
			"api_key_id": apiKeyID,
		})
	}
	return nil
}

func (s *Server) emit(event events.Event) {
	if s.events != nil {
		s.events.Emit(context.Background(), event)
	}
}

func (s *Server) handleDelete(w http.ResponseWriter, r *http.Request) {
	sbx, err := s.store.Get(r.Context(), r.PathValue("id"))
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			writeError(w, http.StatusNotFound, "sandbox not found")
			return
		}
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	if !s.authorize(w, r, sbx) {
		return
	}
	tracing.SetAttributes(r.Context(),
		attribute.String("sandbox.id", sbx.ID),
		attribute.String("team.id", sbx.TeamID),
	)

	apiKeyID, _ := r.Context().Value(ctxAPIKey).(string)
	if err := s.deleteSandbox(r.Context(), sbx, events.TypeSandboxDeleted, apiKeyID); err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	w.WriteHeader(http.StatusNoContent)
}

func (s *Server) handlePause(w http.ResponseWriter, r *http.Request) {
	s.changeStatus(w, r, model.SandboxPaused, "pause", func(ctx context.Context, client *nodeclient.Client, sandboxID string) error {
		resp, err := client.PauseSandbox(ctx, &nodev1.PauseSandboxRequest{SandboxId: sandboxID})
		if err != nil {
			return err
		}
		if !resp.GetOk() {
			return errors.New(resp.GetError())
		}
		return nil
	})
}

func (s *Server) handleResume(w http.ResponseWriter, r *http.Request) {
	s.changeStatus(w, r, model.SandboxRunning, "resume", func(ctx context.Context, client *nodeclient.Client, sandboxID string) error {
		resp, err := client.ResumeSandbox(ctx, &nodev1.ResumeSandboxRequest{SandboxId: sandboxID})
		if err != nil {
			return err
		}
		if !resp.GetOk() {
			return errors.New(resp.GetError())
		}
		return nil
	})
}

func (s *Server) changeStatus(
	w http.ResponseWriter,
	r *http.Request,
	status model.SandboxStatus,
	event string,
	call func(context.Context, *nodeclient.Client, string) error,
) {
	sbx, err := s.store.Get(r.Context(), r.PathValue("id"))
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			writeError(w, http.StatusNotFound, "sandbox not found")
			return
		}
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	if !s.authorize(w, r, sbx) {
		return
	}
	if sbx.Status == status {
		writeJSON(w, http.StatusOK, sbx)
		return
	}

	node, ok := s.registry.Get(sbx.NodeID)
	if !ok {
		writeError(w, http.StatusBadGateway, "sandbox node is not registered")
		return
	}
	snap := node.Snapshot()
	client, err := s.clients.Get(snap.Address)
	if err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	if err := call(r.Context(), client, sbx.ID); err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	if err := s.store.UpdateStatus(r.Context(), sbx.ID, status); err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	sbx.Status = status
	if s.auditor != nil {
		apiKeyID, _ := r.Context().Value(ctxAPIKey).(string)
		_ = s.auditor.Audit(r.Context(), event, sbx.ID, sbx.NodeID, map[string]any{
			"team_id":    sbx.TeamID,
			"api_key_id": apiKeyID,
		})
	}
	writeJSON(w, http.StatusOK, sbx)
}

func (s *Server) cleanupCreated(client *nodeclient.Client, sandboxID string) {
	_, _ = client.DeleteSandbox(context.Background(), &nodev1.DeleteSandboxRequest{SandboxId: sandboxID})
	_ = s.store.Delete(context.Background(), sandboxID)
	_ = s.store.DeleteRouting(context.Background(), sandboxID)
}

func (s *Server) handleNodes(w http.ResponseWriter, _ *http.Request) {
	infos := s.registry.ListInfo()
	out := make([]nodeView, 0, len(infos))
	for _, info := range infos {
		templates := make([]string, 0, len(info.Templates))
		for id := range info.Templates {
			templates = append(templates, id)
		}
		sandboxIDs := make([]string, 0, len(info.SandboxIDs))
		for id := range info.SandboxIDs {
			sandboxIDs = append(sandboxIDs, id)
		}
		sort.Strings(sandboxIDs)
		out = append(out, nodeView{
			ID:                  info.ID,
			Address:             info.Address,
			Status:              string(info.Status),
			CPU:                 info.Capacity.CPUMillicores,
			MemoryMB:            info.Capacity.MemoryMB,
			AllocatableCPU:      info.Allocatable.CPUMillicores,
			AllocatableMemoryMB: info.Allocatable.MemoryMB,
			SandboxesRunning:    info.SandboxesRunning,
			InFlightCreates:     uint64(info.InFlightSandboxes),
			Labels:              info.Labels,
			Templates:           templates,
			SandboxIDs:          sandboxIDs,
		})
	}
	writeJSON(w, http.StatusOK, out)
}

type adminTeamRequest struct {
	ID                 string `json:"id"`
	Name               string `json:"name"`
	ConcurrencyLimit   int    `json:"concurrency_limit"`
	CPUMillicoresLimit int    `json:"cpu_millicores_limit"`
	MemoryMBLimit      int64  `json:"memory_mb_limit"`
}

type adminAPIKeyRequest struct {
	TeamID string   `json:"team_id"`
	Name   string   `json:"name"`
	Scopes []string `json:"scopes"`
}

type adminAPIKeyResponse struct {
	ID     string   `json:"id"`
	TeamID string   `json:"team_id"`
	Name   string   `json:"name"`
	Scopes []string `json:"scopes"`
	Key    string   `json:"key"`
}

func (s *Server) handleAdminCreateTeam(w http.ResponseWriter, r *http.Request) {
	if s.auth == nil {
		writeError(w, http.StatusNotImplemented, "auth store not configured")
		return
	}
	var req adminTeamRequest
	if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
		writeError(w, http.StatusBadRequest, "invalid JSON body")
		return
	}
	req.ID = strings.TrimSpace(req.ID)
	if !validTeamID(req.ID) {
		writeError(w, http.StatusBadRequest, "invalid team id")
		return
	}
	if req.ConcurrencyLimit < 0 || req.CPUMillicoresLimit < 0 || req.MemoryMBLimit < 0 {
		writeError(w, http.StatusBadRequest, "limits must be >= 0")
		return
	}
	if req.Name == "" {
		req.Name = req.ID
	}
	team := model.Team{
		ID:                 req.ID,
		Name:               req.Name,
		ConcurrencyLimit:   req.ConcurrencyLimit,
		CPUMillicoresLimit: req.CPUMillicoresLimit,
		MemoryMBLimit:      req.MemoryMBLimit,
	}
	if err := s.auth.CreateTeam(r.Context(), team); err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	writeJSON(w, http.StatusCreated, team)
}

func (s *Server) handleAdminListTeams(w http.ResponseWriter, r *http.Request) {
	if s.auth == nil {
		writeError(w, http.StatusNotImplemented, "auth store not configured")
		return
	}
	teams, err := s.auth.ListTeams(r.Context())
	if err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	writeJSON(w, http.StatusOK, teams)
}

func (s *Server) handleAdminCreateAPIKey(w http.ResponseWriter, r *http.Request) {
	if s.auth == nil {
		writeError(w, http.StatusNotImplemented, "auth store not configured")
		return
	}
	var req adminAPIKeyRequest
	if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
		writeError(w, http.StatusBadRequest, "invalid JSON body")
		return
	}
	req.TeamID = strings.TrimSpace(req.TeamID)
	if !validTeamID(req.TeamID) {
		writeError(w, http.StatusBadRequest, "invalid team id")
		return
	}
	if len(req.Scopes) == 0 {
		req.Scopes = []string{"sandbox"}
	}
	for _, scope := range req.Scopes {
		if scope != "sandbox" && scope != "admin" {
			writeError(w, http.StatusBadRequest, "invalid scope: "+scope)
			return
		}
	}
	apiKey, raw, err := s.auth.CreateAPIKey(r.Context(), req.TeamID, req.Name, req.Scopes)
	if err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	writeJSON(w, http.StatusCreated, adminAPIKeyResponse{
		ID:     apiKey.ID,
		TeamID: apiKey.TeamID,
		Name:   apiKey.Name,
		Scopes: apiKey.Scopes,
		Key:    raw,
	})
}

func validTeamID(value string) bool {
	if value == "" || len(value) > 64 {
		return false
	}
	for _, ch := range value {
		if !(ch == '-' || ch == '_' || ch == '.' ||
			(ch >= '0' && ch <= '9') ||
			(ch >= 'a' && ch <= 'z') ||
			(ch >= 'A' && ch <= 'Z')) {
			return false
		}
	}
	return true
}

type secretRequest struct {
	Name  string `json:"name"`
	Value string `json:"value"`
}

type secretResponse struct {
	ID        string    `json:"id"`
	TeamID    string    `json:"team_id"`
	Name      string    `json:"name"`
	CreatedAt time.Time `json:"created_at"`
}

func secretToResponse(secret model.Secret) secretResponse {
	return secretResponse{
		ID:        secret.ID,
		TeamID:    secret.TeamID,
		Name:      secret.Name,
		CreatedAt: secret.CreatedAt,
	}
}

func (s *Server) handleCreateSecret(w http.ResponseWriter, r *http.Request) {
	teamID, ok := s.teamForRequest(w, r)
	if !ok {
		return
	}
	if s.secrets == nil {
		writeError(w, http.StatusNotImplemented, "secrets are disabled")
		return
	}
	var req secretRequest
	if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
		writeError(w, http.StatusBadRequest, "invalid JSON body")
		return
	}
	req.Name = strings.TrimSpace(req.Name)
	if !validSecretName(req.Name) {
		writeError(w, http.StatusBadRequest, "invalid secret name")
		return
	}
	if req.Value == "" {
		writeError(w, http.StatusBadRequest, "secret value is required")
		return
	}
	secret, err := s.secrets.CreateSecret(r.Context(), teamID, req.Name, req.Value)
	if err != nil {
		if errors.Is(err, secrets.ErrDisabled) {
			writeError(w, http.StatusNotImplemented, "secrets are disabled")
			return
		}
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	writeJSON(w, http.StatusCreated, secretToResponse(secret))
}

func (s *Server) handleListSecrets(w http.ResponseWriter, r *http.Request) {
	teamID, ok := s.teamForRequest(w, r)
	if !ok {
		return
	}
	if s.secrets == nil {
		writeError(w, http.StatusNotImplemented, "secrets are disabled")
		return
	}
	secretsList, err := s.secrets.ListSecrets(r.Context(), teamID)
	if err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	out := make([]secretResponse, 0, len(secretsList))
	for _, secret := range secretsList {
		out = append(out, secretToResponse(secret))
	}
	writeJSON(w, http.StatusOK, out)
}

func (s *Server) handleDeleteSecret(w http.ResponseWriter, r *http.Request) {
	teamID, ok := s.teamForRequest(w, r)
	if !ok {
		return
	}
	if s.secrets == nil {
		writeError(w, http.StatusNotImplemented, "secrets are disabled")
		return
	}
	name := strings.TrimSpace(r.PathValue("name"))
	if !validSecretName(name) {
		writeError(w, http.StatusBadRequest, "invalid secret name")
		return
	}
	if err := s.secrets.DeleteSecret(r.Context(), teamID, name); err != nil {
		if errors.Is(err, postgres.ErrNotFound) {
			writeError(w, http.StatusNotFound, "secret not found")
			return
		}
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	w.WriteHeader(http.StatusNoContent)
}

func validSecretName(value string) bool {
	if value == "" || len(value) > 128 {
		return false
	}
	for _, ch := range value {
		if !(ch == '-' || ch == '_' || ch == '.' ||
			(ch >= '0' && ch <= '9') ||
			(ch >= 'a' && ch <= 'z') ||
			(ch >= 'A' && ch <= 'Z')) {
			return false
		}
	}
	return true
}

func dedupeStrings(values []string) []string {
	seen := make(map[string]struct{}, len(values))
	out := make([]string, 0, len(values))
	for _, value := range values {
		if _, ok := seen[value]; ok {
			continue
		}
		seen[value] = struct{}{}
		out = append(out, value)
	}
	return out
}

type readFileRequest struct {
	Path string `json:"path"`
}

type readFileResponse struct {
	Content []byte `json:"content"`
}

type writeFileRequest struct {
	Path    string `json:"path"`
	Content []byte `json:"content"`
	Mode    uint32 `json:"mode"`
}

type listFilesRequest struct {
	Path      string `json:"path"`
	Recursive bool   `json:"recursive"`
}

type fileEntryResponse struct {
	Path  string `json:"path"`
	IsDir bool   `json:"is_dir"`
	Size  uint64 `json:"size"`
}

type listFilesResponse struct {
	Entries []fileEntryResponse `json:"entries"`
}

type deleteFileRequest struct {
	Path      string `json:"path"`
	Recursive bool   `json:"recursive"`
}

func (s *Server) fileSandbox(w http.ResponseWriter, r *http.Request) (model.Sandbox, *nodeclient.Client, bool) {
	sbx, err := s.store.Get(r.Context(), r.PathValue("id"))
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			writeError(w, http.StatusNotFound, "sandbox not found")
			return model.Sandbox{}, nil, false
		}
		writeError(w, http.StatusBadGateway, err.Error())
		return model.Sandbox{}, nil, false
	}
	if !s.authorize(w, r, sbx) {
		return model.Sandbox{}, nil, false
	}
	tracing.SetAttributes(r.Context(),
		attribute.String("sandbox.id", sbx.ID),
		attribute.String("team.id", sbx.TeamID),
	)
	node, ok := s.registry.Get(sbx.NodeID)
	if !ok {
		writeError(w, http.StatusBadGateway, "sandbox node is not registered")
		return model.Sandbox{}, nil, false
	}
	snap := node.Snapshot()
	client, err := s.clients.Get(snap.Address)
	if err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return model.Sandbox{}, nil, false
	}
	return sbx, client, true
}

func writeFileError(w http.ResponseWriter, err error) {
	message := err.Error()
	lower := strings.ToLower(message)
	switch {
	case strings.Contains(lower, "no such file"):
		writeError(w, http.StatusNotFound, message)
	case strings.Contains(lower, "path traversal"),
		strings.Contains(lower, "absolute"),
		strings.Contains(lower, "invalid path"),
		strings.Contains(lower, "unsupported characters"):
		writeError(w, http.StatusBadRequest, message)
	default:
		writeError(w, http.StatusBadGateway, message)
	}
}

func (s *Server) auditFile(r *http.Request, event string, sbx model.Sandbox, path string) {
	if s.auditor == nil {
		return
	}
	apiKeyID, _ := r.Context().Value(ctxAPIKey).(string)
	_ = s.auditor.Audit(r.Context(), event, sbx.ID, sbx.NodeID, map[string]any{
		"team_id":    sbx.TeamID,
		"api_key_id": apiKeyID,
		"path":       path,
	})
}

func (s *Server) handleReadFile(w http.ResponseWriter, r *http.Request) {
	sbx, client, ok := s.fileSandbox(w, r)
	if !ok {
		return
	}
	var req readFileRequest
	if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
		writeError(w, http.StatusBadRequest, "invalid JSON body")
		return
	}
	resp, err := client.ReadFile(r.Context(), &nodev1.ReadFileRequest{SandboxId: sbx.ID, Path: req.Path})
	if err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	if !resp.GetOk() {
		writeFileError(w, errors.New(resp.GetError()))
		return
	}
	s.auditFile(r, "file_read", sbx, req.Path)
	writeJSON(w, http.StatusOK, readFileResponse{Content: resp.GetContent()})
}

func (s *Server) handleWriteFile(w http.ResponseWriter, r *http.Request) {
	sbx, client, ok := s.fileSandbox(w, r)
	if !ok {
		return
	}
	var req writeFileRequest
	if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
		writeError(w, http.StatusBadRequest, "invalid JSON body")
		return
	}
	resp, err := client.WriteFile(r.Context(), &nodev1.WriteFileRequest{
		SandboxId: sbx.ID,
		Path:      req.Path,
		Content:   req.Content,
		Mode:      req.Mode,
	})
	if err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	if !resp.GetOk() {
		writeFileError(w, errors.New(resp.GetError()))
		return
	}
	s.auditFile(r, "file_write", sbx, req.Path)
	writeJSON(w, http.StatusOK, map[string]bool{"ok": true})
}

func (s *Server) handleListFiles(w http.ResponseWriter, r *http.Request) {
	sbx, client, ok := s.fileSandbox(w, r)
	if !ok {
		return
	}
	var req listFilesRequest
	if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
		writeError(w, http.StatusBadRequest, "invalid JSON body")
		return
	}
	resp, err := client.ListFiles(r.Context(), &nodev1.ListFilesRequest{
		SandboxId: sbx.ID,
		Path:      req.Path,
		Recursive: req.Recursive,
	})
	if err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	if !resp.GetOk() {
		writeFileError(w, errors.New(resp.GetError()))
		return
	}
	entries := make([]fileEntryResponse, 0, len(resp.GetEntries()))
	for _, entry := range resp.GetEntries() {
		entries = append(entries, fileEntryResponse{
			Path:  entry.GetPath(),
			IsDir: entry.GetIsDir(),
			Size:  entry.GetSize(),
		})
	}
	s.auditFile(r, "file_list", sbx, req.Path)
	writeJSON(w, http.StatusOK, listFilesResponse{Entries: entries})
}

func (s *Server) handleDeleteFile(w http.ResponseWriter, r *http.Request) {
	sbx, client, ok := s.fileSandbox(w, r)
	if !ok {
		return
	}
	var req deleteFileRequest
	if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
		writeError(w, http.StatusBadRequest, "invalid JSON body")
		return
	}
	resp, err := client.DeleteFile(r.Context(), &nodev1.DeleteFileRequest{
		SandboxId: sbx.ID,
		Path:      req.Path,
		Recursive: req.Recursive,
	})
	if err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	if !resp.GetOk() {
		writeFileError(w, errors.New(resp.GetError()))
		return
	}
	s.auditFile(r, "file_delete", sbx, req.Path)
	w.WriteHeader(http.StatusNoContent)
}

type ptyCreateRequest struct {
	Command []string `json:"command"`
	Rows    uint32   `json:"rows"`
	Cols    uint32   `json:"cols"`
}

type ptyCreateResponse struct {
	PtyID     string `json:"pty_id"`
	SandboxID string `json:"sandbox_id"`
}

type ptyReadRequest struct {
	TimeoutMs uint32 `json:"timeout_ms"`
}

type ptyReadResponse struct {
	Data     string `json:"data"`
	Closed   bool   `json:"closed"`
	ExitCode int32  `json:"exit_code"`
}

type ptyWriteRequest struct {
	Data string `json:"data"`
}

type ptyResizeRequest struct {
	Rows uint32 `json:"rows"`
	Cols uint32 `json:"cols"`
}

func writePtyError(w http.ResponseWriter, err error) {
	message := err.Error()
	lower := strings.ToLower(message)
	switch {
	case strings.Contains(lower, "pty not found"), strings.Contains(lower, "does not belong"):
		writeError(w, http.StatusNotFound, message)
	case strings.Contains(lower, "pty_id is required"), strings.Contains(lower, "command"):
		writeError(w, http.StatusBadRequest, message)
	default:
		writeError(w, http.StatusBadGateway, message)
	}
}

func (s *Server) auditPty(r *http.Request, event string, sbx model.Sandbox, ptyID string) {
	if s.auditor == nil {
		return
	}
	apiKeyID, _ := r.Context().Value(ctxAPIKey).(string)
	_ = s.auditor.Audit(r.Context(), event, sbx.ID, sbx.NodeID, map[string]any{
		"team_id":    sbx.TeamID,
		"api_key_id": apiKeyID,
		"pty_id":     ptyID,
	})
}

func (s *Server) handlePtyCreate(w http.ResponseWriter, r *http.Request) {
	sbx, client, ok := s.fileSandbox(w, r)
	if !ok {
		return
	}
	var req ptyCreateRequest
	if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
		writeError(w, http.StatusBadRequest, "invalid JSON body")
		return
	}
	if len(req.Command) == 0 {
		writeError(w, http.StatusBadRequest, "command is required")
		return
	}
	resp, err := client.PtyCreate(r.Context(), &nodev1.PtyCreateRequest{
		SandboxId: sbx.ID,
		Command:   req.Command,
		Rows:      req.Rows,
		Cols:      req.Cols,
	})
	if err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	if !resp.GetOk() {
		writePtyError(w, errors.New(resp.GetError()))
		return
	}
	s.auditPty(r, "pty_create", sbx, resp.GetPtyId())
	writeJSON(w, http.StatusOK, ptyCreateResponse{PtyID: resp.GetPtyId(), SandboxID: sbx.ID})
}

func (s *Server) handlePtyRead(w http.ResponseWriter, r *http.Request) {
	sbx, client, ok := s.fileSandbox(w, r)
	if !ok {
		return
	}
	var req ptyReadRequest
	if err := json.NewDecoder(r.Body).Decode(&req); err != nil && !errors.Is(err, io.EOF) {
		writeError(w, http.StatusBadRequest, "invalid JSON body")
		return
	}
	ptyID := r.PathValue("pty_id")
	if ptyID == "" {
		writeError(w, http.StatusBadRequest, "pty_id is required")
		return
	}
	tracing.SetAttributes(r.Context(), attribute.String("pty.id", ptyID))
	resp, err := client.PtyRead(r.Context(), &nodev1.PtyReadRequest{
		SandboxId: sbx.ID,
		PtyId:     ptyID,
		TimeoutMs: req.TimeoutMs,
	})
	if err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	if !resp.GetOk() {
		writePtyError(w, errors.New(resp.GetError()))
		return
	}
	s.auditPty(r, "pty_read", sbx, ptyID)
	writeJSON(w, http.StatusOK, ptyReadResponse{
		Data:     base64.StdEncoding.EncodeToString(resp.GetData()),
		Closed:   resp.GetClosed(),
		ExitCode: resp.GetExitCode(),
	})
}

func (s *Server) handlePtyWrite(w http.ResponseWriter, r *http.Request) {
	sbx, client, ok := s.fileSandbox(w, r)
	if !ok {
		return
	}
	var req ptyWriteRequest
	if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
		writeError(w, http.StatusBadRequest, "invalid JSON body")
		return
	}
	data, err := base64.StdEncoding.DecodeString(req.Data)
	if err != nil {
		writeError(w, http.StatusBadRequest, "data must be base64")
		return
	}
	ptyID := r.PathValue("pty_id")
	if ptyID == "" {
		writeError(w, http.StatusBadRequest, "pty_id is required")
		return
	}
	tracing.SetAttributes(r.Context(), attribute.String("pty.id", ptyID))
	resp, err := client.PtyWrite(r.Context(), &nodev1.PtyWriteRequest{
		SandboxId: sbx.ID,
		PtyId:     ptyID,
		Data:      data,
	})
	if err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	if !resp.GetOk() {
		writePtyError(w, errors.New(resp.GetError()))
		return
	}
	s.auditPty(r, "pty_write", sbx, ptyID)
	writeJSON(w, http.StatusOK, map[string]bool{"ok": true})
}

func (s *Server) handlePtyResize(w http.ResponseWriter, r *http.Request) {
	sbx, client, ok := s.fileSandbox(w, r)
	if !ok {
		return
	}
	var req ptyResizeRequest
	if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
		writeError(w, http.StatusBadRequest, "invalid JSON body")
		return
	}
	ptyID := r.PathValue("pty_id")
	if ptyID == "" {
		writeError(w, http.StatusBadRequest, "pty_id is required")
		return
	}
	tracing.SetAttributes(r.Context(), attribute.String("pty.id", ptyID))
	resp, err := client.PtyResize(r.Context(), &nodev1.PtyResizeRequest{
		SandboxId: sbx.ID,
		PtyId:     ptyID,
		Rows:      req.Rows,
		Cols:      req.Cols,
	})
	if err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	if !resp.GetOk() {
		writePtyError(w, errors.New(resp.GetError()))
		return
	}
	s.auditPty(r, "pty_resize", sbx, ptyID)
	writeJSON(w, http.StatusOK, map[string]bool{"ok": true})
}

func (s *Server) handlePtyClose(w http.ResponseWriter, r *http.Request) {
	sbx, client, ok := s.fileSandbox(w, r)
	if !ok {
		return
	}
	ptyID := r.PathValue("pty_id")
	if ptyID == "" {
		writeError(w, http.StatusBadRequest, "pty_id is required")
		return
	}
	tracing.SetAttributes(r.Context(), attribute.String("pty.id", ptyID))
	resp, err := client.PtyClose(r.Context(), &nodev1.PtyCloseRequest{
		SandboxId: sbx.ID,
		PtyId:     ptyID,
	})
	if err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	if !resp.GetOk() {
		writePtyError(w, errors.New(resp.GetError()))
		return
	}
	s.auditPty(r, "pty_close", sbx, ptyID)
	w.WriteHeader(http.StatusNoContent)
}

type createWebhookRequest struct {
	URL string `json:"url"`
}

func validWebhookURL(raw string) bool {
	if raw == "" || len(raw) > 2048 {
		return false
	}
	parsed, err := url.Parse(raw)
	if err != nil {
		return false
	}
	return (parsed.Scheme == "http" || parsed.Scheme == "https") && parsed.Host != ""
}

func (s *Server) handleCreateWebhook(w http.ResponseWriter, r *http.Request) {
	teamID, ok := s.teamForRequest(w, r)
	if !ok {
		return
	}
	if s.webhooks == nil {
		writeError(w, http.StatusNotImplemented, "webhooks are disabled")
		return
	}
	var req createWebhookRequest
	if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
		writeError(w, http.StatusBadRequest, "invalid JSON body")
		return
	}
	if !validWebhookURL(req.URL) {
		writeError(w, http.StatusBadRequest, "url must be an http(s) URL")
		return
	}
	webhook, err := s.webhooks.CreateWebhook(r.Context(), teamID, req.URL)
	if err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	writeJSON(w, http.StatusCreated, webhook)
}

func (s *Server) handleListWebhooks(w http.ResponseWriter, r *http.Request) {
	teamID, ok := s.teamForRequest(w, r)
	if !ok {
		return
	}
	if s.webhooks == nil {
		writeError(w, http.StatusNotImplemented, "webhooks are disabled")
		return
	}
	webhooks, err := s.webhooks.ListWebhooks(r.Context(), teamID)
	if err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	writeJSON(w, http.StatusOK, webhooks)
}

func (s *Server) handleDeleteWebhook(w http.ResponseWriter, r *http.Request) {
	teamID, ok := s.teamForRequest(w, r)
	if !ok {
		return
	}
	if s.webhooks == nil {
		writeError(w, http.StatusNotImplemented, "webhooks are disabled")
		return
	}
	if err := s.webhooks.DeleteWebhook(r.Context(), teamID, r.PathValue("id")); err != nil {
		if errors.Is(err, postgres.ErrNotFound) {
			writeError(w, http.StatusNotFound, "webhook not found")
			return
		}
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	w.WriteHeader(http.StatusNoContent)
}

func writeJSON(w http.ResponseWriter, status int, value any) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(value)
}

func writeError(w http.ResponseWriter, status int, message string) {
	writeJSON(w, status, map[string]string{"error": message})
}

func sleepCtx(ctx context.Context, d time.Duration) bool {
	if d <= 0 {
		return ctx.Err() == nil
	}
	timer := time.NewTimer(d)
	defer timer.Stop()
	select {
	case <-ctx.Done():
		return false
	case <-timer.C:
		return true
	}
}
