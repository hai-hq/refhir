package target

import (
	"context"
	"errors"
	"net"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"testing"

	refhir "github.com/hai-hq/refhir/clients/go"
)

// lanAddress is an IPv4 address of this machine that is not loopback, as a load machine has on
// its private network. CI runs the server and the load on one machine, where loopback hides a
// receiver that only listens on 127.0.0.1.
func lanAddress(t *testing.T) string {
	t.Helper()
	addrs, err := net.InterfaceAddrs()
	if err != nil {
		t.Fatal(err)
	}
	for _, addr := range addrs {
		if n, ok := addr.(*net.IPNet); ok && n.IP.To4() != nil && n.IP.IsGlobalUnicast() {
			return n.IP.String()
		}
	}
	t.Skip("this machine has no IPv4 address but loopback")
	return ""
}

func TestCallbacksUseTheRouteToARemoteServer(t *testing.T) {
	ip := lanAddress(t)
	remote := &Target{Primary: "http://" + ip + ":8080"}
	for _, listen := range []string{"", "0.0.0.0:0"} {
		listener, base, err := remote.ListenCallbacks(listen, "")
		if err != nil {
			t.Fatal(err)
		}
		u, err := url.Parse(base)
		if err != nil {
			t.Fatal(err)
		}
		if u.Hostname() != ip {
			t.Errorf("listen %q: the server is told %s, want the address %s", listen, base, ip)
		}
		server := &http.Server{Handler: http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) { w.WriteHeader(http.StatusOK) })}
		go func() { _ = server.Serve(listener) }()
		resp, err := http.Post(base+"/hook/1", "application/fhir+json", nil)
		if err != nil {
			t.Errorf("listen %q: %v", listen, err)
		} else {
			resp.Body.Close()
		}
		server.Close()
	}
}

func TestCallbacksOfALocalServerStayOnLoopback(t *testing.T) {
	local := &Target{Primary: "http://127.0.0.1:8080"}
	listener, base, err := local.ListenCallbacks("", "")
	if err != nil {
		t.Fatal(err)
	}
	defer listener.Close()
	if u, _ := url.Parse(base); u.Hostname() != "127.0.0.1" {
		t.Errorf("got %s, want 127.0.0.1", base)
	}
}

func TestAdvertiseNamesTheCallbackAddress(t *testing.T) {
	listener, base, err := (&Target{}).ListenCallbacks("127.0.0.1:0", "10.0.0.7:9090")
	if err != nil {
		t.Fatal(err)
	}
	defer listener.Close()
	if base != "http://10.0.0.7:9090" {
		t.Errorf("got %s", base)
	}
}

func TestLiveOptionsAllowCleartextWhenTheTargetSaysSo(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	cancel() // Dial checks the scheme before it connects, so nothing goes on the network.
	for _, cleartext := range []bool{false, true} {
		remote := &Target{Primary: "http://192.0.2.1:8080", Cleartext: cleartext}
		_, err := refhir.Dial(ctx, remote.Primary, remote.LiveOptions()...)
		if refused := errors.Is(err, refhir.ErrInsecureTransport); refused == cleartext {
			t.Errorf("cleartext %v: %v", cleartext, err)
		}
	}
}

func TestBackendNameComesFromTheTarget(t *testing.T) {
	targets := filepath.Join(t.TempDir(), "targets.json")
	if err := os.WriteFile(targets, []byte(`{"backend": "postgres", "cleartext": true}`), 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("BENCH_BACKEND", "postgres-replicas")
	remote := &Options{Targets: targets, Backend: SQLite}
	if got := remote.BackendName(); got != Postgres {
		t.Errorf("a remote run with a targets file: got %q", got)
	}
	remote.Targets = filepath.Join(t.TempDir(), "missing.json")
	if got := remote.BackendName(); got != PostgresReplicas {
		t.Errorf("a remote run without a targets file: got %q", got)
	}
	local := &Options{Local: true, Backend: SQLite}
	if got := local.BackendName(); got != SQLite {
		t.Errorf("a local run: got %q", got)
	}
}
