package host

import (
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
)

func TestRedact(t *testing.T) {
	in := "postgres_url = \"postgresql://refhir:hunter2@db:5432/refhir\"\nadmin_token = \"abc\"\nbind = \"0.0.0.0:80\"\n"
	out := Redact(in)
	if strings.Contains(out, "hunter2") || strings.Contains(out, "abc") || !strings.Contains(out, "0.0.0.0:80") {
		t.Errorf("redacted:\n%s", out)
	}
	got := RedactFlags([]string{"--postgres", "host=db password=hunter2 user=u", "--smart-dcr-token", "abc", "--oidc-secret=xyz", "--bind", ":80"})
	want := []string{"--postgres", "host=db password=REDACTED user=u", "--smart-dcr-token", "REDACTED", "--oidc-secret=REDACTED", "--bind", ":80"}
	if !reflect.DeepEqual(got, want) {
		t.Errorf("flags: %q", got)
	}
}

func TestUsageOfThisProcess(t *testing.T) {
	p, ok := Usage(os.Getpid())
	if !ok || p.RSSBytes < 1<<20 {
		t.Fatalf("usage: %+v %v", p, ok)
	}
	if _, ok := Usage(1 << 30); ok {
		t.Error("a process that is not there was found")
	}
	if s := psTime("1-02:03:04.50"); s != 93784.5 {
		t.Errorf("psTime: %v", s)
	}
}

// The runs record synchronous=FULL for SQLite because ReFHIR leaves it at SQLite's default. If the
// server starts to set it, SQLite() must record what it sets. bulk.rs is only for `refhir import`,
// which restores the setting before a server can open the file.
func TestRefhirSetsNoSynchronous(t *testing.T) {
	files, err := filepath.Glob("../../../crates/sqlite/src/*.rs")
	if err != nil || len(files) == 0 {
		t.Skip("the ReFHIR source is not here")
	}
	for _, file := range files {
		if filepath.Base(file) == "bulk.rs" {
			continue
		}
		data, err := os.ReadFile(file)
		if err != nil {
			t.Fatal(err)
		}
		text := strings.ToLower(string(data))
		// The published-timestamp write runs at NORMAL for one statement; data commits keep FULL.
		if start := strings.Index(text, "fn advance_published_ts"); start >= 0 {
			end := strings.Index(text[start:], "\n    fn ")
			if end < 0 {
				t.Fatalf("%s: cannot find the end of advance_published_ts", file)
			}
			text = text[:start] + text[start+end:]
		}
		if strings.Contains(text, "pragma synchronous") {
			t.Errorf("%s sets synchronous: record it in SQLite()", file)
		}
	}
}

func TestParseStat(t *testing.T) {
	line := func(state string) string {
		return "42 (a (b) c) " + state + " 7 42 42 0 -1 4194560 0 0 0 0 300 100 50 50 20 0 4 0 100 1000000 25 1 1 1 1"
	}
	s, ok := parseStat(line("S"))
	if !ok || s.name != "a (b) c" || s.ppid != 7 || s.own != 4 || s.children != 1 || s.rss == 0 {
		t.Errorf("%+v %v", s, ok)
	}
	if _, ok := parseStat(line("Z")); ok {
		t.Error("a process that has ended is reported as a running one")
	}
}
