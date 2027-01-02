package infra

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

// fakeAWS is the part of the aws CLI that s3.sh uses, over a folder.
const fakeAWS = `#!/usr/bin/env bash
set -euo pipefail
where() { case "$1" in s3://*) echo "$FAKE_S3/${1#s3://}" ;; *) echo "$1" ;; esac; }
case "$1 $2" in
  "s3api list-objects-v2")
    shift 2
    while [ $# -gt 0 ]; do case "$1" in --bucket) bucket=$2; shift 2 ;; --prefix) prefix=$2; shift 2 ;; *) shift ;; esac; done
    if [ -e "$FAKE_S3/$bucket/$prefix" ]; then echo "$prefix"; else echo None; fi ;;
  "s3 cp") to=$(where "$4"); mkdir -p "$(dirname "$to")"; cp "$(where "$3")" "$to" ;;
  "s3 sync")
    from=$(where "$3") to=$(where "$4") skip=' '
    shift 4
    while [ $# -gt 0 ]; do case "$1" in --exclude) skip+="$2 "; shift 2 ;; *) shift ;; esac; done
    mkdir -p "$to"
    for file in "$from"/*; do
      case "$skip" in *" $(basename "$file") "*) continue ;; esac
      cp -r "$file" "$to/"
    done ;;
  *) echo "fake aws: $*" >&2; exit 2 ;;
esac
`

type s3Env struct {
	dir, bucket string
	env         []string
}

func newS3Env(t *testing.T) *s3Env {
	t.Helper()
	for _, tool := range []string{"bash", "jq"} {
		if _, err := exec.LookPath(tool); err != nil {
			t.Skipf("no %s", tool)
		}
	}
	e := &s3Env{dir: t.TempDir()}
	bin := filepath.Join(e.dir, "bin")
	e.bucket = filepath.Join(e.dir, "s3", "research")
	must(t, os.MkdirAll(bin, 0o755))
	must(t, os.MkdirAll(e.bucket, 0o755))
	must(t, os.WriteFile(filepath.Join(bin, "aws"), []byte(fakeAWS), 0o755))
	must(t, os.WriteFile(filepath.Join(e.dir, "machine.env"), []byte("BENCH_BUCKET=research\n"), 0o644))
	e.env = append(os.Environ(), "PATH="+bin+":"+os.Getenv("PATH"), "BENCH_DIR="+e.dir, "FAKE_S3="+filepath.Join(e.dir, "s3"))
	return e
}

// folder makes a results folder whose run.json has the id and start time given.
func (e *s3Env) folder(t *testing.T, machine, name, started string) string {
	t.Helper()
	dir := filepath.Join(e.dir, machine, "results", name)
	must(t, os.MkdirAll(dir, 0o755))
	if started != "" {
		run := `{"id": "` + name + `", "started_at": "` + started + `", "cells": []}`
		must(t, os.WriteFile(filepath.Join(dir, "run.json"), []byte(run), 0o644))
	}
	must(t, os.WriteFile(filepath.Join(dir, "parity.json"), []byte(machine), 0o644))
	return dir
}

func (e *s3Env) results(folder string) (string, error) {
	cmd := exec.Command("bash", "s3.sh", "results", folder)
	cmd.Env = e.env
	out, err := cmd.CombinedOutput()
	return string(out), err
}

func TestResultsRefusesAnotherRunsKey(t *testing.T) {
	e := newS3Env(t)
	name := "2026-12-30-rest-6da3a14"
	key := filepath.Join(e.bucket, "bench", "results", name)
	first := e.folder(t, "sqlite", name, "2026-12-30T08:00:00Z")
	if out, err := e.results(first); err != nil {
		t.Fatalf("the first upload: %v\n%s", err, out)
	}
	if out, err := e.results(first); err != nil {
		t.Fatalf("the same run uploads again: %v\n%s", err, out)
	}
	for what, started := range map[string]string{"another run": "2026-12-30T09:00:00Z", "no run.json": ""} {
		other := e.folder(t, "postgres-"+what, name, started)
		out, err := e.results(other)
		if err == nil || !strings.Contains(out, "holds another run") {
			t.Fatalf("%s: the upload is refused, and got %v:\n%s", what, err, out)
		}
	}
	if got, _ := os.ReadFile(filepath.Join(key, "parity.json")); string(got) != "sqlite" {
		t.Fatalf("the key keeps the first run's files, and holds %q", got)
	}
}

func must(t *testing.T, err error) {
	t.Helper()
	if err != nil {
		t.Fatal(err)
	}
}
