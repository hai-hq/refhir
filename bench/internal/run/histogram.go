package run

import (
	"encoding/json"
	"sync"
	"time"

	"github.com/HdrHistogram/hdrhistogram-go"
)

// The range and precision of every latency histogram: 1 microsecond to 10 minutes, 3 digits.
const (
	lowestMicros  = 1
	highestMicros = 600_000_000
	digits        = 3
)

// Histogram is an HdrHistogram of latencies in microseconds. In JSON it is the V2 compressed
// encoding in base64 (which any HdrHistogram library reads), with the usual percentiles in
// milliseconds beside it for a person to read. It is safe to record from several goroutines.
type Histogram struct {
	mu sync.Mutex
	h  *hdrhistogram.Histogram
}

// NewHistogram is an empty histogram.
func NewHistogram() *Histogram {
	return &Histogram{h: hdrhistogram.New(lowestMicros, highestMicros, digits)}
}

// Record adds one latency. A value outside the range is recorded as the nearest one inside it.
func (h *Histogram) Record(d time.Duration) {
	v := min(max(d.Microseconds(), lowestMicros), highestMicros)
	h.mu.Lock()
	defer h.mu.Unlock()
	_ = h.h.RecordValue(v) // in range, so it cannot fail
}

// Count is how many latencies were recorded.
func (h *Histogram) Count() int64 {
	if h == nil {
		return 0
	}
	h.mu.Lock()
	defer h.mu.Unlock()
	return h.h.TotalCount()
}

// Millis is the latency at percentile p (0 to 100), in milliseconds.
func (h *Histogram) Millis(p float64) float64 {
	if h == nil {
		return 0
	}
	h.mu.Lock()
	defer h.mu.Unlock()
	return float64(h.h.ValueAtQuantile(p)) / 1000
}

// Merge adds what other holds.
func (h *Histogram) Merge(other *Histogram) {
	if other == nil {
		return
	}
	other.mu.Lock()
	snapshot := hdrhistogram.Import(other.h.Export())
	other.mu.Unlock()
	h.mu.Lock()
	defer h.mu.Unlock()
	h.h.Merge(snapshot)
}

type histogramJSON struct {
	Unit  string  `json:"unit"`
	Count int64   `json:"count"`
	Mean  float64 `json:"mean_ms"`
	P50   float64 `json:"p50_ms"`
	P95   float64 `json:"p95_ms"`
	P99   float64 `json:"p99_ms"`
	P999  float64 `json:"p99_9_ms"`
	Max   float64 `json:"max_ms"`
	Hdr   string  `json:"hdr_v2"`
}

// MarshalJSON writes the encoding and the percentiles.
func (h *Histogram) MarshalJSON() ([]byte, error) {
	h.mu.Lock()
	defer h.mu.Unlock()
	encoded, err := h.h.Encode(hdrhistogram.V2CompressedEncodingCookieBase)
	if err != nil {
		return nil, err
	}
	ms := func(p float64) float64 { return float64(h.h.ValueAtQuantile(p)) / 1000 }
	return json.Marshal(histogramJSON{
		Unit: "us", Count: h.h.TotalCount(), Mean: h.h.Mean() / 1000,
		P50: ms(50), P95: ms(95), P99: ms(99), P999: ms(99.9), Max: float64(h.h.Max()) / 1000,
		Hdr: string(encoded),
	})
}

// UnmarshalJSON reads the encoding. The percentiles beside it are ignored.
func (h *Histogram) UnmarshalJSON(data []byte) error {
	var wire histogramJSON
	if err := json.Unmarshal(data, &wire); err != nil {
		return err
	}
	decoded, err := hdrhistogram.Decode([]byte(wire.Hdr))
	if err != nil {
		return err
	}
	// The encoding does not keep the range, so the values go into a histogram that has ours.
	fresh := hdrhistogram.New(lowestMicros, highestMicros, digits)
	fresh.Merge(decoded)
	h.h = fresh
	return nil
}
