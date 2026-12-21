package model

import "time"

type SandboxStatus string

const (
	SandboxRunning SandboxStatus = "running"
	SandboxPaused  SandboxStatus = "paused"
	SandboxExited  SandboxStatus = "exited"
)

// Sandbox is the control-plane view of one sandbox. It records where the
// sandbox runs; the node agent owns the runtime state.
type Sandbox struct {
	ID            string        `json:"id"`
	TeamID        string        `json:"team_id"`
	TemplateID    string        `json:"template_id"`
	NodeID        string        `json:"node_id"`
	SandboxIP     string        `json:"sandbox_ip"`
	ProxyURL      string        `json:"proxy_url"`
	CPUMillicores uint32        `json:"cpu_millicores"`
	MemoryMB      uint64        `json:"memory_mb"`
	Status        SandboxStatus `json:"status"`
	// ExitCode is set when the sandbox's init process has exited.
	ExitCode *int32 `json:"exit_code,omitempty"`
	// ExpiresAt is set when the sandbox has a TTL. The reaper deletes it
	// once this time has passed.
	ExpiresAt *time.Time `json:"expires_at,omitempty"`
	CreatedAt time.Time  `json:"created_at"`
}

// Routing maps a sandbox ID to the node-side ingress address used by the
// client proxy.
type Routing struct {
	SandboxID   string `json:"sandbox_id"`
	NodeID      string `json:"node_id"`
	NodeAddress string `json:"node_address"`
	SandboxIP   string `json:"sandbox_ip"`
	Port        int    `json:"port"`
}

// Template is the persistent template catalog entry.
type Template struct {
	ID          string `json:"id"`
	Image       string `json:"image"`
	Description string `json:"description"`
}

// Team is a tenant with its own concurrency quota.
type Team struct {
	ID                 string `json:"id"`
	Name               string `json:"name"`
	ConcurrencyLimit   int    `json:"concurrency_limit"`
	CPUMillicoresLimit int    `json:"cpu_millicores_limit"`
	MemoryMBLimit      int64  `json:"memory_mb_limit"`
}

// APIKey is the authenticated identity for a request. The raw key is only
// returned once when the key is created.
type APIKey struct {
	ID     string   `json:"id"`
	TeamID string   `json:"team_id"`
	Name   string   `json:"name"`
	Scopes []string `json:"scopes"`
}

// Webhook is a lifecycle event delivery endpoint owned by a team.
type Webhook struct {
	ID     string `json:"id"`
	TeamID string `json:"team_id"`
	URL    string `json:"url"`
	// Secret signs deliveries with HMAC-SHA256. It is returned once on create.
	Secret    string    `json:"secret,omitempty"`
	CreatedAt time.Time `json:"created_at"`
}

// Secret is the metadata view of a stored secret. The value is never
// serialized; it is decrypted only when a sandbox is created.
type Secret struct {
	ID        string    `json:"id"`
	TeamID    string    `json:"team_id"`
	Name      string    `json:"name"`
	CreatedAt time.Time `json:"created_at"`
}
