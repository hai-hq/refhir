// Package dataset reads the Synthea output of bench/data: it counts what is in it, works out how
// many matches each benchmark search must have, and loads it into a server.
package dataset

import (
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"strings"
	"sync"
	"time"
)

// ManifestVersion is the version of manifest.json. Raise it when the format changes, or when a change
// to the cases can change an expected count. TestManifestVersions fails until you do.
const ManifestVersion = 2

// Settings are how the data was generated. bench/data/build.sh writes them.
type Settings struct {
	Scale         string `json:"scale"`
	Synthea       string `json:"synthea"`
	JarSHA256     string `json:"jar_sha256"`
	Seed          int64  `json:"seed"`
	Shards        int    `json:"shards"`
	Patients      int    `json:"patients_asked"`
	ReferenceDate string `json:"reference_date"`
	Location      string `json:"location"`
	// YearsOfHistory is Synthea's exporter.years_of_history when the scale sets one (M1).
	YearsOfHistory int `json:"years_of_history,omitempty"`
}

// Manifest describes a data set.
type Manifest struct {
	Version  int      `json:"version"`
	Settings Settings `json:"settings"`
	// Resources counts each type as the server stores it: a hospital that several files create on
	// condition that it is not there is one.
	Resources      map[string]int `json:"resources"`
	TotalResources int            `json:"total_resources"`
	Files          int            `json:"files"`
	TotalBytes     int64          `json:"total_bytes"`
	LargestBytes   int64          `json:"largest_file_bytes"`
	Cases          []Case         `json:"cases"`
}

// Case is a search with the answer it must give on this data.
type Case struct {
	// Name is the row of the report, such as "token" or "chain".
	Name string `json:"name"`
	Type string `json:"type"`
	// Path is the request, after the base address. {patient} stands for the server's id of Patient.
	Path string `json:"path"`
	// Patient is the Synthea identifier of a patient, for a path that names one.
	Patient string `json:"patient,omitempty"`
	// Expect is the total number of matches.
	Expect int `json:"expect"`
	// Check says what else must be true: see bench/rest. Empty for the total alone.
	Check string `json:"check,omitempty"`
	// Counts is the number of resources of each type an $everything must return.
	Counts map[string]int `json:"counts,omitempty"`
}

// SyntheaID is the identifier system Synthea gives its own ids.
const SyntheaID = "https://github.com/synthetichealth/synthea"

// Files lists the Bundles of a data folder in the order they load: hospitals, then practitioners,
// which the patients refer to, then the patients.
func Files(dir string) (shared, patients []string, err error) {
	err = filepath.WalkDir(dir, func(path string, d os.DirEntry, err error) error {
		if err != nil || d.IsDir() || filepath.Ext(path) != ".json" || filepath.Base(filepath.Dir(path)) != "fhir" {
			return err
		}
		name := filepath.Base(path)
		if strings.HasPrefix(name, "hospitalInformation") || strings.HasPrefix(name, "practitionerInformation") {
			shared = append(shared, path)
		} else {
			patients = append(patients, path)
		}
		return nil
	})
	if err == nil && len(patients) == 0 {
		err = fmt.Errorf("no patient Bundles under %s", dir)
	}
	slices.SortFunc(shared, func(a, b string) int { return strings.Compare(filepath.Base(a)+a, filepath.Base(b)+b) })
	slices.Sort(patients)
	return shared, patients, err
}

// Dirs lists the folders that hold the Bundles of a data folder, for `refhir import`, and how many
// Bundles and bytes they hold.
func Dirs(dir string) (dirs []string, bundles int, bytes int64, err error) {
	shared, patients, err := Files(dir)
	if err != nil {
		return nil, 0, 0, err
	}
	seen := map[string]bool{}
	for _, path := range append(shared, patients...) {
		info, err := os.Stat(path)
		if err != nil {
			return nil, 0, 0, err
		}
		bytes += info.Size()
		if parent := filepath.Dir(path); !seen[parent] {
			seen[parent] = true
			dirs = append(dirs, parent)
		}
	}
	slices.Sort(dirs)
	return dirs, len(shared) + len(patients), bytes, nil
}

type object = map[string]any

// bundle is one patient's file.
type bundle struct {
	byType map[string][]object
	id     string // the patient's Synthea identifier
	texts  map[string][][2][]string
}

