package infra

import (
	"crypto/sha256"
	"encoding/hex"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

const settings = `{"scale": "S", "synthea": "3.3.0", "seed": 1}`

// fakeData is the part of the data tool that `s3.sh dataset` uses. It logs each prepare.
const fakeData = `#!/usr/bin/env bash
set -euo pipefail
cmd=$1 check='' dir='' backends=''
shift
while [ $# -gt 0 ]; do
  case "$1" in --check) check=1; shift ;; --dir) dir=$2; shift 2 ;; --backends) backends=$2; shift 2 ;; *) shift ;; esac
done
[ "$cmd" = prepare ] || exit 0
echo "prepare${check:+ --check} $backends" >> "$BENCH_DIR/prepare.log"
for backend in ${backends//,/ }; do
  file=refhir.sqlite
  [ "$backend" = sqlite ] || file=refhir.dump
  if [ -n "$check" ]; then [ -e "$dir/$file" ] || { echo "open $dir/$file: no such file" >&2; exit 1; }; continue; fi
  echo "$backend of $BENCH_REFHIR_COMMIT" > "$dir/$file"
  echo '{}' > "$dir/load-$backend.json"
  sha256sum "$BENCH_DIR/refhir-packages.bundle" | cut -d' ' -f1 | tr -d '\n' > "$dir/$file.packages"
done
`

type datasetEnv struct {
	*s3Env
	packages string
}

func newDatasetEnv(t *testing.T) *datasetEnv {
	t.Helper()
	e := &datasetEnv{s3Env: newS3Env(t)}
	bin := filepath.Join(e.dir, "bin")
	for name, script := range map[string]string{
		filepath.Join(bin, "apt-get"):    "#!/bin/sh\n",
		filepath.Join(bin, "systemctl"):  "#!/bin/sh\n",
		filepath.Join(e.dir, "build.sh"): "#!/bin/sh\necho '" + settings + "'\n",
		filepath.Join(e.dir, "refhir"):   "#!/bin/sh\necho 'refhir 0.2.1'\n",
		filepath.Join(e.dir, "data"):     fakeData,
	} {
		must(t, os.WriteFile(name, []byte(script), 0o755))
	}
	bundle := []byte("packages")
	must(t, os.WriteFile(filepath.Join(e.dir, "refhir-packages.bundle"), bundle, 0o644))
	sum := sha256.Sum256(bundle)
	e.packages = hex.EncodeToString(sum[:])

	synthea := filepath.Join(e.bucket, "bench", "datasets", "synthea", "S", "3.3.0-seed-1")
	must(t, os.MkdirAll(filepath.Join(synthea, "shard-0000"), 0o755))
	for name, text := range map[string]string{"settings.json": settings, "manifest.json": `{"version": 1}`, "shard-0000/a.json": "{}"} {
		must(t, os.WriteFile(filepath.Join(synthea, name), []byte(text), 0o644))
	}
	sums, err := exec.Command("bash", "-c", `cd "$1" && find . -type f -printf '%P\0' | sort -z | xargs -0 sha256sum`, "-", synthea).Output()
	must(t, err)
	must(t, os.WriteFile(filepath.Join(synthea, "SHA256SUMS"), sums, 0o644))
	return e
}

func (e *datasetEnv) dataset(commit string, args ...string) (string, error) {
	cmd := exec.Command("bash", append([]string{"s3.sh", "dataset", "S"}, args...)...)
	cmd.Env = append(e.env, "BENCH_REFHIR_COMMIT="+commit, "SUDO_USER=")
	out, err := cmd.CombinedOutput()
	return string(out), err
}

func (e *datasetEnv) key(commit string) string {
	return filepath.Join(e.bucket, "bench", "datasets", "prepared", "S", "0.2.1-"+commit[:12], e.packages)
}

func (e *datasetEnv) prepares(t *testing.T) string {
	t.Helper()
	log, _ := os.ReadFile(filepath.Join(e.dir, "prepare.log"))
	if err := os.Remove(filepath.Join(e.dir, "prepare.log")); err != nil && !os.IsNotExist(err) {
		t.Fatal(err)
	}
	return strings.TrimSpace(string(log))
}

// The load machine of the D-0 run kept the files of a prepare with another build, without their
// databases. The setup then checked a SQLite file that was not there.
func TestDatasetDiscardsThePrepareFilesOfAnotherBuild(t *testing.T) {
	e := newDatasetEnv(t)
	set := filepath.Join(e.dir, "dataset")
	must(t, os.MkdirAll(set, 0o755))
	for name, text := range map[string]string{
		"settings.json": settings, "load-sqlite.json": "{}", "load-postgres.json": "{}",
		"refhir.sqlite.packages": e.packages, "refhir.dump.packages": e.packages,
	} {
		must(t, os.WriteFile(filepath.Join(set, name), []byte(text), 0o644))
	}
	commit := "89f56585ae3ed2130e309177d1f7bd6b877f09a7"

	if out, err := e.dataset(commit, "--backends", "postgres"); err != nil {
		t.Fatalf("%v\n%s", err, out)
	}
	if got := e.prepares(t); got != "prepare postgres" {
		t.Fatalf("a Postgres setup prepares Postgres only, and ran %q", got)
	}
	for _, name := range []string{"refhir.sqlite.packages", "load-sqlite.json", "refhir.dump"} {
		if _, err := os.Stat(filepath.Join(set, name)); err == nil {
			t.Errorf("%s is still on the load machine", name)
		}
	}
	sums, _ := os.ReadFile(filepath.Join(e.key(commit), "SHA256SUMS"))
	if !strings.Contains(string(sums), "  refhir.dump\n") || strings.Contains(string(sums), "refhir.sqlite") {
		t.Fatalf("the key lists:\n%s", sums)
	}
	if key, _ := os.ReadFile(filepath.Join(e.dir, "prepared.key")); !strings.Contains(string(key), "0.2.1-"+commit[:12]) {
		t.Fatalf("prepared.key is %q", key)
	}

	if out, err := e.dataset(commit, "--backends", "postgres"); err != nil {
		t.Fatalf("%v\n%s", err, out)
	}
	if got := e.prepares(t); got != "" {
		t.Fatalf("a complete key is used as it is, and the setup ran %q", got)
	}

	if out, err := e.dataset(commit, "--backends", "sqlite,postgres"); err != nil {
		t.Fatalf("%v\n%s", err, out)
	}
	if got := e.prepares(t); got != "prepare sqlite" {
		t.Fatalf("the key has Postgres, so only SQLite is prepared, and the setup ran %q", got)
	}
	more, _ := os.ReadFile(filepath.Join(e.key(commit), "SHA256SUMS"))
	for _, line := range strings.Split(strings.TrimSpace(string(sums)), "\n") {
		if !strings.Contains(string(more), line+"\n") {
			t.Errorf("the key lost the line %q:\n%s", line, more)
		}
	}
	if !strings.Contains(string(more), "  refhir.sqlite\n") {
		t.Fatalf("the key lists:\n%s", more)
	}

	other := "c2f7342aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
	if out, err := e.dataset(other, "--backends", "postgres"); err != nil || !strings.Contains(out, "removing them") {
		t.Fatalf("%v\n%s", err, out)
	}
	if got := e.prepares(t); got != "prepare postgres" {
		t.Fatalf("another build prepares again, and ran %q", got)
	}
}
