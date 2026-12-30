package dataset

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"os"
	"path/filepath"
	"slices"
	"testing"
)

// The checksums of the cases that Describe and DescribeD give for the test data, by manifest
// version. When TestManifestVersions fails, a change altered the cases or their counts: raise the
// version and add a line for it. Do not change the line of a version that exists.
var (
	manifestSums = map[int]string{
		2: "f150555964570428676a605891ebba53635aa8d32d7b2b803464894ac938893b",
	}
	manifestDSums = map[int]string{
		2: "0bf40e19b38a8018d9d557d6946c73ffa71dd2c2a04ba24b61c73d02be9693be",
	}
)

func casesSum(t *testing.T, cases []Case) string {
	t.Helper()
	data, err := json.Marshal(cases)
	if err != nil {
		t.Fatal(err)
	}
	sum := sha256.Sum256(data)
	return hex.EncodeToString(sum[:])
}

func TestManifestVersions(t *testing.T) {
	m, err := Describe(writeSet(t), Settings{Scale: "test"})
	if err != nil {
		t.Fatal(err)
	}
	d, err := DescribeD(writeD(t), nil)
	if err != nil {
		t.Fatal(err)
	}
	if got := casesSum(t, m.Cases); got != manifestSums[ManifestVersion] {
		t.Errorf("the cases of manifest.json changed (%s): raise ManifestVersion", got)
	}
	if got := casesSum(t, d.Cases); got != manifestDSums[ManifestDVersion] {
		t.Errorf("the cases of manifest-d.json changed (%s): raise ManifestDVersion", got)
	}
}

func TestStale(t *testing.T) {
	dir := t.TempDir()
	put := func(name string, version int) {
		data, _ := json.Marshal(map[string]any{"version": version, "cases": []Case{}})
		if err := os.WriteFile(filepath.Join(dir, name), data, 0o644); err != nil {
			t.Fatal(err)
		}
	}
	for _, test := range []struct {
		manifest, manifestD int
		want                []string
	}{
		{0, 0, []string{"manifest.json", "manifest-d.json"}},
		{ManifestVersion - 1, ManifestDVersion, []string{"manifest.json"}},
		{ManifestVersion, 0, []string{"manifest-d.json"}},
		{ManifestVersion, ManifestDVersion, nil},
	} {
		_ = os.Remove(filepath.Join(dir, "manifest.json"))
		_ = os.Remove(filepath.Join(dir, "manifest-d.json"))
		if test.manifest > 0 {
			put("manifest.json", test.manifest)
		}
		if test.manifestD > 0 {
			put("manifest-d.json", test.manifestD)
		}
		got, err := Stale(dir)
		if err != nil {
			t.Fatal(err)
		}
		if !slices.Equal(got, test.want) {
			t.Errorf("versions %d and %d: stale %v, want %v", test.manifest, test.manifestD, got, test.want)
		}
	}
}
