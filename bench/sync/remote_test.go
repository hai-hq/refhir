package main

import (
	"context"
	"errors"
	"net"
	"net/http"
	"net/url"
	"strings"
	"testing"

	"github.com/hai-hq/refhir/bench/internal/target"
	refhir "github.com/hai-hq/refhir/clients/go"
)

// The bench machines talk over a private network without TLS. CI runs the server and the clients
// on one machine, where loopback hides both problems these tests catch.

func TestLiveArmUsesCleartextToARemoteTarget(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	cancel() // Dial checks the scheme before it connects, so nothing goes on the network.
	for _, cleartext := range []bool{false, true} {
		remote := &target.Target{Primary: "http://192.0.2.1:8080", Cleartext: cleartext}
		f := (&bench{t: remote}).fleet(spec{arm: "live"})
		err := f.live(ctx, &Wire{http: &http.Client{}}, []*viewer{{f: f, base: remote.Primary}})
		if refused := errors.Is(err, refhir.ErrInsecureTransport); refused == cleartext {
			t.Errorf("cleartext %v: %v", cleartext, err)
		}
	}
}

func TestHookReceiverIsReachableFromARemoteServer(t *testing.T) {
	ip := lanAddress(t)
	hooks, err := newHookServer(&target.Target{Primary: "http://" + ip + ":8080"}, "", "")
	if err != nil {
		t.Fatal(err)
	}
	defer hooks.server.Close()
	u, err := url.Parse(hooks.base)
	if err != nil {
		t.Fatal(err)
	}
	if u.Hostname() != ip {
		t.Fatalf("the Subscription endpoint is %s: a server at %s cannot reach it", hooks.base, ip)
	}
	resp, err := http.Post(hooks.base+"/hook/1", "application/fhir+json", strings.NewReader("{}"))
	if err != nil {
		t.Fatal(err)
	}
	resp.Body.Close()
	if resp.StatusCode != http.StatusOK || hooks.in.Load() != 2 {
		t.Errorf("status %d, %d bytes received", resp.StatusCode, hooks.in.Load())
	}
}

// lanAddress is an IPv4 address of this machine that is not loopback, as a load machine has.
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
