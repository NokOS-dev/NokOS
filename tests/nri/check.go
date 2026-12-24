// SPDX-License-Identifier: Apache-2.0

// Guest-side CRI driver and NRI oracle. Built from the pinned cri-tools vendor
// tree, linked statically and run only in the disposable NokOS test guest.
package main

import (
	"context"
	"crypto/sha256"
	"errors"
	"fmt"
	"net"
	"net/http"
	"os"
	"strings"
	"sync"
	"syscall"
	"time"

	"github.com/containerd/nri/pkg/api"
	"github.com/containerd/nri/pkg/stub"
	"golang.org/x/sys/unix"
	"google.golang.org/grpc"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/credentials/insecure"
	"google.golang.org/grpc/status"
	cri "k8s.io/cri-api/pkg/apis/runtime/v1"
)

const (
	socketDir = "/run/nok/nri"
	socket    = socketDir + "/nri.sock"
	image     = "test.local/nokos/check:1"
)

type event struct {
	kind, id, name string
	pod            *api.PodSandbox
	container      *api.Container
}

type snapshot struct {
	pods       []*api.PodSandbox
	containers []*api.Container
}

type hold struct {
	entered chan event
	release chan struct{}
}

func newHold() *hold { return &hold{make(chan event, 1), make(chan struct{})} }

type plugin struct {
	mu       sync.Mutex
	events   []event
	wake     chan struct{}
	synced   chan snapshot
	holds    map[string]*hold
	syncHold chan struct{}
	shutdown chan struct{}
	mutate   bool
	reject   string
}

func newPlugin() *plugin {
	return &plugin{
		wake: make(chan struct{}, 1), synced: make(chan snapshot, 1),
		holds: make(map[string]*hold), shutdown: make(chan struct{}, 1),
	}
}

func (p *plugin) block(kind, name string) *hold {
	p.mu.Lock()
	defer p.mu.Unlock()
	h := newHold()
	p.holds[kind+"/"+name] = h
	return h
}

func (*plugin) Configure(_ context.Context, cfg, runtime, version string) (api.EventMask, error) {
	if cfg != "" || runtime != "nok" || version == "" {
		return 0, fmt.Errorf("unexpected Configure fields %q %q %q", cfg, runtime, version)
	}
	return 0, nil // The Stub derives subscriptions from the implemented hooks.
}

func (p *plugin) Synchronize(ctx context.Context, pods []*api.PodSandbox, containers []*api.Container) ([]*api.ContainerUpdate, error) {
	p.synced <- snapshot{pods, containers}
	if p.syncHold != nil {
		select {
		case <-p.syncHold:
		case <-ctx.Done():
			return nil, ctx.Err()
		}
	}
	return nil, nil
}

func (p *plugin) Shutdown(context.Context) { p.shutdown <- struct{}{} }

func (p *plugin) record(ctx context.Context, kind string, pod *api.PodSandbox, ctr *api.Container) error {
	if pod.GetId() == "" || pod.GetName() == "" || pod.GetUid() == "" || pod.GetNamespace() != "nri-check" {
		return fmt.Errorf("%s: pod identity missing or incorrect: %v", kind, pod)
	}
	e := event{kind: kind, id: pod.GetId(), name: pod.GetName(), pod: pod, container: ctr}
	if ctr != nil {
		e.id, e.name = ctr.GetId(), ctr.GetName()
		if e.id == "" || e.name == "" || ctr.GetPodSandboxId() != pod.GetId() || len(ctr.GetEnv()) != 0 {
			return fmt.Errorf("%s: container identity or disclosure: %v", kind, ctr)
		}
	}
	p.mu.Lock()
	p.events = append(p.events, e)
	h := p.holds[kind+"/"+e.name]
	delete(p.holds, kind+"/"+e.name)
	p.mu.Unlock()
	select {
	case p.wake <- struct{}{}:
	default:
	}
	if h != nil {
		h.entered <- e
		select {
		case <-h.release:
		case <-ctx.Done():
			return ctx.Err()
		}
	}
	return nil
}

