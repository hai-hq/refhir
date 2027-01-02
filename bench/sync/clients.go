package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"hash/maphash"
	"io"
	"math/rand/v2"
	"net"
	"net/http"
	"slices"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/coder/websocket"
	"golang.org/x/sync/errgroup"

	"github.com/hai-hq/refhir/bench/internal/target"
	refhir "github.com/hai-hq/refhir/clients/go"
)

// The arms: the ways a client can keep a view of a query.
var arms = []string{"poll-1s", "poll-5s", "poll-30s", "sub-ws", "sub-hook", "sub-naive", "live"}

func pollInterval(arm string) time.Duration {
	if rest, ok := strings.CutPrefix(arm, "poll-"); ok {
		d, _ := time.ParseDuration(rest)
		return d
	}
	return 0
}

// Fleet is the clients of one cell. They share an arm.
type Fleet struct {
	arm     string
	primary string
	reads   []string // where the clients read: the primary, or the replicas
	hooks   *hookServer
	dial    []refhir.Option // what every /sync connection needs, such as cleartext to the target
	traffic *Traffic
	views   *viewCache
	perConn int // live queries on one connection

	mu     sync.Mutex
	log    []Shown
	fatal  error
	errors int64        // searches that failed
	sample string       // what the first of them said
	lost   atomic.Int64 // times the server gave up a live query, so that the client had to ask again
	// patient sends again a startup request that the server refused. Without it, as in scenario 9,
	// a refusal is a result.
	patient bool
	retries atomic.Int64 // startup requests sent again after a refusal

	clients []*viewer
	wires   []*Wire
	stop    context.CancelFunc
	running sync.WaitGroup
	subs    []string // ids of the Subscriptions to delete
}

// viewer is one client: one query and the view it shows.
type viewer struct {
	f     *Fleet
	id    int
	query Query
	base  string
	wire  *Wire

	mu     sync.Mutex
	view   *View
	pushes int64
	down   bool // the harness cut the connection, and no full result has come since
	first  chan struct{}
	once   sync.Once
}

func (f *Fleet) fail(err error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.fatal == nil {
		f.fatal = err
	}
}

// missed counts a search that failed. An overloaded server refuses some: that is a result, so the
// client goes on, and its view stays as it was.
func (f *Fleet) missed(err error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.errors++
	if f.sample == "" {
		f.sample = err.Error()
	}
}

func (f *Fleet) err() error {
	f.mu.Lock()
	defer f.mu.Unlock()
	return f.fatal
}

func (f *Fleet) write(lines ...Shown) {
	f.mu.Lock()
	f.log = append(f.log, lines...)
	f.mu.Unlock()
}

// show puts a view on the client's screen, at the moment it was ready. full is true for a whole
// result from the server.
func (v *viewer) show(at time.Time, next *View, full bool) {
	v.mu.Lock()
	defer v.mu.Unlock()
	before := v.view
	v.view = next
	if before == nil || before.Order != next.Order {
		line := Shown{Client: v.id, Query: v.query.Key, At: at.UnixNano(), Kind: "view", Fingerprint: next.Fingerprint, Order: next.Order, Entries: len(next.Tokens), Bytes: next.Bytes}
		had := map[string]bool{}
		if before != nil {
			for _, id := range before.IDs {
				had[id] = true
			}
		}
		for _, id := range next.IDs {
			if !had[id] {
				line.Added = append(line.Added, id)
			}
			delete(had, id)
		}
		for id := range had {
			line.Removed = append(line.Removed, id)
		}
		v.f.write(line)
	}
	if full && v.down {
		v.down = false
		v.f.write(Shown{Client: v.id, Query: v.query.Key, At: at.UnixNano(), Kind: "up"})
	}
	v.once.Do(func() { close(v.first) })
}

func (v *viewer) pushed(n int64) {
	v.mu.Lock()
	v.pushes += n
	v.mu.Unlock()
}

// viewCache keeps the last few parsed results of each query. Thousands of clients of one query get
// the same bytes, and reading them once each would measure the load machine and not the server.
type viewCache struct {
	seed maphash.Seed
	mu   sync.Mutex
	last map[string][]cached
}

type cached struct {
	hash      uint64
	size      int
	view      *View
	resources []wireResource
}

func newViewCache() *viewCache {
	return &viewCache{seed: maphash.MakeSeed(), last: map[string][]cached{}}
}

