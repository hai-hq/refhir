package main

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"io"
	"math/rand/v2"
	"net/http"
	"strings"
	"sync/atomic"

	"github.com/hai-hq/refhir/bench/internal/dataset"
	"github.com/hai-hq/refhir/bench/internal/fhir"
	"github.com/hai-hq/refhir/bench/internal/load"
	"github.com/hai-hq/refhir/bench/internal/run"
)

const mib = 1 << 20

// payload is size bytes that do not compress, the same for each size.
func payload(size int, seed uint64) []byte {
	out := make([]byte, size)
	r := rand.New(rand.NewPCG(seed, uint64(size)))
	for i := 0; i < size; i += 8 {
		v := r.Uint64()
		for j := 0; j < 8 && i+j < size; j++ {
			out[i+j] = byte(v >> (8 * j))
		}
	}
	return out
}

func binaryBody(data []byte) []byte {
	return encode(object{"resourceType": "Binary", "contentType": "application/octet-stream", "data": base64.StdEncoding.EncodeToString(data)})
}

// createBinary stores a Binary and returns its id.
func (b *bench) createBinary(ctx context.Context, body []byte) (string, *fhir.Response, error) {
	resp, err := b.c.Write(ctx, http.MethodPost, "/Binary", body, nil)
	if err != nil {
		return "", nil, err
	}
	var got fhir.Resource
	_ = json.Unmarshal(resp.Body, &got)
	if got.ID == "" {
		got.ID = locationID(resp.Header.Get("Location"))
	}
	return got.ID, resp, nil
}

// createdVersion is the versionId a create or update gave: from the body, else from the ETag.
func createdVersion(resp *fhir.Response) string {
	var got fhir.Resource
	if json.Unmarshal(resp.Body, &got) == nil && got.Meta.VersionID != "" {
		return got.Meta.VersionID
	}
	return strings.Trim(strings.TrimPrefix(resp.Header.Get("ETag"), "W/"), `"`)
}

// locationID is the id in a Location such as .../Binary/<id>/_history/1.
func locationID(location string) string {
	var id string
	parts := bytes.Split([]byte(location), []byte("/"))
	for i, part := range parts {
		if string(part) == "Binary" && i+1 < len(parts) {
			id = string(parts[i+1])
		}
	}
	return id
}

// readBinary reads a Binary's bytes, raw or as a Binary resource, and says whether the server
// sent a redirect, such as one to a signed URL of the object store.
func (b *bench) readBinary(ctx context.Context, path string) ([]byte, int, bool, error) {
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, b.t.Primary+path, nil)
	if err != nil {
		return nil, 0, false, err
	}
	req.Header.Set("Accept", "application/octet-stream")
	if token, err := b.t.Token(ctx); err == nil && token != "" {
		req.Header.Set("Authorization", "Bearer "+token)
	}
	redirected := false
	client := *b.c.HTTP
	client.CheckRedirect = func(*http.Request, []*http.Request) error {
		redirected = true
		return nil
	}
	resp, err := client.Do(req)
	if err != nil {
		return nil, 0, redirected, err
	}
	defer resp.Body.Close()
	data, err := io.ReadAll(resp.Body)
	if err != nil {
		return nil, resp.StatusCode, redirected, err
	}
	var r struct {
		Type string `json:"resourceType"`
		Data string `json:"data"`
	}
	if json.Unmarshal(data, &r) == nil && r.Type == "Binary" {
		data, err = base64.StdEncoding.DecodeString(r.Data)
	}
	return data, resp.StatusCode, redirected, err
}

// binaries creates and reads Binaries of each size at each rate, half and half.
func (b *bench) binaries(ctx context.Context) error {
	for _, size := range b.d.binarySizes {
		data := payload(size*mib, 1)
		body := binaryBody(data)
		var pool []string
		for range 4 {
			id, resp, err := b.createBinary(ctx, body)
			if err != nil {
				return err
			}
			if resp.Status != http.StatusCreated || id == "" {
				b.skip(fmt.Sprintf("binary-%dmib", size), "binary", fmt.Sprintf("the server did not store a Binary of %d MiB: HTTP %d: %s", size, resp.Status, fhir.Diagnostics(resp.Body)))
				break
			}
			pool = append(pool, id)
		}
		if len(pool) < 4 {
			continue
		}
		for _, rate := range b.d.binaryRates {
			var redirects, reads atomic.Int64
			name := fmt.Sprintf("binary-%dmib-%g", size, rate)
			c, err := b.cell(ctx, name, "binary", rate, map[string]any{"mib": size}, func(ctx context.Context, n int64) load.Result {
				if n%2 == 0 {
					_, resp, err := b.createBinary(ctx, body)
					return answer("create", "binary", resp, err, http.StatusCreated, nil)
				}
				res := load.Result{Op: "read", Class: "binary"}
				got, status, redirected, err := b.readBinary(ctx, "/Binary/"+pool[n%int64(len(pool))])
				res.Status, res.Bytes = status, int64(len(got))
				reads.Add(1)
				if redirected {
					redirects.Add(1)
				}
				switch {
				case err != nil:
					res.Err = err.Error()
				case status != http.StatusOK:
					res.Err = fmt.Sprintf("HTTP %d, want 200", status)
				case !bytes.Equal(got, data):
					res.Err, res.Wrong = fmt.Sprintf("%d bytes came back, and they are not the %d stored", len(got), len(data)), true
				}
				return res
			})
			if err != nil {
				return err
			}
			c.Metrics["megabytes_per_s"] = c.Metrics["throughput_per_s"] * float64(size*mib) / 1e6
			c.Metrics["redirect_share"] = float64(redirects.Load()) / float64(max(1, reads.Load()))
		}
	}
	return nil
}