func (p *plugin) RunPodSandbox(ctx context.Context, pod *api.PodSandbox) error {
	if err := p.record(ctx, "run", pod, nil); err != nil {
		return err
	}
	p.mu.Lock()
	defer p.mu.Unlock()
	if p.reject == pod.GetName() {
		p.reject = ""
		return fmt.Errorf("denied test sandbox")
	}
	return nil
}
func (p *plugin) StopPodSandbox(ctx context.Context, pod *api.PodSandbox) error {
	return p.record(ctx, "stop-pod", pod, nil)
}
func (p *plugin) RemovePodSandbox(ctx context.Context, pod *api.PodSandbox) error {
	return p.record(ctx, "remove-pod", pod, nil)
}
func (p *plugin) CreateContainer(ctx context.Context, pod *api.PodSandbox, ctr *api.Container) (*api.ContainerAdjustment, []*api.ContainerUpdate, error) {
	if err := p.record(ctx, "create", pod, ctr); err != nil {
		return nil, nil, err
	}
	p.mu.Lock()
	defer p.mu.Unlock()
	if p.mutate {
		p.mutate = false
		return &api.ContainerAdjustment{Annotations: map[string]string{"test": "unsupported"}}, nil, nil
	}
	return nil, nil, nil
}
func (p *plugin) StartContainer(ctx context.Context, pod *api.PodSandbox, ctr *api.Container) error {
	return p.record(ctx, "start", pod, ctr)
}
func (p *plugin) StopContainer(ctx context.Context, pod *api.PodSandbox, ctr *api.Container) ([]*api.ContainerUpdate, error) {
	return nil, p.record(ctx, "stop", pod, ctr)
}
func (p *plugin) RemoveContainer(ctx context.Context, pod *api.PodSandbox, ctr *api.Container) error {
	return p.record(ctx, "remove", pod, ctr)
}

func (p *plugin) history(id string) string {
	p.mu.Lock()
	defer p.mu.Unlock()
	var seen []string
	for _, e := range p.events {
		if e.id == id {
			seen = append(seen, e.kind)
		}
	}
	return strings.Join(seen, " ")
}

func (p *plugin) expect(ctx context.Context, id, want string) error {
	ctx, cancel := context.WithTimeout(ctx, 8*time.Second)
	defer cancel()
	for {
		got := p.history(id)
		if got == want {
			return nil
		}
		if !strings.HasPrefix(want, got) {
			return fmt.Errorf("%s: lifecycle %q, want %q", id, got, want)
		}
		select {
		case <-p.wake:
		case <-ctx.Done():
			return fmt.Errorf("%s: lifecycle %q, want %q: %w", id, got, want, ctx.Err())
		}
	}
}

func makeStub(p *plugin, name, index string) (stub.Stub, error) {
	return stub.New(p, stub.WithPluginName(name), stub.WithPluginIdx(index), stub.WithSocketPath(socket))
}

func startStub(ctx context.Context, p *plugin, name, index string) (stub.Stub, error) {
	s, err := makeStub(p, name, index)
	if err != nil {
		return nil, err
	}
	if err := s.Start(ctx); err != nil {
		s.Stop()
		return nil, err
	}
	return s, nil
}

func receive[T any](ctx context.Context, ch <-chan T) (T, error) {
	select {
	case value := <-ch:
		return value, nil
	case <-ctx.Done():
		var empty T
		return empty, ctx.Err()
	}
}

func podConfig(name string) *cri.PodSandboxConfig {
	return &cri.PodSandboxConfig{
		Metadata:     &cri.PodSandboxMetadata{Name: name, Uid: name + "-uid", Namespace: "nri-check"},
		LogDirectory: "/var/log/pods/nri-check_" + name,
		Linux: &cri.LinuxPodSandboxConfig{
			SecurityContext: &cri.LinuxSandboxSecurityContext{
				NamespaceOptions: &cri.NamespaceOption{Network: cri.NamespaceMode_NODE, Pid: cri.NamespaceMode_CONTAINER},
			},
		},
	}
}

func create(ctx context.Context, client cri.RuntimeServiceClient, pod *cri.PodSandboxConfig, id, name, mode string) (*cri.CreateContainerResponse, error) {
	return client.CreateContainer(ctx, &cri.CreateContainerRequest{
		PodSandboxId: id, SandboxConfig: pod,
		Config: &cri.ContainerConfig{
			Metadata: &cri.ContainerMetadata{Name: name}, Image: &cri.ImageSpec{Image: image},
			Command: []string{"/bin/check", "payload", mode}, LogPath: name + ".log",
			Envs:  []*cri.KeyValue{{Key: "SENSITIVE", Value: []byte("only-the-workload")}},
			Linux: &cri.LinuxContainerConfig{},
		},
	})
}

