package main

import (
	"context"
	"errors"
	"fmt"
	"maps"
	"path/filepath"

	"golang.org/x/sync/errgroup"

	suiteArms "github.com/hai-hq/refhir/bench/internal/arms"
	"github.com/hai-hq/refhir/bench/internal/run"
	"github.com/hai-hq/refhir/bench/internal/target"
)

// manyTenants is scenario 12: the same cell in every tenant of the server at once, each with its
// own writer and clients. Each tenant's copy is a cell of its own, named after the tenant.
func (b *bench) manyTenants(ctx context.Context, s spec) error {
	tenants := b.t.Tenants
	if len(tenants) == 0 {
		b.r.Cells = append(b.r.Cells, &run.Cell{Name: s.name, Workload: "sync", Params: s.params, Repeat: b.repeat,
			Notes: []string{"not run: the server serves no tenants (give --tenants, or a targets file with tenants)"}})
		fmt.Printf("%-40s #%d  not run: no tenants\n", s.name, b.repeat)
		return nil
	}
	runs := make([]*run.Run, len(tenants))
	group, gctx := errgroup.WithContext(ctx)
	for i, name := range tenants {
		each := *b
		each.t = b.t.ForTenant(name)
		each.r, each.dir = &run.Run{}, ""
		runs[i] = each.r
		one := s
		one.name = s.name + "-" + name
		one.params = maps.Clone(s.params)
		one.params["tenant"], one.params["tenants"] = name, len(tenants)
		group.Go(func() error {
			_, err := each.cell(gctx, one)
			return err
		})
	}
	err := group.Wait()
	for _, r := range runs {
		b.r.Cells = append(b.r.Cells, r.Cells...)
	}
	if cerr := b.r.Checkpoint(b.dir); cerr != nil {
		return errors.Join(err, cerr)
	}
	return err
}

func (o *options) setupOf(t *target.Target) string {
	if o.setup != "" || t == nil {
		return o.setup
	}
	return t.Setup
}

// notRun writes a run.json that says why the server arm did not run.
func (o *options) notRun(ctx context.Context, t *target.Target, arm suiteArms.Arm, reason string) error {
	r, dir, err := run.New(o.Results, "sync", o.Tag(t, o.setup))
	if err != nil {
		return err
	}
	r.Local = o.Local
	if t != nil {
		if err := t.Describe(ctx, r); err != nil {
			return err
		}
	}
	r.Tier, r.Setup = o.tier, o.setupOf(t)
	r.Arm = arm.Describe(r.Server.Version, "")
	r.Arm.Status, r.Arm.Reason = run.ArmNotRun, reason
	r.Settings["scenarios"] = o.scenarios
	if err := r.Save(dir); err != nil {
		return err
	}
	fmt.Printf("server arm %s: not run: %s\nwrote %s\n", arm.Name, reason, filepath.Join(dir, "run.json"))
	return nil
}
