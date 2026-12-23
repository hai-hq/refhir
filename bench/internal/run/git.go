package run

import (
	"os/exec"
	"strings"
)

func git(args ...string) string {
	out, err := exec.Command("git", args...).Output()
	if err != nil {
		return ""
	}
	return strings.TrimSpace(string(out))
}

// SourceCommit is the commit of the checkout the harness runs in, for a server built from it.
func SourceCommit() string { return git("rev-parse", "HEAD") }