func checkVisibility(ctx context.Context, client cri.RuntimeServiceClient, podID, containerID string) error {
	if containerID == "" {
		list, err := client.ListPodSandbox(ctx, &cri.ListPodSandboxRequest{Filter: &cri.PodSandboxFilter{Id: podID}})
		if err != nil || len(list.GetItems()) != 0 {
			return fmt.Errorf("pending Pod visible in List: %v %v", list, err)
		}
		if _, err := client.PodSandboxStatus(ctx, &cri.PodSandboxStatusRequest{PodSandboxId: podID}); status.Code(err) != codes.NotFound {
			return fmt.Errorf("pending Pod visible in Status: %v", err)
		}
		return nil
	}
	list, err := client.ListContainers(ctx, &cri.ListContainersRequest{Filter: &cri.ContainerFilter{Id: containerID}})
	if err != nil || len(list.GetContainers()) != 0 {
		return fmt.Errorf("pending container visible in List: %v %v", list, err)
	}
	if _, err := client.ContainerStatus(ctx, &cri.ContainerStatusRequest{ContainerId: containerID}); status.Code(err) != codes.NotFound {
		return fmt.Errorf("pending container visible in Status: %v", err)
	}
	return nil
}

type podResult struct {
	resp *cri.RunPodSandboxResponse
	err  error
}
type containerResult struct {
	resp *cri.CreateContainerResponse
	err  error
}

func checkAdmission(ctx context.Context, client cri.RuntimeServiceClient, gate *plugin) (*cri.PodSandboxConfig, string, string, error) {
	pod := podConfig("pod")
	gate.mu.Lock()
	gate.reject = "pod"
	gate.mu.Unlock()
	if res, err := client.RunPodSandbox(ctx, &cri.RunPodSandboxRequest{Config: pod}); res.GetPodSandboxId() != "" || status.Code(err) != codes.FailedPrecondition {
		return nil, "", "", fmt.Errorf("Run veto: %v %v", res, err)
	}
	h := gate.block("run", "pod")
	pending := make(chan podResult, 1)
	go func() {
		resp, err := client.RunPodSandbox(ctx, &cri.RunPodSandboxRequest{Config: pod})
		pending <- podResult{resp, err}
	}()
	entered, err := receive(ctx, h.entered)
	if err != nil {
		return nil, "", "", err
	}
	if err := checkVisibility(ctx, client, entered.id, ""); err != nil {
		return nil, "", "", err
	}
	if ret, err := create(ctx, client, pod, entered.id, "too-early", "sleep"); ret.GetContainerId() != "" || status.Code(err) != codes.NotFound {
		return nil, "", "", fmt.Errorf("Create against pending sandbox: %v %v", ret, err)
	}
	close(h.release)
	result, err := receive(ctx, pending)
	if err != nil || result.err != nil || result.resp.GetPodSandboxId() != entered.id {
		return nil, "", "", fmt.Errorf("Run failed after the hook released: %v %v", err, result.err)
	}
	podID := entered.id

	gate.mu.Lock()
	gate.mutate = true
	gate.mu.Unlock()
	if ret, err := create(ctx, client, pod, podID, "fast", "exit7"); ret.GetContainerId() != "" || status.Code(err) != codes.FailedPrecondition {
		return nil, "", "", fmt.Errorf("NRI adjustment was not rejected: %v %v", ret, err)
	}
	h = gate.block("create", "fast")
	created := make(chan containerResult, 1)
	go func() {
		resp, err := create(ctx, client, pod, podID, "fast", "exit7")
		created <- containerResult{resp, err}
	}()
	entered, err = receive(ctx, h.entered)
	if err != nil {
		return nil, "", "", err
	}
	if err := checkVisibility(ctx, client, podID, entered.id); err != nil {
		return nil, "", "", err
	}
	close(h.release)
	creation, err := receive(ctx, created)
	if err != nil || creation.err != nil || creation.resp.GetContainerId() != entered.id {
		return nil, "", "", fmt.Errorf("Create failed after the hook released: %v %v", err, creation.err)
	}
	if _, err := client.StartContainer(ctx, &cri.StartContainerRequest{ContainerId: entered.id}); err != nil {
		return nil, "", "", err
	}
	if err := gate.expect(ctx, entered.id, "create start stop"); err != nil {
		return nil, "", "", err
	}
	if _, err := client.StopContainer(ctx, &cri.StopContainerRequest{ContainerId: entered.id}); err != nil {
		return nil, "", "", err
	}
	if _, err := client.RemoveContainer(ctx, &cri.RemoveContainerRequest{ContainerId: entered.id}); err != nil {
		return nil, "", "", err
	}
	if err := gate.expect(ctx, entered.id, "create start stop remove"); err != nil {
		return nil, "", "", err
	}
	fmt.Println("nri-check: unpublished admission, mutation rollback, natural exit and stop deduplication passed")
	old, err := create(ctx, client, pod, podID, "before-sync", "sleep")
	return pod, podID, old.GetContainerId(), err
}

