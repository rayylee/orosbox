package postgres

import (
	"context"
	"crypto/rand"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"sort"
	"strings"

	"github.com/google/uuid"
	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgxpool"

	"github.com/orosbox/controlplane/internal/model"
	"github.com/orosbox/controlplane/internal/secrets"
)

// ErrNotFound is returned when a template does not exist.
var ErrNotFound = errors.New("postgres: not found")

// DB is the persistent store for the template catalog and audit events.
// Running sandboxes and routing stay in Redis.
type DB struct {
	pool    *pgxpool.Pool
	secrets *secrets.Box
}

func New(ctx context.Context, dsn string, secretsMasterKey string) (*DB, error) {
	pool, err := pgxpool.New(ctx, dsn)
	if err != nil {
		return nil, fmt.Errorf("create postgres pool: %w", err)
	}
	if err := pool.Ping(ctx); err != nil {
		pool.Close()
		return nil, fmt.Errorf("ping postgres: %w", err)
	}

	db := &DB{pool: pool}
	if secretsMasterKey != "" {
		box, err := secrets.NewBox(secretsMasterKey)
		if err != nil {
			pool.Close()
			return nil, fmt.Errorf("secrets master key: %w", err)
		}
		db.secrets = box
	}
	if err := db.migrate(ctx); err != nil {
		pool.Close()
		return nil, err
	}
	if err := db.seed(ctx); err != nil {
		pool.Close()
		return nil, err
	}
	return db, nil
}

func (d *DB) Close() {
	d.pool.Close()
}

func (d *DB) migrate(ctx context.Context) error {
	schema := `
CREATE TABLE IF NOT EXISTS templates (
    id          TEXT PRIMARY KEY,
    image       TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS audit_events (
    id         BIGSERIAL PRIMARY KEY,
    sandbox_id TEXT NOT NULL,
    event      TEXT NOT NULL,
    node_id    TEXT NOT NULL DEFAULT '',
    detail     JSONB NOT NULL DEFAULT '{}',
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS audit_events_sandbox_idx
    ON audit_events (sandbox_id);

CREATE TABLE IF NOT EXISTS teams (
    id                   TEXT PRIMARY KEY,
    name                 TEXT NOT NULL DEFAULT '',
    concurrency_limit    INTEGER NOT NULL DEFAULT 0,
    cpu_millicores_limit INTEGER NOT NULL DEFAULT 0,
    memory_mb_limit      BIGINT NOT NULL DEFAULT 0,
    created_at           TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS api_keys (
    id         TEXT PRIMARY KEY,
    team_id    TEXT NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
    name       TEXT NOT NULL DEFAULT '',
    key_hash   TEXT NOT NULL UNIQUE,
    scopes     TEXT NOT NULL DEFAULT 'sandbox',
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    revoked_at TIMESTAMPTZ
);

CREATE INDEX IF NOT EXISTS api_keys_team_idx ON api_keys (team_id);

CREATE TABLE IF NOT EXISTS webhooks (
    id         TEXT PRIMARY KEY,
    team_id    TEXT NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
    url        TEXT NOT NULL,
    secret     TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS webhooks_team_idx ON webhooks (team_id);

CREATE TABLE IF NOT EXISTS secrets (
    id         TEXT PRIMARY KEY,
    team_id    TEXT NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
    name       TEXT NOT NULL,
    value      TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (team_id, name)
);
`
	if _, err := d.pool.Exec(ctx, schema); err != nil {
		return fmt.Errorf("migrate postgres: %w", err)
	}
	return nil
}

func (d *DB) seed(ctx context.Context) error {
	_, err := d.pool.Exec(ctx, `
INSERT INTO templates (id, image, description) VALUES
    ('alpine', 'alpine:3.21', 'Alpine minirootfs'),
    ('python', 'python:3.12', 'Python 3.12')
ON CONFLICT (id) DO NOTHING;

INSERT INTO teams (id, name, concurrency_limit)
VALUES ('default', 'Default', 0)
ON CONFLICT (id) DO NOTHING;
`)
	if err != nil {
		return fmt.Errorf("seed templates/teams: %w", err)
	}
	return nil
}

func (d *DB) GetTemplate(ctx context.Context, id string) (model.Template, error) {
	var template model.Template
	err := d.pool.QueryRow(ctx, `
SELECT id, image, description FROM templates WHERE id = $1
`, id).Scan(&template.ID, &template.Image, &template.Description)
	if errors.Is(err, pgx.ErrNoRows) {
		return model.Template{}, ErrNotFound
	}
	if err != nil {
		return model.Template{}, fmt.Errorf("get template: %w", err)
	}
	return template, nil
}

