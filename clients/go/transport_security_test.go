package refhir

import (
	"context"
	"errors"
	"net"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strings"
	"testing"
	"time"
	"unicode/utf8"

	"github.com/coder/websocket"
)

func TestSecureURL(t *testing.T) {
	for raw, want := range map[string]bool{
		"https://fhir.example.com":     true,
		"wss://fhir.example.com/sync":  true,
		"http://localhost:8080":        true,
		"http://LOCALHOST.:8080":       true,
		"http://app.localhost:8080":    true,
		"http://127.0.0.1:8080":        true,
		"http://127.9.8.7":             true,
		"ws://[::1]:8080/sync":         true,
		"http://fhir.example.com":      false,
		"ws://fhir.example.com/sync":   false,
		"http://10.0.0.1:8080":         false,
		"http://localhost.example.com": false,
		"http://127.0.0.1.example.com": false,
		"http://[::2]:8080":            false,
	} {
		u, err := url.Parse(raw)
		if err != nil {
			t.Fatal(err)
		}
		if got := secureURL(u); got != want {
			t.Errorf("secureURL(%s) = %v, want %v", raw, got, want)
		}
	}
}

func TestDialRefusesCleartextToARemoteHost(t *testing.T) {
	ctx := context.Background()
	for _, base := range []string{"http://refhir.invalid:8080", "ws://refhir.invalid/sync", "http://10.0.0.1"} {
		if _, err := Dial(ctx, base, Bearer("secret")); !errors.Is(err, ErrInsecureTransport) {
			t.Errorf("Dial(%s) returned %v, want ErrInsecureTransport", base, err)
		}
	}
	short, cancel := context.WithTimeout(ctx, 5*time.Second)
	defer cancel()
	if _, err := Dial(short, "http://refhir.invalid:8080", WithInsecureTransport()); err == nil || errors.Is(err, ErrInsecureTransport) {
		t.Errorf("Dial with WithInsecureTransport returned %v, want a dial error", err)
	}
}

// redirectingServer serves /sync with a socket that answers pings, and redirects every other path
// to target. With redirectSync, /sync is redirected too.
func redirectingServer(t *testing.T, target string, redirectSync bool) *httptest.Server {
	t.Helper()
	mux := http.NewServeMux()
	mux.HandleFunc("/sync", func(w http.ResponseWriter, r *http.Request) {
		if redirectSync {
			http.Redirect(w, r, target+"/sync", http.StatusFound)
			return
		}
		conn, err := websocket.Accept(w, r, nil)
		if err != nil {
			return
		}
		<-conn.CloseRead(context.Background()).Done()
	})
	mux.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
		http.Redirect(w, r, target+r.URL.Path, http.StatusFound)
	})
	s := httptest.NewServer(mux)
	t.Cleanup(s.Close)
	return s
}

func TestRedirectToCleartextIsNotFollowed(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	s := redirectingServer(t, "http://refhir.invalid", true)
	if _, err := Dial(ctx, s.URL, Bearer("secret")); !errors.Is(err, ErrInsecureTransport) {
		t.Fatalf("Dial through a redirect to cleartext returned %v, want ErrInsecureTransport", err)
	}

	s = redirectingServer(t, "http://refhir.invalid", false)
	client, err := Dial(ctx, s.URL, Bearer("secret"))
	if err != nil {
		t.Fatal(err)
	}
	defer client.Close()
	if _, err := client.Metadata(ctx); !errors.Is(err, ErrInsecureTransport) {
		t.Fatalf("Metadata through a redirect to cleartext returned %v, want ErrInsecureTransport", err)
	}
}

func TestErrorTextIsClipped(t *testing.T) {
	body := []byte(strings.Repeat("é", 4000))
	for _, err := range []error{
		&HTTPError{Status: 500, Body: body},
		&OutcomeError{Outcome: body},
	} {
		text := err.Error()
		if len(text) > maxErrorText+32 {
			t.Errorf("%T.Error() is %d bytes", err, len(text))
		}
		if !utf8.ValidString(text) || !strings.HasSuffix(text, "…") {
			t.Errorf("%T.Error() is not UTF-8 or does not end in an ellipsis", err)
		}
	}
	if got := (&HTTPError{Status: 404, Body: []byte("gone")}).Error(); got != "refhir: HTTP 404: gone" {
		t.Errorf("a short body: %q", got)
	}
	failed := &HTTPError{Status: 500, Body: body}
	if len(failed.Body) != len(body) {
		t.Error("Body lost bytes")
	}
}

func fastTiming() timing {
	return timing{
		dialTimeout:  2 * time.Second,
		backoffBase:  10 * time.Millisecond,
		backoffCap:   50 * time.Millisecond,
		pingInterval: 50 * time.Millisecond,
		pongTimeout:  100 * time.Millisecond,
	}
}

// A server that keeps the socket open but no longer reads it answers no ping. The client drops
// that socket and dials again.
func TestSilentServerIsDialledAgain(t *testing.T) {
	s := newScriptedSync(t)
	done := make(chan struct{})
	t.Cleanup(func() { close(done) })
	s.serve = func(conn *websocket.Conn, n int) {
		if n == 1 {
			<-done
			return
		}
		select {
		case <-conn.CloseRead(context.Background()).Done():
		case <-done:
		}
	}
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	client, err := Dial(ctx, s.URL, withTiming(fastTiming()))
	if err != nil {
		t.Fatal(err)
	}
	defer client.Close()
	for s.attemptCount() < 2 && ctx.Err() == nil {
		time.Sleep(5 * time.Millisecond)
	}
	if s.attemptCount() < 2 {
		t.Fatal("the client kept a socket whose server answered no ping")
	}
	// The second server answers pings, so the client stays on it.
	time.Sleep(400 * time.Millisecond)
	if got := s.attemptCount(); got != 2 {
		t.Fatalf("upgrades: %d, want 2", got)
	}
	if !client.Connected() {
		t.Fatal("not connected after the redial")
	}
}

func TestDialHasATimeout(t *testing.T) {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()
	go func() {
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			defer conn.Close()
		}
	}()
	tm := fastTiming()
	tm.dialTimeout = 200 * time.Millisecond
	result := make(chan error, 1)
	go func() {
		_, err := Dial(context.Background(), "http://"+ln.Addr().String(), withTiming(tm))
		result <- err
	}()
	select {
	case err := <-result:
		if err == nil {
			t.Fatal("Dial to a server that never answers succeeded")
		}
	case <-time.After(5 * time.Second):
		t.Fatal("Dial to a server that never answers did not time out")
	}
}

func TestBackoffIsFullJitterUpToTheCap(t *testing.T) {
	if defaultTiming.backoffCap != 30*time.Second {
		t.Fatalf("default cap: %v", defaultTiming.backoffCap)
	}
	tm := timing{backoffBase: 100 * time.Millisecond, backoffCap: 30 * time.Second}
	for attempt, window := range map[int]time.Duration{
		0:  100 * time.Millisecond,
		3:  800 * time.Millisecond,
		8:  25600 * time.Millisecond,
		9:  30 * time.Second,
		70: 30 * time.Second,
	} {
		lowest, highest := window, time.Duration(0)
		for range 400 {
			wait := tm.backoff(attempt)
			if wait < 0 || wait > window {
				t.Fatalf("backoff(%d) = %v, outside [0, %v]", attempt, wait, window)
			}
			lowest, highest = min(lowest, wait), max(highest, wait)
		}
		if lowest > window/4 || highest < window*3/4 {
			t.Errorf("backoff(%d) stayed in [%v, %v] of [0, %v]", attempt, lowest, highest, window)
		}
	}
}
