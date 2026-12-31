package main

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"fmt"
	"os/exec"
	"slices"
	"strings"
	"time"

	"github.com/hai-hq/refhir/bench/internal/run"
	"github.com/hai-hq/refhir/bench/internal/target"
)

// coldStart times a start to /readyz: with an empty database, with the prepared one, and from the
// Docker image. It starts the server itself, so it runs on the server's machine.
func (o *options) coldStart(ctx context.Context) error {
	if !o.Local {
		return fmt.Errorf("a start is timed on the server's own machine: run it there with --local --on-server --workloads coldstart")
	}
	r, dir, err := run.New(o.Results, "rest", o.Tag(nil, ""))
	if err != nil {
		return err
	}
	packages := "bundle"
	if o.Bundle == "" {
		packages = "r4-fixture"
	}
	add := func(name string, repeat int, took time.Duration) {
		r.Cells = append(r.Cells, &run.Cell{Name: name, Workload: "coldstart", Repeat: repeat, Params: map[string]any{"packages": packages}, Metrics: map[string]float64{"ready_s": took.Seconds()}})
		fmt.Printf("%-22s #%d  ready after %.2f s\n", name, repeat, took.Seconds())
	}
	described := false
	for repeat := 1; repeat <= o.Repeats; repeat++ {
		for _, variant := range []target.Variant{{Empty: true}, {}} {
			name := "start-prepared"
			if variant.Empty {
				name = "start-empty"
			} else if o.Prepared == "" {
				continue
			}
			t, err := target.Open(ctx, o.Options, variant)
			if err != nil {
				return err
			}
			add(name, repeat, t.ReadyAfter())
			// The run describes the last kind of start, and each cell says which it was.
			if !described {
				described = true
				err = t.Describe(ctx, r)
			}
			if err == nil && repeat == o.Repeats {
				err = t.Finish(ctx, r)
			}
			t.Close()
			if err != nil {
				return err
			}
		}
		if o.image != "" {
			took, err := startImage(ctx, o.image)
			if err != nil {
				return err
			}
			add("start-image", repeat, took)
		}
	}
	if o.onServer {
		r.Local = false
		r.Machines = slices.DeleteFunc(r.Machines, func(m run.Machine) bool { return m.Role != "server" })
	}
	if o.image != "" {
		r.Settings["image"] = o.image
	}
	if err := r.Save(dir); err != nil {
		return err
	}
	fmt.Println("wrote", dir+"/run.json")
	return nil
}

// startImage times the image with its own settings, from `docker run` to /readyz. The image has to
// be on the machine already: a download is not a start.
func startImage(ctx context.Context, image string) (time.Duration, error) {
	if err := exec.CommandContext(ctx, "docker", "image", "inspect", image).Run(); err != nil {
		return 0, fmt.Errorf("the image %s is not on this machine: pull it first", image)
	}
	raw := make([]byte, 6)
	_, _ = rand.Read(raw)
	name := "refhir-bench-" + hex.EncodeToString(raw)
	defer func() { _ = exec.Command("docker", "rm", "-f", "-v", name).Run() }()
	start := time.Now()
	if out, err := exec.CommandContext(ctx, "docker", "run", "-d", "--name", name, "-p", "127.0.0.1::8080", "-e", "REFHIR_ALLOW_UNAUTHENTICATED=1", image).CombinedOutput(); err != nil {
		return 0, fmt.Errorf("docker run: %w: %s", err, out)
	}
	port, err := exec.CommandContext(ctx, "docker", "port", name, "8080/tcp").Output()
	if err != nil {
		return 0, fmt.Errorf("docker port: %w", err)
	}
	address := strings.TrimSpace(strings.SplitN(string(port), "\n", 2)[0])
	if err := target.WaitReady(ctx, "http://"+address, 3*time.Minute); err != nil {
		log, _ := exec.CommandContext(ctx, "docker", "logs", "--tail", "20", name).CombinedOutput()
		return 0, fmt.Errorf("%w\n%s", err, log)
	}
	return time.Since(start), nil
}