// objectsCompat checks that each Binary operation keeps the bytes, for sizes on both sides of the
// limit below which a Binary stays in the database.
func (b *bench) objectsCompat(ctx context.Context) error {
	if b.repeat > 1 {
		return nil
	}
	const inline = 256 * 1024
	c := &run.Cell{Name: "objects-compat", Workload: "objects-compat", Repeat: b.repeat}
	checks, failures := 0, 0
	fail := func(format string, args ...any) {
		failures++
		c.Notes = append(c.Notes, fmt.Sprintf(format, args...))
	}
	for i, size := range []int{1, inline - 1, inline + 1, 5 * mib} {
		first, second := payload(size, uint64(10+i)), payload(size, uint64(20+i))
		checks += 5
		id, resp, err := b.createBinary(ctx, binaryBody(first))
		if err != nil || resp.Status != http.StatusCreated || id == "" {
			fail("%d bytes: create failed: %v", size, err)
			continue
		}
		if got, status, _, err := b.readBinary(ctx, "/Binary/"+id); err != nil || status != http.StatusOK || !bytes.Equal(got, first) {
			fail("%d bytes: read gave HTTP %d and %d bytes: %v", size, status, len(got), err)
		}
		update := binaryBody(second)
		update = append(update[:len(update)-1], []byte(`,"id":"`+id+`"}`)...)
		if resp, err := b.c.Write(ctx, http.MethodPut, "/Binary/"+id, update, nil); err != nil || resp.Status != http.StatusOK {
			fail("%d bytes: update failed: %v", size, err)
		} else if got, _, _, err := b.readBinary(ctx, "/Binary/"+id); err != nil || !bytes.Equal(got, second) {
			fail("%d bytes: the read after the update does not give the new bytes", size)
		}
		version := createdVersion(resp)
		if got, status, _, err := b.readBinary(ctx, "/Binary/"+id+"/_history/"+version); err != nil || status != http.StatusOK || !bytes.Equal(got, first) {
			fail("%d bytes: the first version (%q) gave HTTP %d and %d bytes: %v", size, version, status, len(got), err)
		}
		if resp, err := b.c.Write(ctx, http.MethodDelete, "/Binary/"+id, nil, nil); err != nil || resp.Status >= 300 {
			fail("%d bytes: delete failed: %v", size, err)
		} else if _, status, _, _ := b.readBinary(ctx, "/Binary/"+id); status != http.StatusGone && status != http.StatusNotFound {
			fail("%d bytes: a read after the delete gave HTTP %d", size, status)
		}
	}
	c.Metrics = map[string]float64{"checks": float64(checks), "failures": float64(failures)}
	if err := b.add(ctx, c); err != nil {
		return err
	}
	fmt.Printf("%-22s #%d  %d checks, %d failed\n", "objects-compat", b.repeat, checks, failures)
	return nil
}

// exportGroup exports a Group of a tenth of the patients.
func (b *bench) exportGroup(ctx context.Context) error {
	if b.group == "" {
		total, err := dataset.Total(ctx, b.c, "/Patient?_summary=count")
		if err != nil {
			return err
		}
		ids, err := b.allIDs(ctx, "/Patient?_elements=id&_count=1000", nil)
		if err != nil {
			return err
		}
		ids = ids[:min(len(ids), max(1, total/10))]
		members := make([]any, len(ids))
		for i, id := range ids {
			members[i] = object{"entity": object{"reference": "Patient/" + id}}
		}
		group := object{"resourceType": "Group", "type": "person", "actual": true, "member": members,
			"identifier": []any{object{"system": benchSystem, "value": b.stock.mark()}}}
		resp, err := b.c.Write(ctx, http.MethodPost, "/Group", encode(group), nil)
		if err != nil {
			return err
		}
		var got fhir.Resource
		if resp.Status != http.StatusCreated || json.Unmarshal(resp.Body, &got) != nil || got.ID == "" {
			b.skip("export-group", "export-group", fmt.Sprintf("the server did not store the Group: HTTP %d: %s", resp.Status, fhir.Diagnostics(resp.Body)))
			return nil
		}
		b.group, b.groupSize = got.ID, len(ids)
	}
	c, got, err := b.exportCell(ctx, "export-group", "/Group/"+b.group+"/$export")
	if err != nil {
		b.skip("export-group", "export-group", err.Error())
		return nil
	}
	c.Params = map[string]any{"members": b.groupSize}
	c.Metrics["patients"] = float64(got.patients)
	if got.patients != b.groupSize {
		c.Notes = append(c.Notes, fmt.Sprintf("the export holds %d patients, and the Group has %d", got.patients, b.groupSize))
	}
	return nil
}

// skip adds a cell that says why it did not run, for a feature the server lacks.
func (b *bench) skip(name, workload, reason string) {
	b.r.Cells = append(b.r.Cells, &run.Cell{Name: name, Workload: workload, Repeat: b.repeat, Notes: []string{"not run: " + reason}})
	fmt.Printf("%-22s #%d  not run: %s\n", name, b.repeat, reason)
}
