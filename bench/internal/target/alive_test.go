package target

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/hai-hq/refhir/bench/internal/load"
	"github.com/hai-hq/refhir/bench/internal/run"
)

// fakeServer answers like ReFHIR until it has served `lives` reads, and then stops: its listener
// and its connections close, as when the kernel kills the process.
type fakeServer struct {
	*httptest.Server
	reads atomic.Int64
	lives int64
	once  sync.Once
	dead  atomic.Bool
}

func newFakeServer(lives int64) *fakeServer {
	f := &fakeServer{lives: lives}
	f.Server = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if f.dead.Load() {
			if conn, _, err := http.NewResponseController(w).Hijack(); err == nil {
				conn.Close()
			}
			return
		}
		if r.URL.Path != "/readyz" && f.reads.Add(1) >= f.lives {
			f.die()
		}
		w.Header().Set("Content-Type", "application/fhir+json")
		fmt.Fprint(w, `{"resourceType":"Patient","id":"1"}`)
	}))
	return f
}

func (f *fakeServer) die() {
	f.once.Do(func() {
		f.dead.Store(true)
		f.Listener.Close()
		go f.CloseClientConnections()
	})
}

// fakeHostd reports the refhir process while the server runs.
func fakeHostd(server *fakeServer) *httptest.Server {
	return httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		out := map[string]run.Process{}
		if !server.dead.Load() {
			out["refhir"] = run.Process{PID: 42}
		}
		_ = json.NewEncoder(w).Encode(out)
	}))
}

func read(base string) func(context.Context, int64) load.Result {
	client := &http.Client{Timeout: 2 * time.Second}
	return func(ctx context.Context, _ int64) load.Result {
		res := load.Result{Op: "read Patient", Class: "read"}
		req, _ := http.NewRequestWithContext(ctx, http.MethodGet, base+"/Patient/1", nil)
		resp, err := client.Do(req)
		if err != nil {
			res.Err = err.Error()
			return res
		}
		resp.Body.Close()
		if res.Status = resp.StatusCode; res.Status != http.StatusOK {
			res.Err = fmt.Sprintf("HTTP %d", res.Status)
		}
		return res
	}
}

// measure runs cells on the target, as rest and sync do, until the cells are done or the server is
// down.
func measure(ctx context.Context, tg *Target, r *run.Run, dir string, cells int) error {
	for i := 1; i <= cells; i++ {
		rec, err := load.Run(ctx, load.Plan{Rate: 200, Window: 250 * time.Millisecond, Drain: 3 * time.Second, Do: read(tg.Primary)}, nil)
		if err != nil {
			return Stopped(r, dir, err)
		}
		c := &run.Cell{Name: "search", Workload: "search", Repeat: i, Ops: rec.Ops()}
		if err := Record(ctx, tg, r, dir, c); err != nil {
			return Stopped(r, dir, fmt.Errorf("search: %w", err))
		}
	}
	return r.Save(dir)
}

