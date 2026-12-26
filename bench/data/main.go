// data describes, loads and prepares the benchmark data sets that build.sh generates.
//
//	go run ./data manifest --dir sets/S           write manifest.json
//	go run ./data load --dir sets/S --url http://…   load a running server, and list what it refuses
//	go run ./data prepare --dir sets/S            make the database files the suites start from
//	go run ./data prepare --dir sets/M --import on  the same, loaded with `refhir import`
package main

import (
	"context"
	"encoding/json"
	"flag"
	"fmt"
	"os"
	"os/signal"
	"path/filepath"
	"strings"

	"github.com/hai-hq/refhir/bench/internal/dataset"
	"github.com/hai-hq/refhir/bench/internal/fhir"
	"github.com/hai-hq/refhir/bench/internal/target"
)

func main() {
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt)
	defer stop()
	if err := run(ctx, os.Args[1:]); err != nil {
		fmt.Fprintln(os.Stderr, "data:", err)
		os.Exit(1)
	}
}

func run(ctx context.Context, args []string) error {
	if len(args) == 0 {
		return fmt.Errorf("say what to do: manifest, load or prepare")
	}
	command := args[0]
	fs := flag.NewFlagSet("data "+command, flag.ExitOnError)
	dir := fs.String("dir", "", "the data set's folder, which holds settings.json and the Bundles")
	threads := fs.Int("threads", 8, "connections to load with")
	url := fs.String("url", "http://127.0.0.1:8080", "load: the server")
	backends := fs.String("backends", "sqlite,postgres", "prepare: which databases to make")
	importMode := fs.String("import", "auto", "prepare: on loads with `refhir import`, off through the API, auto with import for scales that start with M or L")
	shared := target.Flags(fs)
	_ = fs.Parse(args[1:])
	if *dir == "" {
		return fmt.Errorf("--dir is needed")
	}
	switch command {
	case "manifest":
		var settings dataset.Settings
		data, err := os.ReadFile(filepath.Join(*dir, "settings.json"))
		if err != nil {
			return err
		}
		if err := json.Unmarshal(data, &settings); err != nil {
			return err
		}
		m, err := dataset.Describe(*dir, settings)
		if err != nil {
			return err
		}
		fmt.Printf("%d resources in %d files, %.1f MB, %d search cases\n", m.TotalResources, m.Files, float64(m.TotalBytes)/1e6, len(m.Cases))
		return write(filepath.Join(*dir, "manifest.json"), m)
	case "load":
		loaded, err := load(ctx, fhir.New(*url, []string{*url}, nil, *threads), *dir, *threads)
		if err != nil {
			return err
		}
		if len(loaded.Refusals) > 0 {
			return fmt.Errorf("the server refused some of the data")
		}
		return nil
	case "prepare":
		return prepare(ctx, shared, *dir, *threads, *backends, *importMode)
	}
	return fmt.Errorf("no command %q", command)
}

func load(ctx context.Context, c *fhir.Client, dir string, threads int) (*dataset.Loaded, error) {
	loaded, err := dataset.Load(ctx, c, dir, threads, nil)
	if err != nil {
		return nil, err
	}
	fmt.Printf("%d resources in %.1f s (%.0f/s) on %d connections\n", loaded.Resources, loaded.Seconds, float64(loaded.Resources)/loaded.Seconds, threads)
	for _, r := range loaded.Refusals {
		fmt.Printf("REFUSED %d Bundles: %s\n  for example %s\n", r.Bundles, r.Reason, r.Example)
	}
	return loaded, nil
}

// prepare loads the data into a server of its own for each database, and saves the database.
func prepare(ctx context.Context, o *target.Options, dir string, threads int, backends, importMode string) error {
	m, err := dataset.Read(dir)
	if err != nil {
		return err
	}
	useImport, err := importFor(importMode, m.Settings.Scale)
	if err != nil {
		return err
	}
	files := map[string]string{target.SQLite: "refhir.sqlite", target.Postgres: "refhir.dump"}
	for _, backend := range splitList(backends) {
		name, ok := files[backend]
		if !ok {
			return fmt.Errorf("no database %q", backend)
		}
		if err := prepareOne(ctx, *o, backend, dir, filepath.Join(dir, name), threads, m, useImport); err != nil {
			return fmt.Errorf("%s: %w", backend, err)
		}
	}
	return nil
}

// importFor says whether to load with `refhir import`. Through the API a large set takes days.
func importFor(mode, scale string) (bool, error) {
	switch mode {
	case "on":
		return true, nil
	case "off":
		return false, nil
	case "auto":
		return strings.HasPrefix(scale, "M") || strings.HasPrefix(scale, "L"), nil
	}
	return false, fmt.Errorf("--import is on, off or auto, not %q", mode)
}

func prepareOne(ctx context.Context, o target.Options, backend, dir, out string, threads int, m *dataset.Manifest, useImport bool) error {
	o.Local, o.Backend, o.Prepared = true, backend, ""
	var bundles int
	var bytes int64
	if useImport {
		dirs, n, size, err := dataset.Dirs(dir)
		if err != nil {
			return err
		}
		o.Import, bundles, bytes = dirs, n, size
	}
	t, err := target.Open(ctx, &o, target.Default)
	if err != nil {
		return err
	}
	defer t.Close()
	var loaded *dataset.Loaded
	if t.Imported != nil {
		loaded = &dataset.Loaded{
			Method:    "import",
			Bundles:   bundles,
			Resources: t.Imported.Resources,
			Bytes:     bytes,
			Seconds:   t.Imported.Seconds,
			Refusals:  []dataset.Refusal{},
		}
		fmt.Printf("%d resources in %.1f s (%.0f/s) with refhir import\n", loaded.Resources, loaded.Seconds, float64(loaded.Resources)/loaded.Seconds)
	} else if loaded, err = load(ctx, fhir.New(t.Primary, t.Reads(), nil, threads), dir, threads); err != nil {
		return err
	}
	if err := write(filepath.Join(dir, "load-"+backend+".json"), loaded); err != nil {
		return err
	}
	if len(loaded.Refusals) > 0 {
		return fmt.Errorf("the server refused some of the data, so no database is saved")
	}
	c := fhir.New(t.Primary, t.Reads(), nil, 4)
	if err := dataset.Verify(ctx, c, m); err != nil {
		return err
	}
	if err := t.Snapshot(ctx, out); err != nil {
		return err
	}
	packages, err := target.PackagesOf(&o)
	if err != nil {
		return err
	}
	if err := os.WriteFile(out+".packages", []byte(packages), 0o644); err != nil {
		return err
	}
	info, err := os.Stat(out)
	if err != nil {
		return err
	}
	fmt.Printf("%s: %.1f MB\n", out, float64(info.Size())/1e6)
	return nil
}

func write(path string, value any) error {
	data, err := json.MarshalIndent(value, "", " ")
	if err != nil {
		return err
	}
	return os.WriteFile(path, append(data, '\n'), 0o644)
}
