package main

import (
	"context"
	"fmt"
	"time"

	"google.golang.org/grpc"
	"google.golang.org/grpc/credentials/insecure"

	registryv1 "github.com/orosbox/controlplane/gen/registry/v1"
)

func main() {
	conn, err := grpc.NewClient("127.0.0.1:19090", grpc.WithTransportCredentials(insecure.NewCredentials()))
	if err != nil {
		panic(err)
	}
	defer conn.Close()

	client := registryv1.NewNodeRegistryClient(conn)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	resp, err := client.Heartbeat(ctx, &registryv1.HeartbeatRequest{
		NodeId:           "test-node",
		Status:           registryv1.NodeStatus_NODE_STATUS_HEALTHY,
		Capacity:         &registryv1.NodeCapacity{CpuMillicores: 1000, MemoryMb: 1024, MaxSandboxes: 2},
		Allocatable:      &registryv1.NodeAllocatable{CpuMillicores: 1000, MemoryMb: 1024, Sandboxes: 2},
		SandboxesRunning: 0,
		InFlightCreates:  0,
		Templates:        []string{"python"},
	})
	if err != nil {
		panic(err)
	}
	fmt.Printf("%+v\n", resp)
}
