package main

import (
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func exists(t *testing.T, path string) bool {
	t.Helper()
	_, err := os.Stat(path)
	if err != nil && !errors.Is(err, os.ErrNotExist) {
		t.Fatal(err)
	}
	return err == nil
}

func snapshot(path string) error { return os.WriteFile(path, []byte("database"), 0o644) }

// A database that fails only the check against manifest.json is kept, so that no new load is needed.
func TestSaveKeepsTheDatabaseWhenTheCheckFails(t *testing.T) {
	out := filepath.Join(t.TempDir(), "refhir.sqlite")
	err := save(out, "r4-fixture", errors.New("a case expects 36 matches, and the server gives 131516"), snapshot)
	if err == nil || !strings.Contains(err.Error(), out) || !strings.Contains(err.Error(), "--check") {
		t.Fatalf("the error does not say where the database is: %v", err)
	}
	for _, path := range []string{out, out + ".packages", out + ".unchecked"} {
		if !exists(t, path) {
			t.Errorf("no %s", path)
		}
	}
}

func TestSaveAndCheckedClearTheMark(t *testing.T) {
	dir := t.TempDir()
	out := filepath.Join(dir, "refhir.sqlite")
	manifest := filepath.Join(dir, "manifest.json")
	if err := os.WriteFile(out+".unchecked", nil, 0o644); err != nil {
		t.Fatal(err)
	}
	if err := save(out, "r4-fixture", nil, snapshot); err != nil {
		t.Fatal(err)
	}
	if exists(t, out+".unchecked") {
		t.Error("a checked database is still marked unchecked")
	}
	if data, _ := os.ReadFile(out + ".packages"); string(data) != "r4-fixture" {
		t.Errorf("out.packages holds %q", data)
	}

	// s3.sh keeps a database whose out.packages is newer than manifest.json.
	if err := os.WriteFile(manifest, nil, 0o644); err != nil {
		t.Fatal(err)
	}
	for path, age := range map[string]time.Duration{out + ".packages": 2 * time.Hour, manifest: time.Hour} {
		then := time.Now().Add(-age)
		if err := os.Chtimes(path, then, then); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.WriteFile(out+".unchecked", nil, 0o644); err != nil {
		t.Fatal(err)
	}
	if err := checked(out); err != nil {
		t.Fatal(err)
	}
	if exists(t, out+".unchecked") {
		t.Error("checked did not clear the mark")
	}
	packages, _ := os.Stat(out + ".packages")
	written, _ := os.Stat(manifest)
	if !packages.ModTime().After(written.ModTime()) {
		t.Error("out.packages is not newer than manifest.json")
	}
}
