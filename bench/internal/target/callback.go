package target

import (
	"fmt"
	"net"
	"net/url"
	"strconv"
)

// CallbackHost is the address of this machine on the route to the primary: the address at which
// the server reaches a receiver on this machine.
func (t *Target) CallbackHost() (string, error) {
	u, err := url.Parse(t.Primary)
	if err != nil {
		return "", err
	}
	port := u.Port()
	if port == "" {
		port = "80"
	}
	// A UDP dial sends nothing: it only picks the route.
	conn, err := net.Dial("udp", net.JoinHostPort(u.Hostname(), port))
	if err != nil {
		return "", fmt.Errorf("no route to %s: %w", t.Primary, err)
	}
	defer conn.Close()
	return conn.LocalAddr().(*net.UDPAddr).IP.String(), nil
}

// ListenCallbacks opens a listener for requests that the server sends to this machine, such as
// rest-hook notifications, and returns it with the base URL the server sends them to. listen is
// the address to listen on, and advertise the host:port the server uses. Each one is optional.
func (t *Target) ListenCallbacks(listen, advertise string) (net.Listener, string, error) {
	host := ""
	if listen == "" || advertise == "" {
		var err error
		if host, err = t.CallbackHost(); err != nil {
			return nil, "", err
		}
	}
	if listen == "" {
		listen = net.JoinHostPort(host, "0")
	}
	listener, err := net.Listen("tcp", listen)
	if err != nil {
		return nil, "", err
	}
	if advertise == "" {
		addr := listener.Addr().(*net.TCPAddr)
		if !addr.IP.IsUnspecified() {
			host = addr.IP.String()
		}
		advertise = net.JoinHostPort(host, strconv.Itoa(addr.Port))
	}
	return listener, "http://" + advertise, nil
}