func (c *viewCache) parse(q Query, body []byte) (*View, []wireResource, error) {
	hash := maphash.Bytes(c.seed, body)
	c.mu.Lock()
	for _, each := range c.last[q.Key] {
		if each.hash == hash && each.size == len(body) {
			c.mu.Unlock()
			return each.view, each.resources, nil
		}
	}
	c.mu.Unlock()
	view, resources, err := parseView(body)
	if err != nil {
		return nil, nil, err
	}
	c.mu.Lock()
	list := append(c.last[q.Key], cached{hash, len(body), view, resources})
	c.last[q.Key] = list[max(0, len(list)-4):]
	c.mu.Unlock()
	return view, resources, nil
}

// search runs the query over REST and shows the result. minTS makes a replica wait for a commit.
func (v *viewer) search(ctx context.Context, minTS string) ([]wireResource, error) {
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, v.base+v.query.path(), nil)
	if err != nil {
		return nil, err
	}
	if minTS != "" {
		req.Header.Set("X-Refhir-Min-Ts", minTS)
	}
	resp, err := v.wire.http.Do(req)
	if err != nil {
		return nil, err
	}
	defer resp.Body.Close()
	body, err := io.ReadAll(resp.Body)
	if err != nil {
		return nil, err
	}
	at := time.Now()
	if resp.StatusCode != http.StatusOK {
		return nil, answerError(resp.StatusCode, resp.Header, fmt.Sprintf("the search of %s: HTTP %d: %.200s", v.query.Key, resp.StatusCode, body))
	}
	view, resources, err := v.f.views.parse(v.query, body)
	if err != nil {
		return nil, err
	}
	v.show(at, view, true)
	return resources, nil
}

// start connects every client and waits until each one shows its first view.
func (f *Fleet) start(parent context.Context, queries []Query) error {
	ctx, stop := context.WithCancel(parent)
	f.stop = stop
	for i, q := range queries {
		f.clients = append(f.clients, &viewer{f: f, id: i, query: q, base: f.reads[i%len(f.reads)], first: make(chan struct{})})
	}
	// Connecting is not what a cell measures, so it is held back to what a server accepts easily.
	group := new(errgroup.Group)
	group.SetLimit(64)
	if f.arm == "live" {
		for start := 0; start < len(f.clients); start += f.perConn {
			part := f.clients[start:min(start+f.perConn, len(f.clients))]
			wire := newWire(f.traffic)
			f.wires = append(f.wires, wire)
			group.Go(func() error { return f.live(ctx, wire, part) })
		}
	} else {
		for _, v := range f.clients {
			v.wire = newWire(f.traffic)
			f.wires = append(f.wires, v.wire)
			group.Go(func() error {
				switch {
				case pollInterval(f.arm) > 0:
					return v.poll(ctx, pollInterval(f.arm))
				case f.arm == "sub-hook":
					return v.hook(ctx)
				default:
					return v.socket(ctx, f.arm == "sub-naive")
				}
			})
		}
	}
	if err := group.Wait(); err != nil {
		return err
	}
	for _, v := range f.clients {
		select {
		case <-v.first:
		case <-time.After(2 * time.Minute):
			return fmt.Errorf("client %d (%s) has no first view after two minutes", v.id, f.arm)
		case <-ctx.Done():
			return ctx.Err()
		}
	}
	return f.err()
}

// startRetries is the counter of startup requests sent again, or nil when a refusal is a result.
func (f *Fleet) startRetries() *atomic.Int64 {
	if !f.patient {
		return nil
	}
	return &f.retries
}

// firstSearch runs the client's first search, again while the server refuses it.
func (v *viewer) firstSearch(ctx context.Context) ([]wireResource, error) {
	var resources []wireResource
	err := patiently(ctx, v.f.startRetries(), func() (err error) {
		resources, err = v.search(ctx, "")
		return err
	})
	return resources, err
}

// settleMax is the longest that clients get to catch up after the last write.
const settleMax = time.Minute

// settle waits until every client shows the final result of its query. A client that is late must
// not be counted as one that never learned of a change, so slow arms get time. It stops early when
// nothing has moved for a while: then no news is on its way. It returns how long the clients took,
// and whether all of them got there.
func (f *Fleet) settle(ctx context.Context, o *Oracle) (time.Duration, bool) {
	began := time.Now()
	quiet := 5*time.Second + pollInterval(f.arm)
	var moved time.Time
	lines := -1
	for {
		behind := 0
		for _, v := range f.clients {
			states := o.lines[v.query.Key].States
			v.mu.Lock()
			if v.view.Order != states[len(states)-1].Order {
				behind++
			}
			v.mu.Unlock()
		}
		if behind == 0 {
			return time.Since(began), true
		}
		f.mu.Lock()
		n := len(f.log)
		f.mu.Unlock()
		if n != lines {
			lines, moved = n, time.Now()
		}
		if time.Since(moved) > quiet || time.Since(began) > settleMax || ctx.Err() != nil {
			return time.Since(began), false
		}
		time.Sleep(20 * time.Millisecond)
	}
}