func (d *DB) ListTemplates(ctx context.Context) ([]model.Template, error) {
	rows, err := d.pool.Query(ctx, `
SELECT id, image, description FROM templates ORDER BY id
`)
	if err != nil {
		return nil, fmt.Errorf("list templates: %w", err)
	}
	defer rows.Close()

	out := make([]model.Template, 0)
	for rows.Next() {
		var template model.Template
		if err := rows.Scan(&template.ID, &template.Image, &template.Description); err != nil {
			return nil, fmt.Errorf("scan template: %w", err)
		}
		out = append(out, template)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("list templates: %w", err)
	}
	return out, nil
}

func (d *DB) Audit(ctx context.Context, event, sandboxID, nodeID string, detail map[string]any) error {
	if detail == nil {
		detail = map[string]any{}
	}
	raw, err := json.Marshal(detail)
	if err != nil {
		return fmt.Errorf("marshal audit detail: %w", err)
	}
	if _, err := d.pool.Exec(ctx, `
INSERT INTO audit_events (sandbox_id, event, node_id, detail)
VALUES ($1, $2, $3, $4)
`, sandboxID, event, nodeID, raw); err != nil {
		return fmt.Errorf("insert audit event: %w", err)
	}
	return nil
}

func (d *DB) GetTeam(ctx context.Context, id string) (model.Team, error) {
	var team model.Team
	err := d.pool.QueryRow(ctx, `
SELECT id, name, concurrency_limit, cpu_millicores_limit, memory_mb_limit
FROM teams WHERE id = $1
`, id).Scan(&team.ID, &team.Name, &team.ConcurrencyLimit, &team.CPUMillicoresLimit, &team.MemoryMBLimit)
	if errors.Is(err, pgx.ErrNoRows) {
		return model.Team{}, ErrNotFound
	}
	if err != nil {
		return model.Team{}, fmt.Errorf("get team: %w", err)
	}
	return team, nil
}

func (d *DB) ListTeams(ctx context.Context) ([]model.Team, error) {
	rows, err := d.pool.Query(ctx, `
SELECT id, name, concurrency_limit, cpu_millicores_limit, memory_mb_limit
FROM teams ORDER BY id
`)
	if err != nil {
		return nil, fmt.Errorf("list teams: %w", err)
	}
	defer rows.Close()

	out := make([]model.Team, 0)
	for rows.Next() {
		var team model.Team
		if err := rows.Scan(&team.ID, &team.Name, &team.ConcurrencyLimit, &team.CPUMillicoresLimit, &team.MemoryMBLimit); err != nil {
			return nil, fmt.Errorf("scan team: %w", err)
		}
		out = append(out, team)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("list teams: %w", err)
	}
	return out, nil
}

func (d *DB) CreateTeam(ctx context.Context, team model.Team) error {
	_, err := d.pool.Exec(ctx, `
INSERT INTO teams (id, name, concurrency_limit, cpu_millicores_limit, memory_mb_limit)
VALUES ($1, $2, $3, $4, $5)
ON CONFLICT (id) DO UPDATE SET
    name = EXCLUDED.name,
    concurrency_limit = EXCLUDED.concurrency_limit,
    cpu_millicores_limit = EXCLUDED.cpu_millicores_limit,
    memory_mb_limit = EXCLUDED.memory_mb_limit
`, team.ID, team.Name, team.ConcurrencyLimit, team.CPUMillicoresLimit, team.MemoryMBLimit)
	if err != nil {
		return fmt.Errorf("create team: %w", err)
	}
	return nil
}

func (d *DB) CreateAPIKey(ctx context.Context, teamID, name string, scopes []string) (model.APIKey, string, error) {
	raw, hash, err := generateAPIKey()
	if err != nil {
		return model.APIKey{}, "", err
	}
	scopes = normalizeScopes(scopes)
	id := uuid.NewString()

	_, err = d.pool.Exec(ctx, `
INSERT INTO api_keys (id, team_id, name, key_hash, scopes)
VALUES ($1, $2, $3, $4, $5)
`, id, teamID, name, hash, strings.Join(scopes, ","))
	if err != nil {
		return model.APIKey{}, "", fmt.Errorf("create api key: %w", err)
	}
	return model.APIKey{ID: id, TeamID: teamID, Name: name, Scopes: scopes}, raw, nil
}

