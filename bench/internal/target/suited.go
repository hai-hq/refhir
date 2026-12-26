package target

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"slices"
	"time"

	"github.com/hai-hq/refhir/bench/internal/host"
)

// refusedExit is the exit status of a reset command whose server did not start with the config.
const refusedExit = 3

// RefusedError is a server that did not start with the config it was given, such as one with a
// setting it does not know.
type RefusedError struct{ Log string }

func (e *RefusedError) Error() string { return "the server did not start with this config: " + e.Log }

// IsRefused reports whether err is a RefusedError, and gives it.
func IsRefused(err error) (*RefusedError, bool) {
	var refused *RefusedError
	ok := errors.As(err, &refused)
	return refused, ok
}

// waitStarted waits until base is ready, or until its process ends.
func waitStarted(ctx context.Context, base string, exited <-chan struct{}, limit time.Duration) error {
	ctx, cancel := context.WithCancel(ctx)
	defer cancel()
	ended := make(chan struct{})
	go func() {
		select {
		case <-exited:
			close(ended)
			cancel()
		case <-ctx.Done():
		}
	}()
	err := WaitReady(ctx, base, limit)
	select {
	case <-ended:
		return &RefusedError{}
	default:
	}
	return err
}

func startError(err error, log string) error {
	if refused, ok := IsRefused(err); ok {
		refused.Log = log
		return refused
	}
	return fmt.Errorf("%w\n%s", err, log)
}

var ignoredLine = regexp.MustCompile(`config section \[([A-Za-z0-9_.]+)\] is not one this server reads`)

// ignoredSections are the config sections a server log says the server does not read.
func ignoredSections(log string) []string {
	var out []string
	for _, m := range ignoredLine.FindAllStringSubmatch(log, -1) {
		if !slices.Contains(out, m[1]) {
			out = append(out, m[1])
		}
	}
	return out
}

// TenantBase is the address of one tenant of a server that serves many.
func (t *Target) TenantBase(base, tenant string) string {
	if tenant == "" {
		return base
	}
	return base + "/t/" + tenant
}

// ForTenant is the target as one tenant sees it: the same machines, with the tenant's addresses.
func (t *Target) ForTenant(tenant string) *Target {
	if tenant == "" {
		return t
	}
	each := *t
	each.Primary = t.TenantBase(t.Primary, tenant)
	each.Replicas = make([]string, len(t.Replicas))
	for i, base := range t.Replicas {
		each.Replicas[i] = t.TenantBase(base, tenant)
	}
	return &each
}

// EnsureTenants creates the tenants the server is to serve. A tenant that is there already stays.
func (t *Target) EnsureTenants(ctx context.Context) error {
	for _, name := range t.Tenants {
		body, _ := json.Marshal(map[string]string{"name": name})
		req, err := http.NewRequestWithContext(ctx, http.MethodPost, t.Primary+"/admin/tenants", bytes.NewReader(body))
		if err != nil {
			return err
		}
		req.Header.Set("Content-Type", "application/json")
		req.Header.Set("Authorization", "Bearer "+t.AdminToken)
		resp, err := http.DefaultClient.Do(req)
		if err != nil {
			return err
		}
		text, _ := io.ReadAll(io.LimitReader(resp.Body, 512))
		resp.Body.Close()
		if resp.StatusCode != http.StatusOK && resp.StatusCode != http.StatusCreated {
			return fmt.Errorf("create the tenant %s: HTTP %d: %s", name, resp.StatusCode, text)
		}
		if err := WaitReady(ctx, t.TenantBase(t.Primary, name), 3*time.Minute); err != nil {
			return err
		}
	}
	return nil
}

// Status is the status of a GET to the primary, or 0 when there is no answer.
func (t *Target) Status(ctx context.Context, path string) int {
	ctx, cancel := context.WithTimeout(ctx, 10*time.Second)
	defer cancel()
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, t.Primary+path, nil)
	if err != nil {
		return 0
	}
	if token, err := t.Token(ctx); err == nil && token != "" {
		req.Header.Set("Authorization", "Bearer "+token)
	}
	if t.ClusterSecret != "" {
		req.Header.Set("x-refhir-cluster-secret", t.ClusterSecret)
	}
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		return 0
	}
	resp.Body.Close()
	return resp.StatusCode
}

// Restart stops the primary and starts it again on the same database, with SIGKILL when hard. It
// returns when the primary is ready again.
func (t *Target) Restart(ctx context.Context, hard bool) error {
	if t.local != nil {
		return t.local.restart(ctx, t.Primary, hard)
	}
	if t.restart == "" {
		return fmt.Errorf("give --restart (bench/infra/restart.sh) to restart a remote server")
	}
	mode := "soft"
	if hard {
		mode = "hard"
	}
	cmd := exec.CommandContext(ctx, "sh", "-c", t.restart)
	cmd.Stdout, cmd.Stderr = os.Stdout, os.Stderr
	cmd.Env = append(os.Environ(), "BENCH_RESTART="+mode)
	if err := cmd.Run(); err != nil {
		return fmt.Errorf("--restart: %w", err)
	}
	return WaitReady(ctx, t.Primary, 10*time.Minute)
}

// Disks is the size of the folders each machine reports, by role and name: the database, and the
// search index when there is one.
func (t *Target) Disks(ctx context.Context) map[string]map[string]int64 {
	out := map[string]map[string]int64{}
	if t.local != nil {
		sizes := map[string]int64{"search": host.DirBytes(filepath.Join(t.local.dir, "search"))}
		if t.local.sqlite != "" {
			sizes["database"] = host.DirBytes(filepath.Dir(t.local.sqlite)) - sizes["search"]
		}
		out["server"] = sizes
		return out
	}
	for role, address := range t.Hosts {
		var got map[string]int64
		if getJSON(ctx, address+"/disks", &got) == nil && len(got) > 0 {
			out[role] = got
		}
	}
	return out
}

// Health is the verbose /healthz of the primary, or nil.
func (t *Target) Health(ctx context.Context) json.RawMessage { return t.health(ctx, t.Primary) }
