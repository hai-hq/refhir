package run

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestTag(t *testing.T) {
	for _, tc := range []struct{ setup, backend, want string }{
		{"", "sqlite", "sqlite"},
		{"small-sqlite", "sqlite", "small-sqlite"},
		{"small-postgres", "postgres", "small-postgres"},
		{"small-postgres", "postgres-replicas", "small-postgres-postgres-replicas"},
		{"medium-two", "postgres", "medium-two-postgres"},
		{"medium-one", "", "medium-one"},
		{"", "", ""},
	} {
		if got := Tag(tc.setup, tc.backend); got != tc.want {
			t.Errorf("Tag(%q, %q) = %q, want %q", tc.setup, tc.backend, got, tc.want)
		}
	}
}

func TestNewNamesTheSetup(t *testing.T) {
	results := t.TempDir()
	sqlite, _, err := New(results, "rest", "small-sqlite")
	if err != nil {
		t.Fatal(err)
	}
	postgres, _, err := New(results, "rest", "Small Postgres/")
	if err != nil {
		t.Fatal(err)
	}
	plain, _, err := New(results, "rest", "")
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(sqlite.ID, "-rest-small-sqlite-") || !strings.Contains(postgres.ID, "-rest-small-postgres-") {
		t.Fatalf("the names hold the setup: %s, %s", sqlite.ID, postgres.ID)
	}
	if strings.Contains(plain.ID, "--") || sqlite.ID == postgres.ID {
		t.Fatalf("the names differ and have no empty part: %s, %s, %s", sqlite.ID, postgres.ID, plain.ID)
	}
}

func TestARunIsUnfinishedUntilSave(t *testing.T) {
	r, dir, err := New(t.TempDir(), "rest", "sqlite")
	if err != nil {
		t.Fatal(err)
	}
	r.Cells = append(r.Cells, &Cell{Name: "search", Repeat: 1}, &Cell{Name: "search", Repeat: 2, Problem: "the server stopped"})
	if err := r.Checkpoint(dir); err != nil {
		t.Fatal(err)
	}
	got, err := Load(dir)
	if err != nil {
		t.Fatal(err)
	}
	if !got.Unfinished || !has(got.Problems, "the run is not finished") || !has(got.Problems, "cell search #2 is not a result: the server stopped") {
		t.Fatalf("a checkpoint is unfinished, and lists the cell's problem: %v %q", got.Unfinished, got.Problems)
	}
	if n := len(got.Measured()); n != 1 || len(got.Cells) != 2 {
		t.Fatalf("one of the two cells is a result, and got %d", n)
	}
	if err := r.Stop(dir, "signal: terminated"); err != nil {
		t.Fatal(err)
	}
	if got, _ = Load(dir); !has(got.Problems, "the run stopped before its end: signal: terminated") {
		t.Fatalf("a stopped run gives its reason: %q", got.Problems)
	}
	if err := r.Save(dir); err != nil {
		t.Fatal(err)
	}
	if got, _ = Load(dir); got.Unfinished || got.StopReason != "" || has(got.Problems, "finished") {
		t.Fatalf("a saved run is finished: %+v", got)
	}
	if _, err := os.Stat(filepath.Join(dir, "run.json.tmp")); !os.IsNotExist(err) {
		t.Fatalf("no temporary file stays: %v", err)
	}
}

func has(problems []string, part string) bool {
	for _, p := range problems {
		if strings.Contains(p, part) {
			return true
		}
	}
	return false
}