func (d *DB) LookupAPIKey(ctx context.Context, rawKey string) (model.APIKey, error) {
	var apiKey model.APIKey
	var scopes string
	err := d.pool.QueryRow(ctx, `
SELECT id, team_id, name, scopes
FROM api_keys
WHERE key_hash = $1 AND revoked_at IS NULL
`, hashAPIKey(rawKey)).Scan(&apiKey.ID, &apiKey.TeamID, &apiKey.Name, &scopes)
	if errors.Is(err, pgx.ErrNoRows) {
		return model.APIKey{}, ErrNotFound
	}
	if err != nil {
		return model.APIKey{}, fmt.Errorf("lookup api key: %w", err)
	}
	apiKey.Scopes = parseScopes(scopes)
	return apiKey, nil
}

func (d *DB) CreateWebhook(ctx context.Context, teamID, url string) (model.Webhook, error) {
	secret, err := generateWebhookSecret()
	if err != nil {
		return model.Webhook{}, err
	}
	webhook := model.Webhook{ID: uuid.NewString(), TeamID: teamID, URL: url, Secret: secret}
	err = d.pool.QueryRow(ctx, `
INSERT INTO webhooks (id, team_id, url, secret)
VALUES ($1, $2, $3, $4)
RETURNING created_at
`, webhook.ID, teamID, url, secret).Scan(&webhook.CreatedAt)
	if err != nil {
		return model.Webhook{}, fmt.Errorf("create webhook: %w", err)
	}
	return webhook, nil
}

func (d *DB) ListWebhooks(ctx context.Context, teamID string) ([]model.Webhook, error) {
	rows, err := d.pool.Query(ctx, `
SELECT id, team_id, url, created_at
FROM webhooks
WHERE team_id = $1
ORDER BY created_at
`, teamID)
	if err != nil {
		return nil, fmt.Errorf("list webhooks: %w", err)
	}
	defer rows.Close()
	out := make([]model.Webhook, 0)
	for rows.Next() {
		var webhook model.Webhook
		if err := rows.Scan(&webhook.ID, &webhook.TeamID, &webhook.URL, &webhook.CreatedAt); err != nil {
			return nil, fmt.Errorf("scan webhook: %w", err)
		}
		out = append(out, webhook)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("list webhooks: %w", err)
	}
	return out, nil
}

func (d *DB) DeleteWebhook(ctx context.Context, teamID, id string) error {
	tag, err := d.pool.Exec(ctx, `DELETE FROM webhooks WHERE id = $1 AND team_id = $2`, id, teamID)
	if err != nil {
		return fmt.Errorf("delete webhook: %w", err)
	}
	if tag.RowsAffected() == 0 {
		return ErrNotFound
	}
	return nil
}

func (d *DB) WebhookTargets(ctx context.Context, teamID string) ([]model.Webhook, error) {
	rows, err := d.pool.Query(ctx, `
SELECT id, url, secret
FROM webhooks
WHERE team_id = $1
`, teamID)
	if err != nil {
		return nil, fmt.Errorf("list webhook targets: %w", err)
	}
	defer rows.Close()
	out := make([]model.Webhook, 0)
	for rows.Next() {
		var webhook model.Webhook
		if err := rows.Scan(&webhook.ID, &webhook.URL, &webhook.Secret); err != nil {
			return nil, fmt.Errorf("scan webhook target: %w", err)
		}
		out = append(out, webhook)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("list webhook targets: %w", err)
	}
	return out, nil
}

func generateWebhookSecret() (string, error) {
	buf := make([]byte, 32)
	if _, err := rand.Read(buf); err != nil {
		return "", fmt.Errorf("generate webhook secret: %w", err)
	}
	return hex.EncodeToString(buf), nil
}

func generateAPIKey() (raw, hash string, err error) {
	buf := make([]byte, 32)
	if _, err := rand.Read(buf); err != nil {
		return "", "", fmt.Errorf("generate api key: %w", err)
	}
	raw = "orosbox_" + hex.EncodeToString(buf)
	return raw, hashAPIKey(raw), nil
}

func hashAPIKey(raw string) string {
	sum := sha256.Sum256([]byte(raw))
	return hex.EncodeToString(sum[:])
}

func normalizeScopes(scopes []string) []string {
	if len(scopes) == 0 {
		return []string{"sandbox"}
	}
	seen := make(map[string]struct{}, len(scopes))
	out := make([]string, 0, len(scopes))
	for _, scope := range scopes {
		scope = strings.TrimSpace(scope)
		if scope == "" {
			continue
		}
		if _, ok := seen[scope]; ok {
			continue
		}
		seen[scope] = struct{}{}
		out = append(out, scope)
	}
	if len(out) == 0 {
		return []string{"sandbox"}
	}
	return out
}

func parseScopes(raw string) []string {
	out := make([]string, 0)
	for _, scope := range strings.Split(raw, ",") {
		scope = strings.TrimSpace(scope)
		if scope != "" {
			out = append(out, scope)
		}
	}
	return out
}