func readBundle(path string) (*bundle, []object, int64, error) {
	data, err := os.ReadFile(path)
	if err != nil {
		return nil, nil, 0, err
	}
	var raw struct {
		Entry []struct {
			Resource object `json:"resource"`
			Request  object `json:"request"`
		} `json:"entry"`
	}
	if err := json.Unmarshal(data, &raw); err != nil {
		return nil, nil, 0, fmt.Errorf("%s: %w", path, err)
	}
	b := &bundle{byType: map[string][]object{}}
	requests := make([]object, 0, len(raw.Entry))
	for _, e := range raw.Entry {
		t := str(e.Resource, "resourceType")
		b.byType[t] = append(b.byType[t], e.Resource)
		requests = append(requests, object{"type": t, "ifNoneExist": e.Request["ifNoneExist"]})
	}
	if p := b.byType["Patient"]; len(p) == 1 {
		for _, id := range list(p[0], "identifier") {
			if str(id, "system") == SyntheaID {
				b.id = str(id, "value")
			}
		}
	}
	return b, requests, int64(len(data)), nil
}

func str(o object, key string) string { s, _ := o[key].(string); return s }

func child(o object, key string) object { c, _ := o[key].(object); return c }

func list(o object, key string) []object {
	items, _ := o[key].([]any)
	out := make([]object, 0, len(items))
	for _, item := range items {
		if m, ok := item.(object); ok {
			out = append(out, m)
		}
	}
	return out
}

// codings are the system|code pairs of a CodeableConcept.
func codings(o object, key string) []string {
	var out []string
	for _, c := range list(child(o, key), "coding") {
		out = append(out, str(c, "system")+"|"+str(c, "code"))
	}
	return out
}

func quantity(o object) (value float64, unit string, ok bool) {
	q := child(o, "valueQuantity")
	value, ok = q["value"].(float64)
	return value, str(q, "code"), ok && str(q, "system") == "http://unitsofmeasure.org"
}

func effective(o object) (time.Time, bool) {
	t, err := time.Parse(time.RFC3339, str(o, "effectiveDateTime"))
	return t, err == nil
}

// each runs visit on every patient Bundle, several at once. visit must not touch shared state;
// merge is called with its result, one call at a time.
func each[T any](paths []string, visit func(*bundle) T, merge func(*bundle, int64, T)) error {
	var mu sync.Mutex
	var first error
	work := make(chan string)
	var wg sync.WaitGroup
	for range min(runtime.NumCPU(), 8) {
		wg.Go(func() {
			for path := range work {
				b, _, size, err := readBundle(path)
				if err == nil && b.id == "" {
					err = fmt.Errorf("%s has no patient with a Synthea identifier", path)
				}
				if err != nil {
					mu.Lock()
					if first == nil {
						first = err
					}
					mu.Unlock()
					continue
				}
				got := visit(b)
				mu.Lock()
				merge(b, size, got)
				mu.Unlock()
			}
		})
	}
	for _, path := range paths {
		work <- path
	}
	close(work)
	wg.Wait()
	return first
}

// Read loads dir/manifest.json.
func Read(dir string) (*Manifest, error) {
	path := filepath.Join(dir, "manifest.json")
	data, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}
	var m Manifest
	if err := json.Unmarshal(data, &m); err != nil {
		return nil, fmt.Errorf("%s: %w", path, err)
	}
	if m.Version != ManifestVersion {
		return nil, fmt.Errorf("%s: version %d, and this harness reads version %d: run `go run ./data manifest` again", path, m.Version, ManifestVersion)
	}
	return &m, nil
}

// Stale lists the manifests of dir that this harness must write again: a missing one, and one with
// another version, whose expected counts can be wrong.
func Stale(dir string) ([]string, error) {
	var stale []string
	for _, f := range []struct {
		name    string
		version int
	}{{"manifest.json", ManifestVersion}, {"manifest-d.json", ManifestDVersion}} {
		data, err := os.ReadFile(filepath.Join(dir, f.name))
		if errors.Is(err, fs.ErrNotExist) {
			stale = append(stale, f.name)
			continue
		}
		if err != nil {
			return nil, err
		}
		var v struct {
			Version int `json:"version"`
		}
		if err := json.Unmarshal(data, &v); err != nil {
			return nil, fmt.Errorf("%s: %w", f.name, err)
		}
		if v.Version != f.version {
			stale = append(stale, f.name)
		}
	}
	return stale, nil
}