func checkSync(ctx context.Context, client cri.RuntimeServiceClient, pod *cri.PodSandboxConfig, podID, before string) (string, error) {
	observer := newPlugin()
	observer.syncHold = make(chan struct{})
	s, err := makeStub(observer, "nokos-observer", "10")
	if err != nil {
		return "", err
	}
	defer s.Stop()
	started := make(chan error, 1)
	go func() { started <- s.Start(ctx) }()
	snap, err := receive(ctx, observer.synced)
	if err != nil {
		return "", err
	}
	if len(snap.pods) != 1 || snap.pods[0].GetId() != podID || len(snap.containers) != 1 || snap.containers[0].GetId() != before {
		return "", fmt.Errorf("late-sync snapshot = %v %v, expected %s and %s", snap.pods, snap.containers, podID, before)
	}
	created := make(chan containerResult, 1)
	go func() {
		resp, err := create(ctx, client, pod, podID, "during-sync", "sleep")
		created <- containerResult{resp, err}
	}()
	removed := make(chan error, 1)
	go func() {
		_, err := client.RemoveContainer(ctx, &cri.RemoveContainerRequest{ContainerId: before})
		removed <- err
	}()
	select {
	case err := <-removed:
		if err != nil {
			return "", err
		}
	case <-time.After(1500 * time.Millisecond):
		return "", fmt.Errorf("Remove blocked by Synchronize")
	}
	select {
	case early := <-created:
		return "", fmt.Errorf("Create crossed synchronization boundary: %v", early)
	case <-time.After(2 * time.Second):
	}
	close(observer.syncHold)
	if result, err := receive(ctx, started); err != nil || result != nil {
		return "", fmt.Errorf("late Stub did not synchronize: %v %v", err, result)
	}
	result, err := receive(ctx, created)
	if err != nil || result.err != nil {
		return "", fmt.Errorf("Create after Sync failed: %v %v", err, result.err)
	}
	id := result.resp.GetContainerId()
	if err := observer.expect(ctx, before, "stop remove"); err != nil {
		return "", err
	}
	if err := observer.expect(ctx, id, "create"); err != nil {
		return "", err
	}
	fmt.Println("nri-check: delayed late Sync, queued removal and exactly one Create passed")
	return id, nil
}

func checkCancel(ctx context.Context, client cri.RuntimeServiceClient, gate *plugin, pod *cri.PodSandboxConfig, id string) error {
	h := gate.block("create", "cancel")
	calling, cancel := context.WithCancel(ctx)
	defer cancel()
	done := make(chan error, 1)
	go func() {
		_, err := create(calling, client, pod, id, "cancel", "sleep")
		done <- err
	}()
	pending, err := receive(ctx, h.entered)
	if err != nil {
		return err
	}
	cancel()
	if callErr, err := receive(ctx, done); err != nil || status.Code(callErr) != codes.Canceled {
		return fmt.Errorf("Cancel during admission: %v %v", callErr, err)
	}
	// Let tonic observe the cancelled stream while the hook is still held.
	time.Sleep(100 * time.Millisecond)
	close(h.release)
	// The retry waits behind the first attempt's pod lock and uses the same name.
	created, err := create(ctx, client, pod, id, "cancel", "sleep")
	if err != nil || created.GetContainerId() == pending.id {
		return fmt.Errorf("retry after cancellation: %v %v", created, err)
	}
	if err := checkVisibility(ctx, client, id, pending.id); err != nil {
		return err
	}
	_, err = client.RemoveContainer(ctx, &cri.RemoveContainerRequest{ContainerId: created.GetContainerId()})
	if err == nil {
		fmt.Println("nri-check: cancelled Create was unpublished and retry succeeded")
	}
	return err
}