// close stops the clients, writes each one's last line and deletes the Subscriptions.
func (f *Fleet) close(ctx context.Context) {
	f.stop()
	f.running.Wait()
	for _, v := range f.clients {
		v.mu.Lock()
		f.write(Shown{Client: v.id, Query: v.query.Key, At: time.Now().UnixNano(), Kind: "end", Pushes: v.pushes})
		v.mu.Unlock()
	}
	for _, w := range f.wires {
		w.http.CloseIdleConnections()
		w.cut()
	}
	group, gctx := errgroup.WithContext(ctx)
	group.SetLimit(16)
	for _, id := range f.subs {
		group.Go(func() error {
			req, err := http.NewRequestWithContext(gctx, http.MethodDelete, f.primary+"/Subscription/"+id, nil)
			if err != nil {
				return err
			}
			resp, err := http.DefaultClient.Do(req)
			if err == nil {
				resp.Body.Close()
			}
			return err
		})
	}
	if err := group.Wait(); err != nil {
		f.fail(fmt.Errorf("delete the Subscriptions: %w", err))
	}
}

// poll runs the search again at a fixed interval. Clients start at different moments of the
// interval, as real ones do.
func (v *viewer) poll(ctx context.Context, every time.Duration) error {
	if _, err := v.firstSearch(ctx); err != nil {
		return err
	}
	phase := time.Duration(rand.Int64N(int64(every)))
	v.f.running.Go(func() {
		next := time.Now().Add(phase)
		for {
			select {
			case <-time.After(time.Until(next)):
			case <-ctx.Done():
				return
			}
			v.pushed(1)
			if _, err := v.search(ctx, ""); err != nil && ctx.Err() == nil {
				v.f.missed(err)
			}
			for next = next.Add(every); time.Now().After(next); {
				next = next.Add(every)
			}
		}
	})
	return nil
}

// subscribe stores a Subscription for the client's query, again while the server refuses it.
func (v *viewer) subscribe(ctx context.Context, channel object) (id string, err error) {
	err = patiently(ctx, v.f.startRetries(), func() (err error) {
		id, err = v.subscribeOnce(ctx, channel)
		return err
	})
	return id, err
}

func (v *viewer) subscribeOnce(ctx context.Context, channel object) (string, error) {
	body, _ := json.Marshal(object{"resourceType": "Subscription", "status": "requested", "reason": "benchmark", "criteria": v.query.criteria(), "channel": channel})
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, v.f.primary+"/Subscription", bytes.NewReader(body))
	if err != nil {
		return "", err
	}
	req.Header.Set("Content-Type", "application/fhir+json")
	resp, err := v.wire.http.Do(req)
	if err != nil {
		return "", err
	}
	defer resp.Body.Close()
	answer, err := io.ReadAll(resp.Body)
	if err != nil {
		return "", err
	}
	var got wireResource
	if err := json.Unmarshal(answer, &got); err != nil || resp.StatusCode != http.StatusCreated {
		return "", answerError(resp.StatusCode, resp.Header, fmt.Sprintf("create a Subscription: HTTP %d: %.200s", resp.StatusCode, answer))
	}
	v.f.mu.Lock()
	v.f.subs = append(v.f.subs, got.ID)
	v.f.mu.Unlock()
	return got.ID, nil
}

// requery runs the search after each notification. Notifications that come while a search is open
// lead to one more search, not to one each.
type requery struct {
	v    *viewer
	wake chan string
}

func (v *viewer) requery(ctx context.Context) *requery {
	r := &requery{v, make(chan string, 1)}
	v.f.running.Go(func() {
		for {
			select {
			case ts := <-r.wake:
				if _, err := v.search(ctx, ts); err != nil && ctx.Err() == nil && !cut(err) {
					v.f.missed(err)
				}
			case <-ctx.Done():
				return
			}
		}
	})
	return r
}

// notified asks for a search that sees at least the version of the notified resource.
func (r *requery) notified(body []byte) {
	r.v.pushed(1)
	var got wireResource
	ts := ""
	// Only a replica needs to be told: the primary has what it just sent.
	if r.v.base != r.v.f.primary && json.Unmarshal(body, &got) == nil {
		ts = got.Meta.VersionID
	}
	r.request(ts)
}

