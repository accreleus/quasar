// Package librarydrive is the control plane's half of library drives (accreleus/quasar#1831,
// control-api.md §Library drives): the admin routes, the path rules, the drive lock every
// mounts write takes, and the reads scheduling and dispatch make.
package librarydrive

import (
	"encoding/json"
	"errors"
	"fmt"
	"path"
	"regexp"
	"slices"
	"strings"
	"unicode"
	"unicode/utf8"

	"github.com/accreleus/quasar/control-plane/internal/mountpolicy"
)

const (
	maxPathBytes     = 1024
	maxNamesPerHost  = 64 // reserved names: roots and aliases, live and retired
	maxAliases       = maxNamesPerHost - 1
	maxEnabledPerApp = 4
	maxSubjects      = 500
)

// containerPathRe is library_drives.container_path's CHECK. The value is written into an
// environment value and libraryfolders.vdf, so the grammar is injection containment.
var containerPathRe = regexp.MustCompile(`^(/[A-Za-z0-9._-]+)+$`)

// reservedContainerTrees: control-api.md §Library drives, path rule 6.
var reservedContainerTrees = []string{
	"/proc", "/sys", "/dev", "/run", "/tmp", "/etc", "/usr", "/bin", "/sbin", "/lib", "/lib32",
	"/lib64", "/libx32", "/boot", "/root", "/var", "/opt/quasar", "/host-usr",
}

// under compares whole components: /mnt/ab is not under /mnt/a.
func under(root, p string) bool {
	return p == root || root == "/" || strings.HasPrefix(p, root+"/")
}

// Overlaps reports a equal to, under or containing b. Both are cleaned absolute paths.
func Overlaps(a, b string) bool { return under(a, b) || under(b, a) }

// sqlOverlaps is Overlaps for two SQL text expressions holding cleaned absolute paths.
func sqlOverlaps(a, b string) string {
	return "(" + a + "=" + b + " OR " + a + "='/' OR " + b + "='/' OR starts_with(" + a + "," + b +
		"||'/') OR starts_with(" + b + "," + a + "||'/'))"
}

// pathForm is path rule 1, which both paths share. Nothing is trimmed or rewritten.
func pathForm(p string) error {
	switch {
	case len(p) > maxPathBytes:
		return fmt.Errorf("is longer than %d bytes", maxPathBytes)
	case !strings.HasPrefix(p, "/"):
		return errors.New("must start with /")
	case p == "/":
		return errors.New("must not be /")
	case strings.HasSuffix(p, "/"):
		return errors.New("must not end with /")
	}
	for _, c := range strings.Split(p[1:], "/") {
		if c == "" || c == "." || c == ".." {
			return errors.New("must have no empty, . or .. component")
		}
	}
	return nil
}

// ValidHostPath applies path rules 1, 2, 4 and 5 to a drive's root or alias.
func ValidHostPath(h string) error {
	if err := pathForm(h); err != nil {
		return err
	}
	for i := 0; i < len(h); i++ {
		if b := h[i]; b < 0x20 || b == 0x7f || b == ':' || b == ',' || b == '\\' {
			return errors.New(`must hold no control byte, ":", "," or "\"`)
		}
	}
	if why := mountpolicy.SourceRefusal(h); why != "" {
		return errors.New(why)
	}
	return nil
}

// ValidContainerPath applies path rules 1, 3 and 6.
func ValidContainerPath(c string) error {
	if err := pathForm(c); err != nil {
		return err
	}
	if !containerPathRe.MatchString(c) {
		return errors.New("may hold only letters, digits, ., _ and - in each component")
	}
	for _, tree := range reservedContainerTrees {
		if Overlaps(c, tree) {
			return fmt.Errorf("overlaps the reserved container tree %s", tree)
		}
	}
	return nil
}

func nameSpace(r rune) bool {
	switch r {
	case 0x20, 0xa0, 0x1680, 0x2028, 0x2029, 0x202f, 0x205f, 0x3000:
		return true
	}
	return r >= 0x2000 && r <= 0x200a
}

// ValidName is the name rule of control-api.md §Library drives; the name is never trimmed.
func ValidName(name string) error {
	n := utf8.RuneCountInString(name)
	if !utf8.ValidString(name) || n < 1 || n > 64 {
		return errors.New("name must be 1 to 64 characters")
	}
	for _, r := range name {
		if unicode.Is(unicode.Cc, r) {
			return errors.New("name must hold no control character")
		}
	}
	first, _ := utf8.DecodeRuneInString(name)
	last, _ := utf8.DecodeLastRuneInString(name)
	if nameSpace(first) || nameSpace(last) {
		return errors.New("name must not start or end with white space")
	}
	return nil
}

// decodeMounts reads a `mounts` JSON value leniently: an app's runtime_spec is opaque to its
// write path, so anything that is not a string entry is skipped, as the agent cannot mount it.
func decodeMounts(raw json.RawMessage) []string {
	var items []json.RawMessage
	if len(raw) == 0 || json.Unmarshal(raw, &items) != nil {
		return nil
	}
	var out []string
	for _, item := range items {
		var m string
		if json.Unmarshal(item, &m) == nil {
			out = append(out, m)
		}
	}
	return out
}

// SpecMounts is the `mounts` of a runtime_spec, read leniently. It takes every key a reader
// could take for it: Go's decoder matches keys without case, SQL and the agent match exactly,
// so {"mounts":[root],"Mounts":[]} must not read as no mounts.
func SpecMounts(spec json.RawMessage) []string {
	var v map[string]json.RawMessage
	if len(spec) == 0 || json.Unmarshal(spec, &v) != nil {
		return nil
	}
	var out []string
	for k, raw := range v {
		if strings.EqualFold(k, "mounts") {
			out = append(out, decodeMounts(raw)...)
		}
	}
	return out
}

// mountPaths returns the cleaned absolute path in field i (0 the source, 1 the destination)
// of each src:dst[:opts] entry, sorted, each once.
func mountPaths(mounts []string, i int) []string {
	out := []string{}
	for _, m := range mounts {
		parts := strings.SplitN(m, ":", 3)
		if len(parts) < 2 || !strings.HasPrefix(parts[i], "/") {
			continue
		}
		out = append(out, path.Clean(parts[i]))
	}
	slices.Sort(out)
	return slices.Compact(out)
}

// MountSources is what sessions.mount_sources records for these mounts: never nil.
func MountSources(mounts []string) []string { return mountPaths(mounts, 0) }

// MountDests is the cleaned destination of each mount.
func MountDests(mounts []string) []string { return mountPaths(mounts, 1) }
