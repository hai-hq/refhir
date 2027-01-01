package target

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"time"

	"github.com/hai-hq/refhir/bench/internal/run"
)

// AliveWait is how long a server that still runs may take to answer /readyz after a cell.
var AliveWait = 2 * time.Minute

// DownError is a server that stopped during a cell. The run stops, since every later cell would
// measure only refused connections.
type DownError struct {
	Cell   string
	Reason string
}

func (e *DownError) Error() string {
	return fmt.Sprintf("the server stopped during cell %s: %s", e.Cell, e.Reason)
}

// IsDown reports whether err is a DownError.
func IsDown(err error) bool {
	var down *DownError
	return errors.As(err, &down)
}

// Down says why the server no longer answers, or is empty when it does. hostd reports the process
// state of a remote server, and /readyz the rest.
func (t *Target) Down(ctx context.Context) string {
	if ctx.Err() != nil {
		return ""
	}
	if t.local != nil {
		for i, exited := range t.local.exits {
			select {
			case <-exited:
				return fmt.Sprintf("the %s process ended", t.local.names[i])
			default:
			}
		}
	}
	for role, address := range t.Hosts {
		if role != "server" && !strings.HasPrefix(role, "replica") {
			continue
		}
		// A hostd that does not answer proves nothing: /readyz decides.
		var got map[string]run.Process
		if err := getJSON(ctx, address+"/processes", &got); err != nil {
			continue
		}
		if _, ok := got["refhir"]; !ok {
			return fmt.Sprintf("the refhir process on the %s machine ended", role)
		}
	}
	for _, base := range append([]string{t.Primary}, t.Replicas...) {
		if err := WaitReady(ctx, base, AliveWait); err != nil && ctx.Err() == nil {
			return err.Error()
		}
	}
	return ""
}

// Failed reports whether a cell had requests that got no answer from the server. A cell with no
// requests counts as failed, since nothing in it shows that the server answered.
func Failed(c *run.Cell) bool {
	if len(c.Ops) == 0 {
		return true
	}
	for _, op := range c.Ops {
		if op.Errors > op.Wrong+op.Shed {
			return true
		}
	}
	return false
}

// Record adds a finished cell to the run and writes run.json to dir, when dir is not empty. After a
// cell with failures it checks that the server still runs. When it does not, the cell gets the
// problem, and Record returns a DownError.
func Record(ctx context.Context, t *Target, r *run.Run, dir string, c *run.Cell) error {
	r.Cells = append(r.Cells, c)
	var down error
	if Failed(c) {
		if why := t.Down(ctx); why != "" {
			c.Problem = "the server stopped: " + why
			down = &DownError{Cell: c.Name, Reason: why}
		}
	}
	if dir != "" {
		if err := r.Checkpoint(dir); err != nil {
			return err
		}
	}
	return down
}

// Stopped writes run.json as a run that err stopped, and returns err.
func Stopped(r *run.Run, dir string, err error) error {
	if serr := r.Stop(dir, err.Error()); serr != nil {
		return errors.Join(err, serr)
	}
	fmt.Fprintln(os.Stderr, "the run stopped: wrote", filepath.Join(dir, "run.json"))
	return err
}

// BackendName is the backend a run uses: the flag with --local, else the targets file, else
// BENCH_BACKEND.
func (o *Options) BackendName() string {
	if o.Local {
		return o.Backend
	}
	var t struct {
		Backend string `json:"backend"`
	}
	if data, err := os.ReadFile(o.Targets); err == nil && json.Unmarshal(data, &t) == nil && t.Backend != "" {
		return t.Backend
	}
	return os.Getenv("BENCH_BACKEND")
}

// Tag names the machines of a run for its folder: the setup and the backend. The setup comes from
// the flag, then the targets file, then BENCH_SETUP.
func (o *Options) Tag(t *Target, setup string) string {
	backend := o.BackendName()
	if t != nil {
		backend = t.Backend
		if setup == "" {
			setup = t.Setup
		}
	}
	if setup == "" {
		setup = os.Getenv("BENCH_SETUP")
	}
	return run.Tag(setup, backend)
}
