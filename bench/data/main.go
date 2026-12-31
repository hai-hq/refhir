// data describes, loads and prepares the benchmark data sets that build.sh generates.
//
//	go run ./data manifest --dir sets/S           write manifest.json, manifest-d.json, and tenants/
//	go run ./data manifest-d --dir sets/S         write manifest-d.json and the tenants' manifests
//	go run ./data load --dir sets/S --url http://…   load a running server, and list what it refuses
//	go run ./data prepare --dir sets/S            make the database files the suites start from, with `refhir import`
//	go run ./data prepare --dir sets/S --import off  the same, loaded through the API
//	go run ./data prepare --dir sets/S --check    check the databases of an earlier prepare against manifest.json again
//	go run ./data stale --dir sets/S              list the manifests to write again: missing, or from an older harness
package main

import (
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"os"
	"os/signal"
	"path/filepath"
	"strings"
	"time"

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
		return fmt.Errorf("say what to do: manifest, manifest-d, stale, load or prepare")
	}
	command := args[0]
	fs := flag.NewFlagSet("data "+command, flag.ExitOnError)
	dir := fs.String("dir", "", "the data set's folder, which holds settings.json and the Bundles")
	threads := fs.Int("threads", 8, "connections to load with")
	url := fs.String("url", "http://127.0.0.1:8080", "load: the server")
	backends := fs.String("backends", "sqlite,postgres", "prepare: which databases to make")
	importMode := fs.String("import", "on", "prepare: on loads with `refhir import`, off through the API, auto with import for scales that start with M or L")
	check := fs.Bool("check", false, "prepare: check the databases of an earlier prepare against manifest.json, without a new load")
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
		if err := write(filepath.Join(*dir, "manifest.json"), m); err != nil {
			return err
		}
		return manifestD(*dir, settings, true)
	case "manifest-d":
		m, err := dataset.Read(*dir)
		if err != nil {
			return err
		}
		return manifestD(*dir, m.Settings, false)
	case "stale":
		stale, err := dataset.Stale(*dir)
		for _, name := range stale {
			fmt.Println(name)
		}
		return err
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
		return prepare(ctx, shared, *dir, *threads, *backends, *importMode, *check)
	}
	return fmt.Errorf("no command %q", command)
}

// manifestD writes manifest-d.json, the search cases of Suite D. For a data set with tenants it
// writes tenants/<name>/manifest.json and manifest-d.json too: each tenant's searches have answers of
// their own. tenants says whether to write the tenants' manifest.json, which manifest-d keeps.
func manifestD(dir string, settings dataset.Settings, tenants bool) error {
	d, err := dataset.DescribeD(dir, nil)
	if err != nil {
		return err
	}
	fmt.Printf("%d search cases of Suite D\n", len(d.Cases))
	if err := write(filepath.Join(dir, "manifest-d.json"), d); err != nil {
		return err
	}
	list, err := dataset.ReadTenants(dir)
	if err != nil {
		return err
	}
	for _, t := range list {
		out := dataset.TenantDir(dir, t.Name)
		if err := os.MkdirAll(out, 0o755); err != nil {
			return err
		}
		if _, err := os.Stat(filepath.Join(out, "manifest.json")); tenants || err != nil {
			m, err := dataset.DescribeTenant(dir, t, settings)
			if err != nil {
				return err
			}
			if err := write(filepath.Join(out, "manifest.json"), m); err != nil {
				return err
			}
		}
		td, err := dataset.DescribeD(dir, &t)
		if err != nil {
			return err
		}
		if err := write(filepath.Join(out, "manifest-d.json"), td); err != nil {
			return err
		}
		fmt.Printf("tenant %s: %d shards, %d search cases of Suite D\n", t.Name, len(t.Shards), len(td.Cases))
	}
	return nil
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
func prepare(ctx context.Context, o *target.Options, dir string, threads int, backends, importMode string, check bool) error {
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
		out := filepath.Join(dir, name)
		if check {
			err = checkOne(ctx, *o, backend, out, m)
		} else {
			err = prepareOne(ctx, *o, backend, dir, out, threads, m, useImport)
		}
		if err != nil {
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
	packages, err := target.PackagesOf(&o)
	if err != nil {
		return err
	}
	verified := dataset.Verify(ctx, fhir.New(t.Primary, t.Reads(), nil, 4), m)
	if err := save(out, packages, verified, func(path string) error { return t.Snapshot(ctx, path) }); err != nil {
		return err
	}
	info, err := os.Stat(out)
	if err != nil {
		return err
	}
	fmt.Printf("%s: %.1f MB\n", out, float64(info.Size())/1e6)
	return nil
}

// save writes the database to out, and out.packages last. A database that fails the check against
// manifest.json is saved too, with out.unchecked, so that `data prepare --check` checks it again
// without a new load.
func save(out, packages string, verified error, snapshot func(string) error) error {
	if err := snapshot(out); err != nil {
		return errors.Join(verified, err)
	}
	if verified != nil {
		if err := os.WriteFile(out+".unchecked", nil, 0o644); err != nil {
			return errors.Join(verified, err)
		}
	}
	if err := os.WriteFile(out+".packages", []byte(packages), 0o644); err != nil {
		return errors.Join(verified, err)
	}
	if verified != nil {
		return fmt.Errorf("%w\n%s holds the database: correct manifest.json, then run `data prepare --check`", verified, out)
	}
	return checked(out)
}

// checked marks out as checked against the manifest.json of now.
func checked(out string) error {
	now := time.Now()
	if err := os.Chtimes(out+".packages", now, now); err != nil {
		return err
	}
	if err := os.Remove(out + ".unchecked"); err != nil && !errors.Is(err, os.ErrNotExist) {
		return err
	}
	return nil
}

// checkOne starts a server from the database an earlier prepare saved, and checks it against m.
func checkOne(ctx context.Context, o target.Options, backend, out string, m *dataset.Manifest) error {
	o.Local, o.Backend, o.Prepared, o.Import = true, backend, out, nil
	t, err := target.Open(ctx, &o, target.Default)
	if err != nil {
		return err
	}
	defer t.Close()
	if err := dataset.Verify(ctx, fhir.New(t.Primary, t.Reads(), nil, 4), m); err != nil {
		return fmt.Errorf("%w\n%s holds the database", err, out)
	}
	fmt.Printf("%s: checked against manifest.json\n", out)
	return checked(out)
}

func write(path string, value any) error {
	data, err := json.MarshalIndent(value, "", " ")
	if err != nil {
		return err
	}
	return os.WriteFile(path, append(data, '\n'), 0o644)
}