func (r *requery) request(ts string) {
	for {
		select {
		case r.wake <- ts:
			return
		default:
		}
		// Keep the newer of the two versions.
		select {
		case waiting := <-r.wake:
			if number(waiting) > number(ts) {
				ts = waiting
			}
		default:
		}
	}
}

func number(ts string) uint64 { n, _ := strconv.ParseUint(ts, 10, 64); return n }

// cut reports whether an error is a connection that the harness closed.
func cut(err error) bool {
	return errors.Is(err, net.ErrClosed) || errors.Is(err, io.EOF) || errors.Is(err, io.ErrUnexpectedEOF)
}

// socket is a Subscription on a websocket channel. naive applies each notified resource to a local
// copy, and otherwise each notification leads to a new search.
func (v *viewer) socket(ctx context.Context, naive bool) error {
	id, err := v.subscribe(ctx, object{"type": "websocket"})
	if err != nil {
		return err
	}
	url := "ws" + strings.TrimPrefix(v.f.primary, "http") + "/Subscription/" + id + "/$websocket"
	dial := func() (*websocket.Conn, error) {
		conn, resp, err := websocket.Dial(ctx, url, &websocket.DialOptions{HTTPClient: v.wire.http})
		if err == nil {
			conn.SetReadLimit(-1)
		} else if resp != nil {
			err = answerError(resp.StatusCode, resp.Header, fmt.Sprintf("open the websocket: %v", err))
		}
		return conn, err
	}
	var conn *websocket.Conn
	if err := patiently(ctx, v.f.startRetries(), func() (err error) { conn, err = dial(); return err }); err != nil {
		return err
	}
	local := &localCopy{}
	var again *requery
	if !naive {
		again = v.requery(ctx)
	}
	// The first search comes after the socket is open, so that no change falls between the two.
	begin := func() error {
		resources, err := v.search(ctx, "")
		if err == nil && naive {
			local.reset(resources)
		}
		return err
	}
	if err := patiently(ctx, v.f.startRetries(), begin); err != nil {
		_ = conn.CloseNow()
		return err
	}
	v.f.running.Go(func() {
		for {
			_, body, err := conn.Read(ctx)
			if ctx.Err() != nil {
				_ = conn.CloseNow()
				return
			}
			if err != nil {
				_ = conn.CloseNow()
				for {
					if conn, err = dial(); err == nil {
						if err = begin(); err == nil {
							break
						}
						_ = conn.CloseNow()
					}
					select {
					case <-time.After(100 * time.Millisecond):
					case <-ctx.Done():
						return
					}
				}
				continue
			}
			if !naive {
				again.notified(body)
				continue
			}
			v.pushed(1)
			var r wireResource
			if err := json.Unmarshal(body, &r); err != nil {
				v.f.fail(fmt.Errorf("a notification is not a resource: %w", err))
				return
			}
			v.show(time.Now(), local.apply(r), false)
		}
	})
	return nil
}

// localCopy is what a client keeps when it trusts the notifications: it adds or replaces each
// resource it is told about, in order.
type localCopy struct{ list []wireResource }

func (l *localCopy) reset(resources []wireResource) { l.list = slices.Clone(resources) }

func (l *localCopy) apply(r wireResource) *View {
	i := slices.IndexFunc(l.list, func(have wireResource) bool { return have.ID == r.ID })
	if i >= 0 && number(l.list[i].Meta.VersionID) >= number(r.Meta.VersionID) {
		return l.view() // older news than what the first search gave
	}
	if i >= 0 {
		l.list = slices.Delete(l.list, i, i+1)
	}
	i, _ = slices.BinarySearchFunc(l.list, r, func(a, b wireResource) int { return strings.Compare(a.sortKey(), b.sortKey()) })
	l.list = slices.Insert(l.list, i, r)
	return l.view()
}

func (l *localCopy) view() *View {
	tokens, ids := make([]string, len(l.list)), make([]string, len(l.list))
	for i, each := range l.list {
		tokens[i], ids[i] = each.token(), each.ID
	}
	return newView(tokens, ids, 0)
}

// hookServer receives the notifications of every rest-hook client.
type hookServer struct {
	base   string // the address the server under test posts to
	server *http.Server
	mu     sync.RWMutex
	to     map[string]*requery
	next   atomic.Int64
	in     atomic.Int64
}

