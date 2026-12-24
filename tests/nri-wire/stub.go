// SPDX-License-Identifier: Apache-2.0 OR MIT

// The NRI Stub and its ttrpc dependency come from the pinned cri-tools vendor tree.
package main

import (
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"time"

	"github.com/containerd/nri/pkg/api"
	"github.com/containerd/nri/pkg/stub"
)

type plugin struct {
	ran chan struct{}
}

func (*plugin) Configure(_ context.Context, config, runtime, version string) (api.EventMask, error) {
	if config != "probe" || runtime != "nokos-wire-check" || version != "0.0.0" {
		return 0, fmt.Errorf("unexpected Configure fields: %q %q %q", config, runtime, version)
	}
	return 0, nil // Use the Stub's default event mask for the implemented callbacks.
}

func (*plugin) Synchronize(ctx context.Context, pods []*api.PodSandbox, containers []*api.Container) ([]*api.ContainerUpdate, error) {
	if len(pods) != 1 || len(containers) != 1 ||
		pods[0].GetId() != "pod-1" || pods[0].GetUid() != "uid-1" ||
		containers[0].GetId() != "container-1" || containers[0].GetPodSandboxId() != "pod-1" {
		return nil, fmt.Errorf("unexpected Synchronize snapshot: %v %v", pods, containers)
	}
	select {
	case <-time.After(2 * time.Second):
		return nil, nil
	case <-ctx.Done():
		return nil, ctx.Err()
	}
}

func (p *plugin) RunPodSandbox(_ context.Context, pod *api.PodSandbox) error {
	if pod.GetId() == "pod-denied" {
		return errors.New("denied by the test plugin")
	}
	if pod.GetId() != "pod-2" || pod.GetName() != "probe" || pod.GetNamespace() != "default" {
		return fmt.Errorf("unexpected RunPodSandbox: %v", pod)
	}
	close(p.ran)
	return nil
}

func run(socket string) error {
	p := &plugin{ran: make(chan struct{})}
	s, err := stub.New(p, stub.WithPluginName("nokos-wire-check"), stub.WithPluginIdx("00"), stub.WithSocketPath(socket))
	if err != nil {
		return err
	}
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	if err := s.Start(ctx); err != nil {
		return err
	}
	defer s.Stop()
	select {
	case <-p.ran:
	case <-ctx.Done():
		return ctx.Err()
	}
	// Keep serving until the Rust probe has read the accepted and rejected replies.
	if _, err := io.Copy(io.Discard, os.Stdin); err != nil {
		return err
	}
	fmt.Println("Go Stub verified Configure, Sync snapshot and RunPodSandbox")
	return nil
}

func main() {
	if len(os.Args) != 2 {
		fmt.Fprintln(os.Stderr, "expected the test Unix socket path")
		os.Exit(2)
	}
	if err := run(os.Args[1]); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}
