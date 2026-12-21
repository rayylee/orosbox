package registrygrpc

import (
	"context"

	registryv1 "github.com/orosbox/controlplane/gen/registry/v1"
	"github.com/orosbox/controlplane/internal/noderegistry"
)

type Server struct {
	registryv1.UnimplementedNodeRegistryServer
	registry *noderegistry.Registry
}

func New(registry *noderegistry.Registry) *Server {
	return &Server{registry: registry}
}

func (s *Server) Register(ctx context.Context, req *registryv1.RegisterRequest) (*registryv1.RegisterResponse, error) {
	s.registry.Register(
		req.GetNodeId(),
		req.GetAddress(),
		toCapacity(req.GetCapacity()),
		req.GetLabels(),
		req.GetTemplates(),
	)
	return &registryv1.RegisterResponse{Ok: true}, nil
}

func (s *Server) Heartbeat(ctx context.Context, req *registryv1.HeartbeatRequest) (*registryv1.HeartbeatResponse, error) {
	s.registry.Heartbeat(
		req.GetNodeId(),
		req.GetAddress(),
		toStatus(req.GetStatus()),
		toCapacity(req.GetCapacity()),
		toAllocatable(req.GetAllocatable()),
		req.GetSandboxesRunning(),
		req.GetInFlightCreates(),
		req.GetTemplates(),
		req.GetSandboxIds(),
		req.GetReportsSandboxIds(),
		req.GetExitedSandboxes(),
	)
	return &registryv1.HeartbeatResponse{Accepted: true}, nil
}

func toStatus(status registryv1.NodeStatus) noderegistry.Status {
	switch status {
	case registryv1.NodeStatus_NODE_STATUS_HEALTHY:
		return noderegistry.StatusHealthy
	case registryv1.NodeStatus_NODE_STATUS_DRAINING:
		return noderegistry.StatusDraining
	case registryv1.NodeStatus_NODE_STATUS_NOT_READY:
		return noderegistry.StatusNotReady
	default:
		return noderegistry.StatusUnhealthy
	}
}

func toCapacity(in *registryv1.NodeCapacity) noderegistry.Capacity {
	if in == nil {
		return noderegistry.Capacity{}
	}
	return noderegistry.Capacity{
		CPUMillicores:        in.GetCpuMillicores(),
		MemoryMB:             in.GetMemoryMb(),
		MaxSandboxes:         in.GetMaxSandboxes(),
		MaxConcurrentCreates: in.GetMaxConcurrentCreates(),
	}
}

func toAllocatable(in *registryv1.NodeAllocatable) noderegistry.Allocatable {
	if in == nil {
		return noderegistry.Allocatable{}
	}
	return noderegistry.Allocatable{
		CPUMillicores:     in.GetCpuMillicores(),
		MemoryMB:          in.GetMemoryMb(),
		Sandboxes:         in.GetSandboxes(),
		ConcurrentCreates: in.GetConcurrentCreates(),
	}
}