// EnsureAPIKey upserts a raw key (for example a bootstrap admin key) and
// returns no plaintext. It is intended for startup bootstrap, not the API.
func (d *DB) EnsureAPIKey(ctx context.Context, teamID, name string, scopes []string, rawKey string) error {
	if rawKey == "" {
		return errors.New("empty api key")
	}
	scopes = normalizeScopes(scopes)
	_, err := d.pool.Exec(ctx, `
INSERT INTO api_keys (id, team_id, name, key_hash, scopes)
VALUES ($1, $2, $3, $4, $5)
ON CONFLICT (key_hash) DO UPDATE SET
    team_id = EXCLUDED.team_id,
    name = EXCLUDED.name,
    scopes = EXCLUDED.scopes,
    revoked_at = NULL
`, uuid.NewString(), teamID, name, hashAPIKey(rawKey), strings.Join(scopes, ","))
	if err != nil {
		return fmt.Errorf("ensure api key: %w", err)
	}
	return nil
}

func (d *DB) CreateSecret(ctx context.Context, teamID, name, plaintext string) (model.Secret, error) {
	if d.secrets == nil {
		return model.Secret{}, secrets.ErrDisabled
	}
	encrypted, err := d.secrets.Encrypt(plaintext)
	if err != nil {
		return model.Secret{}, fmt.Errorf("encrypt secret: %w", err)
	}

	var secret model.Secret
	err = d.pool.QueryRow(ctx, `
INSERT INTO secrets (id, team_id, name, value)
VALUES ($1, $2, $3, $4)
ON CONFLICT (team_id, name) DO UPDATE SET value = EXCLUDED.value
RETURNING id, team_id, name, created_at
`, uuid.NewString(), teamID, name, encrypted).Scan(&secret.ID, &secret.TeamID, &secret.Name, &secret.CreatedAt)
	if err != nil {
		return model.Secret{}, fmt.Errorf("create secret: %w", err)
	}
	return secret, nil
}

func (d *DB) ListSecrets(ctx context.Context, teamID string) ([]model.Secret, error) {
	rows, err := d.pool.Query(ctx, `
SELECT id, team_id, name, created_at
FROM secrets WHERE team_id = $1 ORDER BY name
`, teamID)
	if err != nil {
		return nil, fmt.Errorf("list secrets: %w", err)
	}
	defer rows.Close()

	out := make([]model.Secret, 0)
	for rows.Next() {
		var secret model.Secret
		if err := rows.Scan(&secret.ID, &secret.TeamID, &secret.Name, &secret.CreatedAt); err != nil {
			return nil, fmt.Errorf("scan secret: %w", err)
		}
		out = append(out, secret)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("list secrets: %w", err)
	}
	return out, nil
}

func (d *DB) DeleteSecret(ctx context.Context, teamID, name string) error {
	var id string
	err := d.pool.QueryRow(ctx, `
DELETE FROM secrets WHERE team_id = $1 AND name = $2 RETURNING id
`, teamID, name).Scan(&id)
	if errors.Is(err, pgx.ErrNoRows) {
		return ErrNotFound
	}
	if err != nil {
		return fmt.Errorf("delete secret: %w", err)
	}
	return nil
}

func (d *DB) GetSecretValues(ctx context.Context, teamID string, names []string) (map[string]string, error) {
	if d.secrets == nil {
		return nil, secrets.ErrDisabled
	}
	rows, err := d.pool.Query(ctx, `
SELECT name, value FROM secrets
WHERE team_id = $1 AND name = ANY($2)
`, teamID, names)
	if err != nil {
		return nil, fmt.Errorf("get secrets: %w", err)
	}
	defer rows.Close()

	unique := make(map[string]struct{}, len(names))
	for _, name := range names {
		unique[name] = struct{}{}
	}
	out := make(map[string]string, len(names))
	for rows.Next() {
		var name, value string
		if err := rows.Scan(&name, &value); err != nil {
			return nil, fmt.Errorf("scan secret: %w", err)
		}
		decrypted, err := d.secrets.Decrypt(value)
		if err != nil {
			return nil, fmt.Errorf("decrypt secret %s: %w", name, err)
		}
		out[name] = decrypted
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("get secrets: %w", err)
	}

	missing := make([]string, 0)
	for name := range unique {
		if _, ok := out[name]; !ok {
			missing = append(missing, name)
		}
	}
	if len(missing) > 0 {
		sort.Strings(missing)
		return nil, fmt.Errorf("%w: %s", ErrNotFound, strings.Join(missing, ","))
	}
	return out, nil
}