func checkPodStop(ctx context.Context, client cri.RuntimeServiceClient, gate *plugin, pod *cri.PodSandboxConfig, id, container string) error {
	h := gate.block("stop-pod", pod.Metadata.Name)
	stopped := make(chan error, 1)
	call := func() {
		_, err := client.StopPodSandbox(ctx, &cri.StopPodSandboxRequest{PodSandboxId: id})
		stopped <- err
	}
	go call()
	if _, err := receive(ctx, h.entered); err != nil {
		return err
	}
	report, err := client.PodSandboxStatus(ctx, &cri.PodSandboxStatusRequest{PodSandboxId: id})
	if err != nil || report.GetStatus().GetId() != id {
		return fmt.Errorf("Pod inaccessible during Stop hook: %v %v", report, err)
	}
	work, err := client.ContainerStatus(ctx, &cri.ContainerStatusRequest{ContainerId: container})
	if err != nil || work.GetStatus().GetState() != cri.ContainerState_CONTAINER_EXITED {
		return fmt.Errorf("workload was not stopped before StopPodSandbox: %v %v", work, err)
	}
	if _, err := create(ctx, client, pod, id, "during-stop", "sleep"); status.Code(err) != codes.FailedPrecondition {
		return fmt.Errorf("Create during Pod stop was not rejected: %v", err)
	}
	second := make(chan error, 1)
	go func() {
		_, err := client.StopPodSandbox(ctx, &cri.StopPodSandboxRequest{PodSandboxId: id})
		second <- err
	}()
	close(h.release)
	for _, completion := range []chan error{stopped, second} {
		if callErr, err := receive(ctx, completion); err != nil || callErr != nil {
			return fmt.Errorf("StopPodSandbox: %v %v", callErr, err)
		}
	}
	if _, err := client.RemovePodSandbox(ctx, &cri.RemovePodSandboxRequest{PodSandboxId: id}); err != nil {
		return err
	}
	if err := gate.expect(ctx, id, "run stop-pod remove-pod"); err != nil {
		return err
	}
	fmt.Println("nri-check: StopPod visibility, workload ordering and idempotence passed")
	return nil
}

func registry() (*http.Server, error) {
	listener, err := net.Listen("tcp4", "127.0.0.1:5050")
	if err != nil {
		return nil, err
	}
	server := &http.Server{Handler: http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/v2/" {
			return
		}
		kind, key, found := strings.Cut(strings.TrimPrefix(r.URL.Path, "/v2/nokos/check/"), "/")
		if !found || strings.Contains(key, "/") || (kind != "manifests" && kind != "blobs") {
			http.NotFound(w, r)
			return
		}
		data, err := os.ReadFile("/usr/share/nri-registry/v2/nokos/check/" + kind + "/" + key)
		if err != nil {
			http.NotFound(w, r)
			return
		}
		if kind == "manifests" {
			w.Header().Set("Content-Type", "application/vnd.oci.image.manifest.v1+json")
		}
		w.Header().Set("Docker-Content-Digest", fmt.Sprintf("sha256:%x", sha256.Sum256(data)))
		w.Header().Set("Content-Length", fmt.Sprint(len(data)))
		if r.Method != "HEAD" {
			_, _ = w.Write(data)
		}
	}), ReadHeaderTimeout: 2 * time.Second}
	go server.Serve(listener)
	return server, nil
}

