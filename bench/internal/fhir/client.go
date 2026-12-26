// Package fhir is the REST client of the load tools: it times nothing and hides nothing.
package fhir

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"strconv"
	"strings"
	"sync/atomic"
	"time"
)

// Client sends requests to one or more servers. It is safe for use from many goroutines.
type Client struct {
	HTTP    *http.Client
	Primary string
	Reads   []string
	Token   func(context.Context) (string, error)
	// ReadYourWrites sends the newest commit this client saw with each read, so that a replica
	// waits for it.
	ReadYourWrites bool

	next     atomic.Uint64
	lastTS   atomic.Uint64
	Requests atomic.Int64
	BytesIn  atomic.Int64
	BytesOut atomic.Int64
}

// New is a client that may hold conns connections to each server.
func New(primary string, reads []string, token func(context.Context) (string, error), conns int) *Client {
	return &Client{
		HTTP: &http.Client{Timeout: 10 * time.Minute, Transport: &http.Transport{
			MaxIdleConns: conns * (len(reads) + 1), MaxIdleConnsPerHost: conns, IdleConnTimeout: 90 * time.Second,
			DisableCompression: true,
		}},
		Primary: primary, Reads: reads, Token: token,
	}
}

// Response is what came back.
type Response struct {
	Status int
	Header http.Header
	Body   []byte
}

// ReadBase is the server the next read goes to.
func (c *Client) ReadBase() string {
	return c.Reads[(c.next.Add(1)-1)%uint64(len(c.Reads))]
}

// Read sends a GET to the next read server.
func (c *Client) Read(ctx context.Context, path string) (*Response, error) {
	return c.Do(ctx, http.MethodGet, c.ReadBase()+path, nil, nil)
}

// Write sends a request to the primary.
func (c *Client) Write(ctx context.Context, method, path string, body []byte, header map[string]string) (*Response, error) {
	return c.Do(ctx, method, c.Primary+path, body, header)
}

// Do sends one request to a full URL.
func (c *Client) Do(ctx context.Context, method, url string, body []byte, header map[string]string) (*Response, error) {
	var reader io.Reader
	if body != nil {
		reader = bytes.NewReader(body)
	}
	req, err := http.NewRequestWithContext(ctx, method, url, reader)
	if err != nil {
		return nil, err
	}
	req.Header.Set("Accept", "application/fhir+json")
	if body != nil {
		req.Header.Set("Content-Type", "application/fhir+json")
	}
	for name, value := range header {
		req.Header.Set(name, value)
	}
	if c.Token != nil {
		token, err := c.Token(ctx)
		if err != nil {
			return nil, err
		}
		if token != "" {
			req.Header.Set("Authorization", "Bearer "+token)
		}
	}
	if ts := c.lastTS.Load(); c.ReadYourWrites && method == http.MethodGet && ts > 0 {
		req.Header.Set("X-Refhir-Min-Ts", strconv.FormatUint(ts, 10))
	}
	c.Requests.Add(1)
	c.BytesOut.Add(int64(len(body)))
	resp, err := c.HTTP.Do(req)
	if err != nil {
		return nil, err
	}
	defer resp.Body.Close()
	data, err := io.ReadAll(resp.Body)
	c.BytesIn.Add(int64(len(data)))
	if err != nil {
		return nil, err
	}
	if method != http.MethodGet {
		if ts, err := strconv.ParseUint(resp.Header.Get("X-Refhir-Commit-Ts"), 10, 64); err == nil {
			for {
				seen := c.lastTS.Load()
				if ts <= seen || c.lastTS.CompareAndSwap(seen, ts) {
					break
				}
			}
		}
	}
	return &Response{Status: resp.StatusCode, Header: resp.Header, Body: data}, nil
}

// Resource is the part of a resource the harness reads.
type Resource struct {
	Type string `json:"resourceType"`
	ID   string `json:"id"`
	Meta struct {
		VersionID   string `json:"versionId"`
		LastUpdated string `json:"lastUpdated"`
	} `json:"meta"`
}

// Token is Type/id@version, the form fingerprints and bases are made of.
func (r Resource) Token() string { return r.Type + "/" + r.ID + "@" + r.Meta.VersionID }

// Bundle is the part of a Bundle the harness reads. The resources stay as they came.
type Bundle struct {
	Type  string `json:"type"`
	Total *int   `json:"total"`
	Link  []struct {
		Relation string `json:"relation"`
		URL      string `json:"url"`
	} `json:"link"`
	Entry []struct {
		Resource json.RawMessage `json:"resource"`
		Search   struct {
			Mode string `json:"mode"`
		} `json:"search"`
		Response struct {
			Status   string `json:"status"`
			Location string `json:"location"`
		} `json:"response"`
	} `json:"entry"`
}

// Next is the address of the next page, or empty.
func (b *Bundle) Next() string {
	for _, link := range b.Link {
		if link.Relation == "next" {
			return link.URL
		}
	}
	return ""
}

// NextFrom is the address of the next page, or empty. A relative link is read against base.
func (b *Bundle) NextFrom(base string) string {
	next := b.Next()
	if u, err := url.Parse(next); next == "" || err == nil && u.IsAbs() {
		return next
	}
	return strings.TrimSuffix(base, "/") + "/" + strings.TrimPrefix(next, "/")
}

// ParseBundle reads a Bundle.
func ParseBundle(body []byte) (*Bundle, error) {
	var b Bundle
	if err := json.Unmarshal(body, &b); err != nil {
		return nil, fmt.Errorf("the response is not a Bundle: %w", err)
	}
	return &b, nil
}

// Diagnostics is what an OperationOutcome says, or the start of the body.
func Diagnostics(body []byte) string {
	var o struct {
		Issue []struct {
			Diagnostics string `json:"diagnostics"`
		} `json:"issue"`
	}
	if json.Unmarshal(body, &o) == nil && len(o.Issue) > 0 && o.Issue[0].Diagnostics != "" {
		return o.Issue[0].Diagnostics
	}
	if len(body) > 200 {
		body = body[:200]
	}
	return string(body)
}
