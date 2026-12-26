package target

import (
	"context"
	"slices"
	"testing"
	"time"
)

func TestIgnoredSections(t *testing.T) {
	log := `WARN config section [events] is not one this server reads and is ignored
INFO listening
WARN config section [search.tantivy] is not one this server reads and is ignored
WARN config section [events] is not one this server reads and is ignored`
	if got := ignoredSections(log); !slices.Equal(got, []string{"events", "search.tantivy"}) {
		t.Fatalf("got %v", got)
	}
	if got := ignoredSections("INFO listening"); got != nil {
		t.Fatalf("got %v", got)
	}
}

func TestForTenant(t *testing.T) {
	base := &Target{Primary: "http://p:8080", Replicas: []string{"http://r1:8080"}}
	if base.ForTenant("") != base {
		t.Fatal("no tenant is the target itself")
	}
	got := base.ForTenant("t1")
	if got.Primary != "http://p:8080/t/t1" || got.Replicas[0] != "http://r1:8080/t/t1" || base.Replicas[0] != "http://r1:8080" {
		t.Fatalf("got %+v, and the base is %+v", got, base)
	}
}

func TestWaitStartedSeesAnExit(t *testing.T) {
	exited := make(chan struct{})
	close(exited)
	err := waitStarted(context.Background(), "http://127.0.0.1:1", exited, 30*time.Second)
	if _, ok := IsRefused(err); !ok {
		t.Fatalf("a server that ended is refused: %v", err)
	}
	if refused, _ := IsRefused(startError(err, "unknown field `x`")); refused.Log != "unknown field `x`" {
		t.Fatalf("the log goes with the error: %+v", refused)
	}
}