func socketPeer(ctx context.Context, oldPID int32) (int32, error) {
	for ctx.Err() == nil {
		dialer := net.Dialer{Timeout: 200 * time.Millisecond}
		conn, err := dialer.DialContext(ctx, "unix", socket)
		if err == nil {
			raw, err := conn.(*net.UnixConn).SyscallConn()
			var creds *unix.Ucred
			if err == nil {
				err = raw.Control(func(fd uintptr) {
					creds, _ = unix.GetsockoptUcred(int(fd), unix.SOL_SOCKET, unix.SO_PEERCRED)
				})
			}
			conn.Close()
			if err == nil && creds != nil && creds.Uid == 0 && creds.Pid > 1 && creds.Pid != oldPID {
				return creds.Pid, nil
			}
		}
		time.Sleep(50 * time.Millisecond)
	}
	return 0, ctx.Err()
}

func checkSocketRetired(ctx context.Context) error {
	dir, err := os.Open(socketDir)
	if err != nil {
		return fmt.Errorf("open NRI directory after Shutdown: %w", err)
	}
	defer dir.Close() // Also releases the probe's flock on success.
	tick := time.NewTicker(50 * time.Millisecond)
	defer tick.Stop()
	for {
		pending := "socket inode still present"
		_, err := os.Lstat(socket)
		if errors.Is(err, os.ErrNotExist) {
			// Bound unlinks the inode before dropping the directory lock.
			err = unix.Flock(int(dir.Fd()), unix.LOCK_EX|unix.LOCK_NB)
			if err == nil {
				dialer := net.Dialer{Timeout: 200 * time.Millisecond}
				conn, err := dialer.DialContext(ctx, "unix", socket)
				if err == nil {
					conn.Close()
					return fmt.Errorf("NRI socket still accepts connections after Shutdown")
				}
				if !errors.Is(err, os.ErrNotExist) {
					return fmt.Errorf("dial retired NRI socket: expected ENOENT: %w", err)
				}
				return nil
			}
			if !errors.Is(err, unix.EWOULDBLOCK) {
				return fmt.Errorf("take NRI directory lock after Shutdown: %w", err)
			}
			pending = "directory lock still held"
		} else if err != nil {
			return fmt.Errorf("inspect NRI socket after Shutdown: %w", err)
		}
		select {
		case <-tick.C:
		case <-ctx.Done():
			return fmt.Errorf("%s after NRI Shutdown: %w", pending, ctx.Err())
		}
	}
}

func checkNoRequired(ctx context.Context, client cri.RuntimeServiceClient) error {
	pod := &cri.RunPodSandboxRequest{Config: podConfig("missing-required")}
	for ctx.Err() == nil {
		res, err := client.RunPodSandbox(ctx, pod)
		if status.Code(err) == codes.Unavailable && res.GetPodSandboxId() == "" {
			return nil
		}
		// The Unix disconnect can race a new RPC. Remove any successful probe.
		if id := res.GetPodSandboxId(); id != "" {
			if _, err := client.RemovePodSandbox(ctx, &cri.RemovePodSandboxRequest{PodSandboxId: id}); err != nil {
				return err
			}
		} else if err != nil {
			return err
		}
		time.Sleep(50 * time.Millisecond)
	}
	return ctx.Err()
}

func checkRestart(ctx context.Context, client cri.RuntimeServiceClient, gate stub.Stub, pid int32) error {
	pod := podConfig("restart")
	r, err := client.RunPodSandbox(ctx, &cri.RunPodSandboxRequest{Config: pod})
	if err != nil {
		return err
	}
	podID := r.GetPodSandboxId()
	c, err := create(ctx, client, pod, podID, "survivor", "sleep")
	if err != nil {
		return err
	}
	id := c.GetContainerId()
	if _, err := client.StartContainer(ctx, &cri.StartContainerRequest{ContainerId: id}); err != nil {
		return err
	}
	gate.Stop()
	if err := checkNoRequired(ctx, client); err != nil {
		return err
	}
	if err := syscall.Kill(int(pid), syscall.SIGKILL); err != nil {
		return err
	}
	nextPID, err := socketPeer(ctx, pid)
	if err != nil {
		return err
	}
	reconnected := newPlugin()
	s, err := startStub(ctx, reconnected, "nokos-gate", "00")
	if err != nil {
		return err
	}
	defer s.Stop()
	snap, err := receive(ctx, reconnected.synced)
	if err != nil || len(snap.pods) != 1 || snap.pods[0].GetId() != podID ||
		len(snap.containers) != 1 || snap.containers[0].GetId() != id ||
		snap.containers[0].GetState() != api.ContainerState_CONTAINER_RUNNING {
		return fmt.Errorf("restart snapshot missing the surviving workload: %v %v", snap, err)
	}
	if _, err := client.RemovePodSandbox(ctx, &cri.RemovePodSandboxRequest{PodSandboxId: podID}, grpc.WaitForReady(true)); err != nil {
		return err
	}
	if err := reconnected.expect(ctx, id, "stop remove"); err != nil {
		return err
	}
	fmt.Println("nri-check: required disconnect, SIGKILL recovery and re-registration passed")
	shutdown, cancel := context.WithTimeout(ctx, 10*time.Second)
	defer cancel()
	if err := syscall.Kill(int(nextPID), syscall.SIGTERM); err != nil {
		return err
	}
	if _, err := receive(shutdown, reconnected.shutdown); err != nil {
		return fmt.Errorf("graceful Plugin.Shutdown not observed: %w", err)
	}
	// nok-init restarts failures. A normal exit leaves the service stopped.
	if err := checkSocketRetired(shutdown); err != nil {
		return err
	}
	fmt.Println("nri-check: graceful Shutdown, socket removal and directory lock release passed")
	return nil
}

