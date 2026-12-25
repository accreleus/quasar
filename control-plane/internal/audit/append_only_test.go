package audit

import (
	"io/fs"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"testing"
)

// TestNoStatementEditsTheActivityLog (#1856): a row is final once written. An outcome
// known later is its own row (RecordOutcome).
func TestNoStatementEditsTheActivityLog(t *testing.T) {
	edit := regexp.MustCompile(`(?i)\b(UPDATE|DELETE\s+FROM|TRUNCATE(\s+TABLE)?)\s+(ONLY\s+)?admin_activity\b`)
	inserts := 0
	err := filepath.WalkDir("../..", func(path string, d fs.DirEntry, err error) error {
		if err != nil || d.IsDir() || strings.HasSuffix(path, "_test.go") ||
			!strings.HasSuffix(path, ".go") && !strings.HasSuffix(path, ".sql") {
			return err
		}
		src, err := os.ReadFile(path)
		if err != nil {
			return err
		}
		if m := edit.Find(src); m != nil {
			t.Errorf("%s edits the append-only activity log: %s", path, m)
		}
		if strings.Contains(string(src), "INSERT INTO admin_activity") {
			inserts++
		}
		return nil
	})
	if err != nil {
		t.Fatal(err)
	}
	if inserts == 0 {
		t.Error("the scan found no insert either, so it did not read the sources")
	}
}
