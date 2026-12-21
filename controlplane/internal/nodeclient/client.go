package nodeclient

import (
	"context"
	"fmt"
	"sync"
	"time"

	"go.opentelemetry.io/contrib/instrumentation/google.golang.org/grpc/otelgrpc"
	"google.golang.org/grpc"
	"google.golang.org/grpc/credentials/insecure"

	nodev1 "github.com/orosbox/controlplane/gen/node/v1"
)

const callTimeout = 30 * time.Second

type Client struct {
	conn *grpc.ClientConn
	node nodev1.NodeServiceClient
}

func Dial(address string) (*Client, error) {
	if address == "" {
		return nil, fmt.Errorf("node address is empty")
	}
	conn, err := grpc.NewClient(
		address,
		grpc.WithTransportCredentials(insecure.NewCredentials()),
		grpc.WithStatsHandler(otelgrpc.NewClientHandler()),
	)
	if err != nil {
		return nil, fmt.Errorf("dial node %s: %w", address, err)
	}
	return &Client{conn: conn, node: nodev1.NewNodeServiceClient(conn)}, nil
}

func (c *Client) CreateSandbox(ctx context.Context, req *nodev1.CreateSandboxRequest) (*nodev1.CreateSandboxResponse, error) {
	ctx, cancel := context.WithTimeout(ctx, callTimeout)
	defer cancel()
	return c.node.CreateSandbox(ctx, req)
}

func (c *Client) Exec(ctx context.Context, req *nodev1.ExecRequest) (*nodev1.ExecResponse, error) {
	ctx, cancel := context.WithTimeout(ctx, callTimeout)
	defer cancel()
	return c.node.Exec(ctx, req)
}

func (c *Client) DeleteSandbox(ctx context.Context, req *nodev1.DeleteSandboxRequest) (*nodev1.DeleteSandboxResponse, error) {
	ctx, cancel := context.WithTimeout(ctx, callTimeout)
	defer cancel()
	return c.node.DeleteSandbox(ctx, req)
}

func (c *Client) PauseSandbox(ctx context.Context, req *nodev1.PauseSandboxRequest) (*nodev1.PauseSandboxResponse, error) {
	ctx, cancel := context.WithTimeout(ctx, callTimeout)
	defer cancel()
	return c.node.PauseSandbox(ctx, req)
}

func (c *Client) ResumeSandbox(ctx context.Context, req *nodev1.ResumeSandboxRequest) (*nodev1.ResumeSandboxResponse, error) {
	ctx, cancel := context.WithTimeout(ctx, callTimeout)
	defer cancel()
	return c.node.ResumeSandbox(ctx, req)
}

func (c *Client) ReadFile(ctx context.Context, req *nodev1.ReadFileRequest) (*nodev1.ReadFileResponse, error) {
	ctx, cancel := context.WithTimeout(ctx, callTimeout)
	defer cancel()
	return c.node.ReadFile(ctx, req)
}

func (c *Client) WriteFile(ctx context.Context, req *nodev1.WriteFileRequest) (*nodev1.WriteFileResponse, error) {
	ctx, cancel := context.WithTimeout(ctx, callTimeout)
	defer cancel()
	return c.node.WriteFile(ctx, req)
}

func (c *Client) ListFiles(ctx context.Context, req *nodev1.ListFilesRequest) (*nodev1.ListFilesResponse, error) {
	ctx, cancel := context.WithTimeout(ctx, callTimeout)
	defer cancel()
	return c.node.ListFiles(ctx, req)
}

func (c *Client) DeleteFile(ctx context.Context, req *nodev1.DeleteFileRequest) (*nodev1.DeleteFileResponse, error) {
	ctx, cancel := context.WithTimeout(ctx, callTimeout)
	defer cancel()
	return c.node.DeleteFile(ctx, req)
}

func (c *Client) PtyCreate(ctx context.Context, req *nodev1.PtyCreateRequest) (*nodev1.PtyCreateResponse, error) {
	ctx, cancel := context.WithTimeout(ctx, callTimeout)
	defer cancel()
	return c.node.PtyCreate(ctx, req)
}

// PtyRead long-polls on the node, so its deadline is longer than callTimeout.
func (c *Client) PtyRead(ctx context.Context, req *nodev1.PtyReadRequest) (*nodev1.PtyReadResponse, error) {
	ctx, cancel := context.WithTimeout(ctx, callTimeout+35*time.Second)
	defer cancel()
	return c.node.PtyRead(ctx, req)
}

func (c *Client) PtyWrite(ctx context.Context, req *nodev1.PtyWriteRequest) (*nodev1.PtyWriteResponse, error) {
	ctx, cancel := context.WithTimeout(ctx, callTimeout)
	defer cancel()
	return c.node.PtyWrite(ctx, req)
}

func (c *Client) PtyResize(ctx context.Context, req *nodev1.PtyResizeRequest) (*nodev1.PtyResizeResponse, error) {
	ctx, cancel := context.WithTimeout(ctx, callTimeout)
	defer cancel()
	return c.node.PtyResize(ctx, req)
}

func (c *Client) PtyClose(ctx context.Context, req *nodev1.PtyCloseRequest) (*nodev1.PtyCloseResponse, error) {
	ctx, cancel := context.WithTimeout(ctx, callTimeout)
	defer cancel()
	return c.node.PtyClose(ctx, req)
}

func (c *Client) Close() error {
	return c.conn.Close()
}

// Pool caches one gRPC client per node address.
type Pool struct {
	mu      sync.Mutex
	clients map[string]*Client
}

func NewPool() *Pool {
	return &Pool{clients: make(map[string]*Client)}
}

func (p *Pool) Get(address string) (*Client, error) {
	p.mu.Lock()
	defer p.mu.Unlock()

	if client, ok := p.clients[address]; ok {
		return client, nil
	}
	client, err := Dial(address)
	if err != nil {
		return nil, err
	}
	p.clients[address] = client
	return client, nil
}

func (p *Pool) Close() {
	p.mu.Lock()
	defer p.mu.Unlock()
	for _, client := range p.clients {
		_ = client.Close()
	}
	p.clients = make(map[string]*Client)
}
