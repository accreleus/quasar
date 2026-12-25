package agentws

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"regexp"
	"slices"

	"github.com/jackc/pgx/v5"
)

// The capacity.compat_tools grammar (agent-api.md §capacity, amendment 56); a tool outside it is
// dropped rather than failing the report.
var (
	compatNameRe = regexp.MustCompile(`^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$`)
	compatTagRe  = regexp.MustCompile(`^GE-Proton[0-9]{1,3}-[0-9]{1,4}$`)
	compatSHARe  = regexp.MustCompile(`^[0-9a-f]{128}$`)
)

type compatToolsReport struct {
	FreeBytes *int64 `json:"free_bytes"`
	Tools     []struct {
		Name   string `json:"name"`
		Tag    string `json:"tag"`
		SHA512 string `json:"sha512"`
		Bytes  int64  `json:"bytes"`
	} `json:"tools"`
}

// forgetHostCompatTools drops the host's installed set. A connection without compat_tools_v1 can
// never replace it, and §Usable counts a tool only on a connection that advertised the
// capability, so rows left by an earlier v1 connection would still place launches.
func (s *agentStore) forgetHostCompatTools(ctx context.Context, hostID string) error {
	_, err := s.pool.Exec(ctx, `DELETE FROM host_compat_tools WHERE host_id = $1::uuid`, hostID)
	return err
}

// upsertHostCompatTools replaces the host's installed set wholesale and reports whether it
// changed. A report without the field keeps the stored set.
func (s *agentStore) upsertHostCompatTools(ctx context.Context, hostID string, raw json.RawMessage) (bool, error) {
	if len(raw) == 0 || string(raw) == "null" {
		return false, nil
	}
	var rep compatToolsReport
	if err := json.Unmarshal(raw, &rep); err != nil {
		return false, fmt.Errorf("decode compat_tools: %w", err)
	}
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return false, err
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	// Host row first, the order host delete and readinessgate use: taking tool rows first
	// deadlocks (40P01) with a delete's cascade (#1835). A deleted host has no set to replace.
	err = tx.QueryRow(ctx, `SELECT 1 FROM hosts WHERE id = $1::uuid FOR NO KEY UPDATE`, hostID).Scan(new(int))
	if errors.Is(err, pgx.ErrNoRows) {
		return false, nil
	}
	if err != nil {
		return false, err
	}
	rows, err := tx.Query(ctx, `SELECT name || '/' || sha512 FROM host_compat_tools WHERE host_id = $1::uuid ORDER BY 1`, hostID)
	if err != nil {
		return false, err
	}
	var before []string
	for rows.Next() {
		var k string
		if err := rows.Scan(&k); err != nil {
			rows.Close()
			return false, err
		}
		before = append(before, k)
	}
	rows.Close()
	if err := rows.Err(); err != nil {
		return false, err
	}
	if _, err := tx.Exec(ctx, `DELETE FROM host_compat_tools WHERE host_id = $1::uuid`, hostID); err != nil {
		return false, err
	}
	var after, names, tags, shas []string
	var sizes []int64
	for _, t := range rep.Tools {
		if !compatNameRe.MatchString(t.Name) || !compatTagRe.MatchString(t.Tag) || !compatSHARe.MatchString(t.SHA512) || t.Bytes < 0 {
			continue
		}
		names, tags, shas, sizes = append(names, t.Name), append(tags, t.Tag), append(shas, t.SHA512), append(sizes, t.Bytes)
		after = append(after, t.Name+"/"+t.SHA512)
	}
	// One statement: the host row lock above stalls heartbeat and capacity writes, and a report
	// can carry thousands of tools.
	if _, err := tx.Exec(ctx, `INSERT INTO host_compat_tools (host_id, name, tag, sha512, bytes)
		SELECT $1::uuid, t.* FROM unnest($2::text[], $3::text[], $4::text[], $5::bigint[]) AS t
		ON CONFLICT (host_id, name) DO NOTHING`, hostID, names, tags, shas, sizes); err != nil {
		return false, err
	}
	slices.Sort(after)
	if _, err := tx.Exec(ctx, `UPDATE hosts SET compat_tools_free_bytes = $2, compat_tools_reported_at = now()
		WHERE id = $1::uuid`, hostID, rep.FreeBytes); err != nil {
		return false, err
	}
	return !slices.Equal(before, slices.Compact(after)), tx.Commit(ctx)
}

// SupportsCompatTools reports compat_tools_v1 for the host's current connection; a
// disconnected host has none.
func (r *Registry) SupportsCompatTools(hostID string) bool {
	c, ok := r.get(hostID)
	return ok && c.compatToolsV1
}