func run(ctx context.Context) error {
	pid, err := socketPeer(ctx, 0)
	if err != nil {
		return fmt.Errorf("NRI socket did not open: %w", err)
	}
	for path, mode := range map[string]os.FileMode{socket: 0600, socketDir: 0700} {
		info, err := os.Stat(path)
		if err != nil || info.Mode().Perm() != mode || info.Sys().(*syscall.Stat_t).Uid != 0 {
			return fmt.Errorf("wrong owner or mode on %s: %v %v", path, info, err)
		}
	}
	conn, err := grpc.NewClient("unix:///run/nok/cri.sock", grpc.WithTransportCredentials(insecure.NewCredentials()))
	if err != nil {
		return err
	}
	defer conn.Close()
	client := cri.NewRuntimeServiceClient(conn)
	if _, err := client.Version(ctx, &cri.VersionRequest{}, grpc.WaitForReady(true)); err != nil {
		return err
	}
	if err := checkNoRequired(ctx, client); err != nil {
		return err
	}

	gate := newPlugin()
	s, err := startStub(ctx, gate, "nokos-gate", "00")
	if err != nil {
		return err
	}
	defer s.Stop()
	if _, err := receive(ctx, gate.synced); err != nil {
		return err
	}
	denied, cancel := context.WithTimeout(ctx, 4*time.Second)
	defer cancel()
	if bad, err := startStub(denied, newPlugin(), "not-approved", "10"); err == nil {
		bad.Stop()
		return fmt.Errorf("unapproved plugin connected")
	}
	if duplicate, err := startStub(denied, newPlugin(), "nokos-gate", "00"); err == nil {
		duplicate.Stop()
		return fmt.Errorf("duplicate plugin index connected")
	}
	if _, err := s.UpdateContainers([]*api.ContainerUpdate{{ContainerId: "not-used"}}); err == nil {
		return fmt.Errorf("unsupported UpdateContainers succeeded")
	}
	reg, err := registry()
	if err != nil {
		return err
	}
	defer reg.Close()
	if _, err := cri.NewImageServiceClient(conn).PullImage(ctx, &cri.PullImageRequest{Image: &cri.ImageSpec{Image: image}}); err != nil {
		return fmt.Errorf("pull local image: %w", err)
	}
	pod, id, before, err := checkAdmission(ctx, client, gate)
	if err != nil {
		return err
	}
	if err := checkCancel(ctx, client, gate, pod, id); err != nil {
		return err
	}
	after, err := checkSync(ctx, client, pod, id, before)
	if err != nil {
		return err
	}
	if _, err := client.StartContainer(ctx, &cri.StartContainerRequest{ContainerId: after}); err != nil {
		return err
	}
	if err := checkPodStop(ctx, client, gate, pod, id, after); err != nil {
		return err
	}
	return checkRestart(ctx, client, s, pid)
}

func main() {
	ctx, cancel := context.WithTimeout(context.Background(), 100*time.Second)
	defer cancel()
	if err := run(ctx); err != nil {
		fmt.Fprintln(os.Stderr, "nri-check: FAILED:", err)
		os.Exit(1)
	}
	fmt.Println("nri-check: all passed")
}
