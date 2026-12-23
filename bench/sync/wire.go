package main

import (
	"context"
	"net"
	"net/http"
	"sync"
	"sync/atomic"
	"time"
)

// Traffic counts what the clients of a cell send and receive on their sockets, headers included.
type Traffic struct {
	In, Out  atomic.Int64
	Requests atomic.Int64 // HTTP requests, upgrades included
	Sockets  atomic.Int64 // connections opened
}

type countedConn struct {
	net.Conn
	t *Traffic
}

func (c countedConn) Read(p []byte) (int, error) {
	n, err := c.Conn.Read(p)
	c.t.In.Add(int64(n))
	return n, err
}

func (c countedConn) Write(p []byte) (int, error) {
	n, err := c.Conn.Write(p)
	c.t.Out.Add(int64(n))
	return n, err
}

// Wire is the network of one client: an HTTP client whose connections can be cut.
type Wire struct {
	t     *Traffic
	http  *http.Client
	mu    sync.Mutex
	conns []net.Conn
}

// localAddrs are the addresses of this machine that clients connect from, in turn. One address has
// at most about 64,000 ports towards the server, and a client can hold two connections.
var (
	localAddrs []net.IP
	nextAddr   atomic.Uint64
)

func newWire(t *Traffic) *Wire {
	w := &Wire{t: t}
	dialer := &net.Dialer{Timeout: 30 * time.Second}
	if n := uint64(len(localAddrs)); n > 0 {
		dialer.LocalAddr = &net.TCPAddr{IP: localAddrs[nextAddr.Add(1)%n]}
	}
	w.http = &http.Client{Transport: counter{t, &http.Transport{
		MaxIdleConnsPerHost: 2, IdleConnTimeout: 5 * time.Minute, DisableCompression: true,
		DialContext: func(ctx context.Context, network, address string) (net.Conn, error) {
			conn, err := dialer.DialContext(ctx, network, address)
			if err != nil {
				return nil, err
			}
			t.Sockets.Add(1)
			w.mu.Lock()
			w.conns = append(w.conns, conn)
			w.mu.Unlock()
			return countedConn{conn, t}, nil
		},
	}}}
	return w
}

// cut closes every connection without a goodbye, as a lost network does.
func (w *Wire) cut() {
	w.mu.Lock()
	defer w.mu.Unlock()
	for _, conn := range w.conns {
		if tcp, ok := conn.(*net.TCPConn); ok {
			_ = tcp.SetLinger(0)
		}
		_ = conn.Close()
	}
	w.conns = nil
}

type counter struct {
	t    *Traffic
	next http.RoundTripper
}

func (c counter) RoundTrip(req *http.Request) (*http.Response, error) {
	c.t.Requests.Add(1)
	return c.next.RoundTrip(req)
}

// CloseIdleConnections lets http.Client reach the transport below.
func (c counter) CloseIdleConnections() {
	if t, ok := c.next.(*http.Transport); ok {
		t.CloseIdleConnections()
	}
}
