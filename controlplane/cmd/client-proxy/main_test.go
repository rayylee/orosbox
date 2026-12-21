package main

import (
	"context"
	"errors"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"strconv"
	"testing"

	"github.com/orosbox/controlplane/internal/model"
)

type fakeRoutingStore struct {
	routing model.Routing
	err     error
}

func (f fakeRoutingStore) GetRouting(context.Context, string) (model.Routing, error) {
	return f.routing, f.err
}

func TestProxyRoutesByHost(t *testing.T) {
	backend := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		_, _ = io.WriteString(w, "hello")
	}))
	defer backend.Close()

	_, port, err := net.SplitHostPort(backend.Listener.Addr().String())
	if err != nil {
		t.Fatalf("split backend addr: %v", err)
	}
	portNum, err := strconv.Atoi(port)
	if err != nil {
		t.Fatalf("parse port: %v", err)
	}

	proxy := newProxy(fakeRoutingStore{routing: model.Routing{
		SandboxID: "abc",
		SandboxIP: "127.0.0.1",
		Port:      portNum,
	}}, ".sandbox.local", 8080)

	req := httptest.NewRequest(http.MethodGet, "http://abc.sandbox.local/", nil)
	rec := httptest.NewRecorder()
	proxy.ServeHTTP(rec, req)

	if rec.Code != http.StatusOK {
		t.Fatalf("status = %d, want 200", rec.Code)
	}
	if rec.Body.String() != "hello" {
		t.Fatalf("body = %q, want hello", rec.Body.String())
	}
}

func TestProxyUnknownHost(t *testing.T) {
	proxy := newProxy(fakeRoutingStore{}, ".sandbox.local", 8080)
	req := httptest.NewRequest(http.MethodGet, "http://example.com/", nil)
	rec := httptest.NewRecorder()
	proxy.ServeHTTP(rec, req)

	if rec.Code != http.StatusNotFound {
		t.Fatalf("status = %d, want 404", rec.Code)
	}
}

func TestProxyMissingRouting(t *testing.T) {
	proxy := newProxy(fakeRoutingStore{err: errRoutingNotFound}, ".sandbox.local", 8080)
	req := httptest.NewRequest(http.MethodGet, "http://missing.sandbox.local/", nil)
	rec := httptest.NewRecorder()
	proxy.ServeHTTP(rec, req)

	if rec.Code != http.StatusNotFound {
		t.Fatalf("status = %d, want 404", rec.Code)
	}
}

func TestProxyRoutingError(t *testing.T) {
	proxy := newProxy(fakeRoutingStore{err: errors.New("boom")}, ".sandbox.local", 8080)
	req := httptest.NewRequest(http.MethodGet, "http://abc.sandbox.local/", nil)
	rec := httptest.NewRecorder()
	proxy.ServeHTTP(rec, req)

	if rec.Code != http.StatusBadGateway {
		t.Fatalf("status = %d, want 502", rec.Code)
	}
}