func TestADeadServerStopsTheRun(t *testing.T) {
	AliveWait = 300 * time.Millisecond
	defer func() { AliveWait = 2 * time.Minute }()
	for _, withHostd := range []bool{true, false} {
		t.Run(fmt.Sprintf("hostd=%v", withHostd), func(t *testing.T) {
			// A cell holds 50 reads, so the server stops in the middle of the second cell.
			server := newFakeServer(70)
			defer server.Close()
			tg := &Target{Backend: Postgres, Primary: server.URL}
			if withHostd {
				hostd := fakeHostd(server)
				defer hostd.Close()
				tg.Hosts = map[string]string{"server": hostd.URL, "load": "http://127.0.0.1:1"}
			}
			r, dir, err := run.New(t.TempDir(), "rest", "small-postgres")
			if err != nil {
				t.Fatal(err)
			}
			err = measure(context.Background(), tg, r, dir, 5)
			if !IsDown(err) {
				t.Fatalf("the run ends with a DownError, and got %v", err)
			}
			got, err := run.Load(dir)
			if err != nil {
				t.Fatal(err)
			}
			if len(got.Cells) != 2 {
				t.Fatalf("the run holds the cell before the stop and the cell of the stop, and got %d cells", len(got.Cells))
			}
			if got.Cells[0].Problem != "" || !strings.Contains(got.Cells[1].Problem, "the server stopped") {
				t.Fatalf("only the second cell has a problem: %q, %q", got.Cells[0].Problem, got.Cells[1].Problem)
			}
			if withHostd && !strings.Contains(got.Cells[1].Problem, "the refhir process on the server machine ended") {
				t.Fatalf("hostd says the process ended: %q", got.Cells[1].Problem)
			}
			if len(got.Measured()) != 1 {
				t.Fatalf("one cell is a result, and got %d", len(got.Measured()))
			}
			if !got.Unfinished || !strings.Contains(got.StopReason, "the server stopped during cell search") {
				t.Fatalf("the run is unfinished, with the reason: %v %q", got.Unfinished, got.StopReason)
			}
			if !hasProblem(got.Problems, "cell search #2 is not a result") || !hasProblem(got.Problems, "the run stopped before its end") {
				t.Fatalf("the problems name the cell and the stop: %q", got.Problems)
			}
		})
	}
}

func TestAServerThatAnswersErrorsKeepsRunning(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/readyz" {
			w.WriteHeader(http.StatusInternalServerError)
		}
	}))
	defer server.Close()
	tg := &Target{Backend: SQLite, Primary: server.URL}
	r, dir, err := run.New(t.TempDir(), "rest", "")
	if err != nil {
		t.Fatal(err)
	}
	if err := measure(context.Background(), tg, r, dir, 2); err != nil {
		t.Fatal(err)
	}
	got, err := run.Load(dir)
	if err != nil {
		t.Fatal(err)
	}
	if got.Unfinished || len(got.Measured()) != 2 {
		t.Fatalf("a server that answers with errors is measured: unfinished %v, %d results", got.Unfinished, len(got.Measured()))
	}
}

func TestFailed(t *testing.T) {
	op := func(errors, wrong, shed int64) *run.Cell {
		return &run.Cell{Ops: map[string]*run.Op{"read": {Errors: errors, Wrong: wrong, Shed: shed}}}
	}
	for _, tc := range []struct {
		cell *run.Cell
		want bool
	}{
		{op(0, 0, 0), false},
		{op(5, 2, 3), false}, // wrong answers and 503s are answers
		{op(6, 2, 3), true},
		{&run.Cell{}, true}, // no requests prove nothing
	} {
		if got := Failed(tc.cell); got != tc.want {
			t.Errorf("Failed(%+v) = %v", tc.cell.Ops, got)
		}
	}
}

func TestStoppedKeepsTheCells(t *testing.T) {
	r, dir, err := run.New(t.TempDir(), "sync", "small-sqlite")
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(filepath.Base(dir), "-sync-small-sqlite") {
		t.Fatalf("the folder names the setup: %s", dir)
	}
	r.Cells = append(r.Cells, &run.Cell{Name: "s1", Repeat: 1})
	if err := r.Checkpoint(dir); err != nil {
		t.Fatal(err)
	}
	if _, err := os.Stat(filepath.Join(dir, "run.json.tmp")); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("the temporary file is renamed: %v", err)
	}
	stop := errors.New("signal: terminated")
	if err := Stopped(r, dir, stop); err != stop {
		t.Fatalf("Stopped returns the error: %v", err)
	}
	got, err := run.Load(dir)
	if err != nil {
		t.Fatal(err)
	}
	if !got.Unfinished || got.StopReason != stop.Error() || len(got.Cells) != 1 {
		t.Fatalf("got %+v", got)
	}
}

func hasProblem(problems []string, part string) bool {
	for _, p := range problems {
		if strings.Contains(p, part) {
			return true
		}
	}
	return false
}
