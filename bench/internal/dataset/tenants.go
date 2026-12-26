package dataset

import (
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"
)

// Tenant is a part of a data set that goes into a tenant of its own: a list of shards.
type Tenant struct {
	Name   string   `json:"name"`
	Shards []string `json:"shards"`
}

// ReadTenants reads dir/tenants.json, which bench/data/build.sh writes for a scale with tenants.
// A data set without the file has no tenants.
func ReadTenants(dir string) ([]Tenant, error) {
	data, err := os.ReadFile(filepath.Join(dir, "tenants.json"))
	if errors.Is(err, os.ErrNotExist) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	var file struct {
		Tenants []Tenant `json:"tenants"`
	}
	if err := json.Unmarshal(data, &file); err != nil {
		return nil, fmt.Errorf("tenants.json: %w", err)
	}
	seen := map[string]string{}
	names := map[string]bool{}
	for _, t := range file.Tenants {
		if t.Name == "" || len(t.Shards) == 0 {
			return nil, fmt.Errorf("tenants.json: a tenant needs a name and shards")
		}
		if names[t.Name] {
			return nil, fmt.Errorf("tenants.json: two tenants are named %s", t.Name)
		}
		names[t.Name] = true
		for _, shard := range t.Shards {
			if other, ok := seen[shard]; ok {
				return nil, fmt.Errorf("tenants.json: %s is in %s and in %s", shard, other, t.Name)
			}
			seen[shard] = t.Name
		}
	}
	return file.Tenants, nil
}

// TenantDir is the folder of a tenant's manifests. rest takes it as --dataset.
func TenantDir(dir, tenant string) string { return filepath.Join(dir, "tenants", tenant) }

// FilesOf lists the Bundles of the tenant's shards, in the order Files gives.
func FilesOf(dir string, t Tenant) (shared, patients []string, err error) {
	shared, patients, err = Files(dir)
	if err != nil {
		return nil, nil, err
	}
	in := func(path string) bool {
		rel, err := filepath.Rel(dir, path)
		return err == nil && slices.Contains(t.Shards, strings.Split(filepath.ToSlash(rel), "/")[0])
	}
	shared = slices.DeleteFunc(shared, func(p string) bool { return !in(p) })
	patients = slices.DeleteFunc(patients, func(p string) bool { return !in(p) })
	if len(patients) == 0 {
		return nil, nil, fmt.Errorf("tenant %s has no patient Bundles", t.Name)
	}
	return shared, patients, nil
}

// DescribeTenant makes the manifest of one tenant.
func DescribeTenant(dir string, t Tenant, settings Settings) (*Manifest, error) {
	shared, patients, err := FilesOf(dir, t)
	if err != nil {
		return nil, err
	}
	return describe(shared, patients, settings)
}
