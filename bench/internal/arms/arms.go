// Package arms holds the options of ReFHIR v1 that Suite D compares with plain ReFHIR, and the arms
// that turn them on. An arm turns an option on by configuration only, so every arm of a comparison
// runs the same build. bench/SUITE-D.md says which sub-suite uses which arm.
package arms

import (
	"fmt"
	"slices"
	"sort"
	"strings"

	"github.com/hai-hq/refhir/bench/internal/run"
	"github.com/hai-hq/refhir/bench/internal/target"
)

// Option is one setting of the design (docs/design/pluggable-backends.md).
type Option struct {
	Name string
	// Config is TOML added to the benchmark's config file. {objects_bucket}, {objects_region} and
	// {objects_endpoint} come from the harness's flags. {data} is the server's data folder, which
	// the machine that runs the server puts in.
	Config string
	// Section is the config section the server must read. A server that ignores it does not have
	// the option.
	Section string
	// Probe is a request that only a server with the option answers with a status other than 404.
	Probe string
	// Secret is an environment variable the server needs, which the harness makes for each run.
	Secret string
	// Waits names the build that the option waits for, for the reason of an arm that did not run.
	Waits string
}

// The options of ReFHIR v1, by name.
var Options = map[string]Option{
	"text-rows": {
		Name: "text-rows", Section: "search", Waits: "text and trigram rows",
		Config: "[search]\ntext_rows = true\n",
	},
	"tantivy": {
		Name: "tantivy", Section: "search", Waits: "the Tantivy search index",
		Config: "[search]\nbackend = \"tantivy\"\nroute = [\"token\", \"string\", \"date\", \"quantity\", \"text\", \"total\", \"sort\"]\nmax_lag = \"2s\"\n\n[search.tantivy]\ndir = \"{data}/search\"\nserve = \"each\"\n",
	},
	"commit-stream": {
		Name: "commit-stream", Section: "cluster", Probe: "/cluster/commits", Secret: "REFHIR_CLUSTER_SECRET", Waits: "the commit stream from the primary",
		Config: "[cluster]\ncommit_bus = \"primary\"\n",
	},
	"feed": {
		Name: "feed", Section: "events", Probe: "/$changes?since=0&_count=1", Waits: "the change feed endpoint",
		Config: "[events]\nfeed_endpoint = true\n",
	},
	"objects": {
		Name: "objects", Section: "objects", Waits: "S3-compatible object storage",
		Config: "[objects]\nbackend = \"s3\"\nendpoint = \"{objects_endpoint}\"\nregion = \"{objects_region}\"\nbucket = \"{objects_bucket}\"\nprefix = \"{objects_prefix}{tenant}/\"\nbinary_inline_limit = \"256KiB\"\n",
	},
}

// Arm is a configuration of the server that a sub-suite compares.
type Arm struct {
	Name    string
	Options []string
	// Store names the S3-compatible store of an objects arm: aws or garage.
	Store string
}

// The arms of Suite D. "database" is plain ReFHIR: the default configuration.
var All = []Arm{
	{Name: "database"},
	{Name: "text-rows", Options: []string{"text-rows"}},
	{Name: "tantivy", Options: []string{"tantivy"}},
	{Name: "notify"},
	{Name: "commit-stream", Options: []string{"commit-stream"}},
	{Name: "feed", Options: []string{"feed"}},
	{Name: "sub-hook"},
	{Name: "local"},
	{Name: "s3", Options: []string{"objects"}, Store: "aws"},
	{Name: "garage", Options: []string{"objects"}, Store: "garage"},
}

// Find returns the arm with the name.
func Find(name string) (Arm, error) {
	for _, a := range All {
		if a.Name == name {
			return a, nil
		}
	}
	names := make([]string, len(All))
	for i, a := range All {
		names[i] = a.Name
	}
	return Arm{}, fmt.Errorf("no arm %q: use %s", name, strings.Join(names, ", "))
}

// Plain reports whether the arm is the default configuration.
func (a Arm) Plain() bool { return len(a.Options) == 0 }

// Objects are the settings of the store of an objects arm.
type Objects struct {
	Endpoint, Region, Bucket, Prefix string
	// Env holds the access keys, as REFHIR_S3_* variables.
	Env map[string]string
}

// Variant is the server configuration of the arm. Arms with no option use the default
// configuration, so they share one prepared server.
func (a Arm) Variant(objects Objects) target.Variant {
	if a.Plain() {
		return target.Default
	}
	v := target.Variant{Name: a.Name, Env: map[string]string{}}
	for _, name := range a.Options {
		o := Options[name]
		config := strings.NewReplacer("{objects_endpoint}", objects.Endpoint, "{objects_region}", objects.Region,
			"{objects_bucket}", objects.Bucket, "{objects_prefix}", objects.Prefix).Replace(o.Config)
		if objects.Endpoint == "" {
			config = strings.Replace(config, "endpoint = \"\"\n", "", 1)
		}
		v.Config += config
		if o.Secret != "" {
			v.Secrets = append(v.Secrets, o.Secret)
		}
	}
	if slices.Contains(a.Options, "objects") {
		for key, value := range objects.Env {
			v.Env[key] = value
		}
	}
	return v
}

// Missing says why the server under test lacks an option of the arm, or "" when it has them all.
// ignored lists the config sections the server said it does not read, and status gives the status
// of a probe request.
func (a Arm) Missing(ignored []string, status func(path string) int) string {
	var why []string
	for _, name := range a.Options {
		o := Options[name]
		switch {
		case slices.Contains(ignored, o.Section):
			why = append(why, fmt.Sprintf("the server does not read [%s], so it has no %s (waits for %s)", o.Section, o.Name, o.Waits))
		case o.Probe != "" && status(o.Probe) == 404:
			why = append(why, fmt.Sprintf("the server answers 404 at %s, so it has no %s (waits for %s)", o.Probe, o.Name, o.Waits))
		}
	}
	return strings.Join(why, "; ")
}

// Describe is what run.json records about the arm. Each option is part of the server, so its
// version is the server's.
func (a Arm) Describe(serverVersion, storeVersion string) *run.Arm {
	out := &run.Arm{Name: a.Name, Status: run.ArmRan, Options: []run.ArmOption{}}
	for _, name := range a.Options {
		o := Options[name]
		out.Options = append(out.Options, run.ArmOption{Name: name, Config: strings.TrimSpace(o.Config), Version: serverVersion})
		if name == "objects" {
			out.Options = append(out.Options, run.ArmOption{Name: "store-" + a.Store, Version: storeVersion})
		}
	}
	return out
}

// WaitsFor lists, for each build that is not in the server yet, the arms that wait for it.
func WaitsFor() map[string][]string {
	out := map[string][]string{}
	for _, a := range All {
		for _, name := range a.Options {
			waits := Options[name].Waits
			out[waits] = append(out[waits], a.Name)
		}
	}
	for key := range out {
		sort.Strings(out[key])
		out[key] = slices.Compact(out[key])
	}
	return out
}