func newHookServer(t *target.Target, listen, advertise string) (*hookServer, error) {
	listener, base, err := t.ListenCallbacks(listen, advertise)
	if err != nil {
		return nil, err
	}
	h := &hookServer{base: base, to: map[string]*requery{}}
	h.server = &http.Server{Handler: http.HandlerFunc(h.receive)}
	go func() { _ = h.server.Serve(listener) }()
	return h, nil
}

func (h *hookServer) receive(w http.ResponseWriter, req *http.Request) {
	body, err := io.ReadAll(req.Body)
	if err != nil {
		w.WriteHeader(http.StatusBadRequest)
		return
	}
	h.in.Add(int64(len(body)))
	h.mu.RLock()
	r := h.to[req.URL.Path]
	h.mu.RUnlock()
	// Answered first: the server waits for this, and not for the search it leads to.
	w.WriteHeader(http.StatusOK)
	if r != nil {
		r.notified(body)
	}
}

func (v *viewer) hook(ctx context.Context) error {
	h := v.f.hooks
	path := fmt.Sprintf("/hook/%d", h.next.Add(1))
	again := v.requery(ctx)
	h.mu.Lock()
	h.to[path] = again
	h.mu.Unlock()
	if _, err := v.subscribe(ctx, object{"type": "rest-hook", "endpoint": h.base + path, "payload": "application/fhir+json"}); err != nil {
		return err
	}
	_, err := v.firstSearch(ctx)
	return err
}

// live opens one /sync connection with a live query for each client on it.
func (f *Fleet) live(ctx context.Context, wire *Wire, clients []*viewer) error {
	var c *refhir.Client
	err := patiently(ctx, f.startRetries(), func() (err error) {
		c, err = refhir.Dial(ctx, clients[0].base, append(slices.Clone(f.dial), refhir.WithHTTPClient(wire.http))...)
		return err
	})
	if err != nil {
		return err
	}
	f.running.Go(func() { <-ctx.Done(); _ = c.Close() })
	for _, v := range clients {
		v.wire = wire
		watch, err := v.watch(ctx, c)
		if err != nil {
			return err
		}
		f.running.Go(func() { v.follow(ctx, c, watch) })
	}
	return nil
}

// watch subscribes the client's query. The server can answer that it could not take a consistent
// snapshot while many writes came in, and its protocol says to ask again then.
func (v *viewer) watch(ctx context.Context, c *refhir.Client) (*refhir.Watch, error) {
	for {
		watch, err := c.Watch(ctx, v.query.Type+"/search", v.query.args())
		if !transient(err) {
			return watch, err
		}
		v.f.lost.Add(1)
		select {
		case <-time.After(50 * time.Millisecond):
		case <-ctx.Done():
			return nil, ctx.Err()
		}
	}
}

func transient(err error) bool {
	var failed *refhir.QueryError
	return errors.As(err, &failed) && failed.Code == refhir.CodeTransient
}

// follow shows each result of a live query until the run ends.
func (v *viewer) follow(ctx context.Context, c *refhir.Client, watch *refhir.Watch) {
	// The first result is the answer to the subscription, not news.
	pushes := int64(-1)
	defer func() {
		v.mu.Lock()
		v.pushes = pushes + int64(watch.Updates())
		v.mu.Unlock()
	}()
	// Watch returns when the first result is in, and Next waits for the ones after it.
	body, at := watch.Latest(), time.Now()
	for {
		view, _, err := v.f.views.parse(v.query, body)
		if err != nil {
			v.f.fail(err)
			return
		}
		v.show(at, view, true)
		body, err = watch.Next(ctx)
		at = time.Now()
		if ctx.Err() != nil {
			return
		}
		if transient(err) {
			// The server gave the query up. The view stands still until it is watched again.
			v.f.lost.Add(1)
			again, err := v.watch(ctx, c)
			if err != nil {
				if ctx.Err() == nil {
					v.f.fail(err)
				}
				return
			}
			pushes += int64(watch.Updates())
			watch = again
			body, at = watch.Latest(), time.Now()
			continue
		}
		if err != nil {
			v.f.fail(fmt.Errorf("the live query of client %d: %w", v.id, err))
			return
		}
	}
}

// drop cuts the connection of every client that has one.
func (f *Fleet) drop() {
	at := time.Now().UnixNano()
	for _, v := range f.clients {
		v.mu.Lock()
		v.down = true
		v.mu.Unlock()
		f.write(Shown{Client: v.id, Query: v.query.Key, At: at, Kind: "drop"})
	}
	for _, w := range f.wires {
		w.cut()
	}
}
