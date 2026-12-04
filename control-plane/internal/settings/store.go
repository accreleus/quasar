// Package settings implements the instance_settings singleton (LP-SEC-01 §A.0):
// one global row of admin-settable, instance-wide config. In W1 it holds only
// registration_mode (closed | invite_only | open), the persisted switch that turns the
// invitation system on/off from the admin UI. The REGISTRATION_MODE env var only seeds
// the row on first boot; thereafter the persisted value is authoritative.
package settings

import (
	"context"
	"errors"
	"fmt"
	"net/url"
	"strings"
	"time"
	"unicode"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgxpool"
)

// Registration modes (schema.md instance_settings.registration_mode CHECK).
const (
	RegistrationClosed     = "closed"      // invitation system off; register refused (default)
	RegistrationInviteOnly = "invite_only" // register requires a valid invite code
	RegistrationOpen       = "open"        // register works with no invite (solo self-host)
)

// ValidMode reports whether m is one of the three accepted registration modes.
func ValidMode(m string) bool {
	return m == RegistrationClosed || m == RegistrationInviteOnly || m == RegistrationOpen
}

// Storage providers (schema.md instance_settings.storage_provider CHECK) — the
// managed-home selector, resolved per session by internal/storage.Manager.
// "volume" was hard-removed (#473): the wire enum in protocol/schema.md /
// openapi.yaml still lists it (frozen contract) and migration 0068 coerces
// stored 'volume' rows to 'local', but only "auto"/"local" are accepted and
// the two are synonyms (the host's storage root is the control).
const (
	StorageAuto  = "auto"  // homes under the session host's storage root; no root is a launch error (default)
	StorageLocal = "local" // identical to auto — retained because the wire enum and stored rows carry it

	// The removed docker-volume driver's value; ValidStorageProvider rejects it.
	storageVolumeRemoved = "volume"
)

// ValidStorageProvider reports whether p is accepted. "volume" is not (#473) —
// check IsRemovedVolumeProvider first for the specific removal message.
func ValidStorageProvider(p string) bool {
	return p == StorageAuto || p == StorageLocal
}

// IsRemovedVolumeProvider lets the PATCH handler give an admin the specific
// "why" instead of the generic "must be auto or local".
func IsRemovedVolumeProvider(p string) bool {
	return p == storageVolumeRemoved
}

// Shared with internal/storage's defensive resolveDriver check so both
// surfaces say the same thing.
const ErrVolumeDriverRemovedMsg = "the docker-volume home driver was removed; use a mount path (QUASAR_HOME_ROOT)"

// App-image update policies (schema.md instance_settings.image_update_policy
// CHECK, migration 0054; behaviour in control-api.md §Update-policy semantics).
const (
	ImagePolicyManual = "manual" // sync refreshes the catalog and nothing else
	ImagePolicyNotify = "notify" // same effect as manual; the UI surfaces the badge (DEFAULT)
	ImagePolicyAuto   = "auto"   // sync re-adopts + re-ensures every drifted UNPINNED image
)

// ValidImageUpdatePolicy mirrors the instance_settings CHECK so the PATCH
// handler answers 400 validation_failed instead of a database error.
func ValidImageUpdatePolicy(p string) bool {
	return p == ImagePolicyManual || p == ImagePolicyNotify || p == ImagePolicyAuto
}

// ValidDefaultTransport mirrors the instance_settings CHECK (migration 0116).
func ValidDefaultTransport(t string) bool { return t == "webrtc" || t == "webtransport" }

// Settings is the instance_settings singleton row.
type Settings struct {
	SteamPreparationEnabled  bool   `json:"steam_preparation_enabled"`
	SteamPreparationRevision string `json:"steam_preparation_revision"`
	RegistrationMode         string `json:"registration_mode"`
	StorageProvider          string `json:"storage_provider"`
	// The Phase 4 discovery master switch, and the only switch (migration
	// 0045): auto-publish is the behaviour, so there is no separate publish
	// toggle. Default false — ship-dark.
	LibraryDiscoveryEnabled bool `json:"library_discovery_enabled"`

	// Database-side values, not the resolved ones: QUASAR_LIBRARY_SCAN_INTERVAL
	// / QUASAR_STEAM_APPDETAILS_LOOKUP override them when set. Resolution lives
	// in internal/library's shared resolver so the status panel and the
	// scheduler cannot disagree; GET /v1/admin/library/status reports the
	// resolved value plus which source won. Migration 0047.
	LibraryDiscoveryIntervalMinutes   int  `json:"library_discovery_interval_minutes"`
	LibraryDiscoveryAppDetailsEnabled bool `json:"library_discovery_appdetails_enabled"`

	// Instance-wide mic-capture gate (migration 0049). Read per launch, never
	// cached at boot. A mic request against a false gate is not an error — the
	// launch succeeds with no microphone. Default false, ship-dark.
	MicCaptureEnabled bool `json:"mic_capture_enabled"`

	// App-image update policy, manual | notify | auto (migration 0054;
	// semantics: control-api.md §Update-policy semantics). DDL default is
	// `notify`, not `manual` — never silently auto-update an unconfigured
	// instance, but do surface the badge.
	ImageUpdatePolicy string `json:"image_update_policy"`

	// Admin-editable signaling origin allow-list (migration 0064) — the
	// database half of a two-source resolution: QUASAR_ALLOWED_ORIGINS, when
	// set, overrides it outright. GET /v1/admin/access-check reports which
	// source won. An empty list is not "deny all": internal/signal still
	// exempts same-origin and no-Origin requests, so a fresh instance keeps
	// working. `*` is refused by the PATCH handler.
	AllowedOrigins []string `json:"allowed_origins"`

	// Which platform releases the admin console is shown, and the branch the
	// edge channel follows (migration 0074; control-api.md §Platform releases).
	// Read per request, never cached at boot: a channel switch takes effect
	// with no restart. The branch is validated by the PATCH handler — a CHECK
	// cannot express a git ref name — and is never cleared by a channel switch.
	ReleaseChannel    string `json:"release_channel"`
	ReleaseEdgeBranch string `json:"release_edge_branch"`
	// How often release detection runs: "daily", "weekly", or null to follow the
	// channel (ReleaseCheckPeriod). A channel switch never changes it.
	ReleaseCheck *string `json:"release_check"`

	// Where a detected platform release is announced outside the console
	// (migration 0080, #123). The URL is operator-supplied and https-only; the
	// optional shared secret is NOT here — it is an instance_secrets row, so a
	// settings read can never carry a credential.
	ReleaseWebhookEnabled bool   `json:"release_webhook_enabled"`
	ReleaseWebhookURL     string `json:"release_webhook_url"`

	// Whether a detected platform release is applied without a click (migration
	// 0081, #122). Off by default. There is deliberately no window setting
	// beside it: unattended apply fires on a successful platform.release_detect
	// pass, so the detection job's own schedule is the window.
	PlatformAutoApply bool `json:"platform_auto_apply"`

	// The transport of every launch profile whose transport is "default"
	// (amendment 61, migration 0116). Read once per launch by the session package.
	DefaultTransport string `json:"default_transport"`

	// Warm Steam (amendment 39, migration 0105), read per request by the
	// session package. Default off: a parked session holds a full reservation.
	SteamWarmEnabled     bool   `json:"steam_warm_enabled"`
	SteamWarmRewarm      string `json:"steam_warm_rewarm"`
	SteamWarmIdleMinutes int    `json:"steam_warm_idle_minutes"`

	// Region and Input install defaults (amendment 49, migration 0108).
	RegionInputDefaults

	UpdatedBy *string   `json:"updated_by"`
	UpdatedAt time.Time `json:"updated_at"`
}

// Warm Steam settings (schema.md instance_settings, migration 0105). The
// validators mirror the CHECKs so PATCH answers 400, not a database error.
const (
	SteamWarmRewarmLibraryOpen     = "library_open"
	SteamWarmRewarmNextSteamLaunch = "next_steam_launch"
	DefaultSteamWarmIdleMinutes    = 10
	MinSteamWarmIdleMinutes        = 1
	MaxSteamWarmIdleMinutes        = 60
)

func ValidSteamWarmRewarm(v string) bool {
	return v == SteamWarmRewarmLibraryOpen || v == SteamWarmRewarmNextSteamLaunch
}

func ValidSteamWarmIdleMinutes(n int) bool {
	return n >= MinSteamWarmIdleMinutes && n <= MaxSteamWarmIdleMinutes
}

// Library discovery interval bounds (protocol/openapi.yaml SettingsPatch):
// 15 minutes .. 7 days, mirroring the migration-0047 CHECK so the PATCH
// handler answers 400 validation_failed instead of a database error.
const (
	MinLibraryDiscoveryIntervalMinutes = 15
	MaxLibraryDiscoveryIntervalMinutes = 10080
)

// ValidLibraryDiscoveryIntervalMinutes reports whether n is in PATCH bounds.
func ValidLibraryDiscoveryIntervalMinutes(n int) bool {
	return n >= MinLibraryDiscoveryIntervalMinutes && n <= MaxLibraryDiscoveryIntervalMinutes
}

// Platform-release channel + edge branch (schema.md instance_settings,
// migration 0074; semantics: control-api.md §Platform releases).
const (
	ReleaseChannelStable  = "stable"
	ReleaseChannelEdge    = "edge"
	ReleaseChannelBeta    = "beta"
	ReleaseChannelPreview = "preview"

	DefaultReleaseEdgeBranch = "develop"

	// The migration stores TEXT with no length CHECK; the contract's bound.
	MaxReleaseEdgeBranchLen = 255
)

// ValidReleaseChannel mirrors the instance_settings CHECK so the PATCH handler
// answers 400 validation_failed instead of a database error.
func ValidReleaseChannel(c string) bool {
	return c == ReleaseChannelStable || c == ReleaseChannelEdge || c == ReleaseChannelBeta ||
		c == ReleaseChannelPreview
}

// release_check values (schema.md instance_settings, migration 0107).
const (
	ReleaseCheckDaily  = "daily"
	ReleaseCheckWeekly = "weekly"
)

// ReleaseCheckPeriod is platform.release_detect's period: release_check, or when
// it is NULL the channel's default, daily on preview and weekly otherwise.
func ReleaseCheckPeriod(check *string, channel string) time.Duration {
	daily := channel == ReleaseChannelPreview
	if check != nil {
		daily = *check == ReleaseCheckDaily
	}
	if daily {
		return 24 * time.Hour
	}
	return 7 * 24 * time.Hour
}

// ValidReleaseCheck mirrors the release_check CHECK; null is handled by the caller.
func ValidReleaseCheck(c string) bool {
	return c == ReleaseCheckDaily || c == ReleaseCheckWeekly
}

// The column is TEXT with no CHECK; this is the contract's bound.
const MaxReleaseWebhookURLLen = 2048

// ValidReleaseWebhookURL mirrors internal/outbound.CheckURL's first two rules —
// https only, no userinfo — at the point an admin can still be told, rather
// than only at send time. The host allowlist cannot be checked here: it is
// built FROM the configured host, and the dial guard is what contains it.
//
// "" is not valid: clearing the URL is the handler's own explicit path.
func ValidReleaseWebhookURL(raw string) bool {
	if raw == "" || len(raw) > MaxReleaseWebhookURLLen {
		return false
	}
	if strings.TrimSpace(raw) != raw {
		return false
	}
	u, err := url.Parse(raw)
	if err != nil || !u.IsAbs() || u.Scheme != "https" || u.User != nil {
		return false
	}
	// A URL with no host is a request that cannot be built, and Hostname()
	// strips the port so "https://:8443/x" is caught here rather than at dial.
	return u.Hostname() != ""
}

// ValidReleaseEdgeBranch enforces the contract's ref-name rule: non-empty, at
// most 255 characters, and a valid git ref name component — no whitespace, no
// "..", no leading "-", no control characters. It is validated whatever the
// channel is, since the branch is stored on both and selects nothing on stable.
func ValidReleaseEdgeBranch(b string) bool {
	if b == "" || len(b) > MaxReleaseEdgeBranchLen {
		return false
	}
	if strings.Contains(b, "..") || strings.HasPrefix(b, "-") {
		return false
	}
	for _, r := range b {
		if unicode.IsSpace(r) || unicode.IsControl(r) {
			return false
		}
	}
	return true
}

// Store is the data-access layer for instance_settings over the pgx pool.
type Store struct {
	pool *pgxpool.Pool
}

// NewStore constructs a Store from the shared pool.
func NewStore(pool *pgxpool.Pool) *Store { return &Store{pool: pool} }

// Seed inserts the singleton row on first boot, taking registration_mode from
// defaultMode (the REGISTRATION_MODE env, or 'closed'). Idempotent: a no-op once the
// row exists, so the admin-set value is never clobbered on a later boot. Mirrors the
// bootstrap-admin custody model — env seeds first boot only.
func (s *Store) Seed(ctx context.Context, defaultMode string) error {
	if defaultMode == "" {
		defaultMode = RegistrationClosed
	}
	if !ValidMode(defaultMode) {
		return fmt.Errorf("invalid REGISTRATION_MODE %q: must be closed|invite_only|open", defaultMode)
	}
	if _, err := s.pool.Exec(ctx, `
		INSERT INTO instance_settings (id, registration_mode)
		VALUES (true, $1)
		ON CONFLICT (id) DO NOTHING
	`, defaultMode); err != nil {
		return fmt.Errorf("seed instance_settings: %w", err)
	}
	return nil
}

// Get returns the singleton settings row. If the row is somehow absent (Seed not yet
// run) it returns the secure default (closed) rather than erroring, so a missing seed
// can never be read as "open".
func (s *Store) Get(ctx context.Context) (Settings, error) {
	st, err := scanSettings(s.pool.QueryRow(ctx,
		`SELECT `+settingsColumns+` FROM instance_settings WHERE id = true`))
	if errors.Is(err, pgx.ErrNoRows) {
		// The secure default for every field — a missing seed can never be read
		// as "open", nor as "walk everybody's home directory".
		return Settings{
			SteamPreparationRevision:        "1",
			RegistrationMode:                RegistrationClosed,
			StorageProvider:                 StorageAuto,
			LibraryDiscoveryIntervalMinutes: 360,
			// The column default: an unseeded instance must read the same
			// policy a seeded one would.
			ImageUpdatePolicy: ImagePolicyNotify,
			AllowedOrigins:    []string{},
			ReleaseChannel:    ReleaseChannelStable,
			ReleaseEdgeBranch: DefaultReleaseEdgeBranch,
			// The column defaults: an unconfigured instance announces nothing.
			ReleaseWebhookEnabled: false,
			ReleaseWebhookURL:     "",
			PlatformAutoApply:     false,
			SteamWarmRewarm:       SteamWarmRewarmLibraryOpen,
			SteamWarmIdleMinutes:  DefaultSteamWarmIdleMinutes,
			DefaultTransport:      "webtransport", // the 0122 column default
			RegionInputDefaults:   BuiltInRegionInputDefaults,
			UpdatedAt:             time.Now().UTC(),
		}, nil
	}
	if err != nil {
		return Settings{}, fmt.Errorf("get instance_settings: %w", err)
	}
	return st, nil
}

// RegistrationMode is the hot-path read used by the register gate. Returns the secure
// default (closed) if the row is missing — never fails open.
func (s *Store) RegistrationMode(ctx context.Context) (string, error) {
	st, err := s.Get(ctx)
	if err != nil {
		return RegistrationClosed, err
	}
	return st.RegistrationMode, nil
}

// StorageProvider is the read used by internal/storage.Manager at dispatch to pick
// the managed-home driver. Returns the default ('auto') if the row is missing.
func (s *Store) StorageProvider(ctx context.Context) (string, error) {
	st, err := s.Get(ctx)
	if err != nil {
		return StorageAuto, err
	}
	return st.StorageProvider, nil
}

// SetupCompleted reports whether the first-run wizard has finished or been
// skipped (setup_completed_at IS NOT NULL, migration 0053); backs GET
// /v1/setup/status. A missing singleton row reads false.
func (s *Store) SetupCompleted(ctx context.Context) (bool, error) {
	var completed bool
	err := s.pool.QueryRow(ctx,
		`SELECT setup_completed_at IS NOT NULL FROM instance_settings WHERE id = true`).Scan(&completed)
	if errors.Is(err, pgx.ErrNoRows) {
		return false, nil
	}
	if err != nil {
		return false, fmt.Errorf("get setup_completed: %w", err)
	}
	return completed, nil
}

// MarkSetupComplete stamps setup_completed_at when NULL; backs POST
// /v1/setup/complete. Idempotent: the COALESCE keeps an already-set timestamp,
// so re-opening a finished wizard never rewrites when setup finished. Upserts
// the singleton so an unseeded instance converges, and never touches
// setup_state (wizard position stays client-side per the contract).
func (s *Store) MarkSetupComplete(ctx context.Context) (bool, error) {
	var completed bool
	err := s.pool.QueryRow(ctx, `
		INSERT INTO instance_settings (id, setup_completed_at)
		VALUES (true, now())
		ON CONFLICT (id) DO UPDATE
		    SET setup_completed_at = COALESCE(instance_settings.setup_completed_at, now())
		RETURNING setup_completed_at IS NOT NULL
	`).Scan(&completed)
	if err != nil {
		return false, fmt.Errorf("mark setup complete: %w", err)
	}
	return completed, nil
}

// LibraryDiscoveryEnabled is read per pass, never cached at boot (see
// internal/artwork/provider.go for what happens otherwise). Missing row reads
// false — a feature that walks user home directories never fails open.
func (s *Store) LibraryDiscoveryEnabled(ctx context.Context) (bool, error) {
	st, err := s.Get(ctx)
	if err != nil {
		return false, err
	}
	return st.LibraryDiscoveryEnabled, nil
}

// LibraryDiscoveryIntervalMinutes is the database-side read; internal/library's
// resolver applies the QUASAR_LIBRARY_SCAN_INTERVAL override on top. Missing
// row reads the column default (360).
func (s *Store) LibraryDiscoveryIntervalMinutes(ctx context.Context) (int, error) {
	st, err := s.Get(ctx)
	if err != nil {
		return 360, err
	}
	return st.LibraryDiscoveryIntervalMinutes, nil
}

// LibraryDiscoveryAppDetailsEnabled is the database-side read;
// QUASAR_STEAM_APPDETAILS_LOOKUP overrides it. Missing row reads false — an
// opt-in third-party disclosure never fails open.
func (s *Store) LibraryDiscoveryAppDetailsEnabled(ctx context.Context) (bool, error) {
	st, err := s.Get(ctx)
	if err != nil {
		return false, err
	}
	return st.LibraryDiscoveryAppDetailsEnabled, nil
}

// MicCaptureEnabled is the launcher's per-launch read of the mic gate. Read
// per launch, never cached at boot. Missing row reads false — a capability the
// operator never turned on never fails open.
func (s *Store) MicCaptureEnabled(ctx context.Context) (bool, error) {
	st, err := s.Get(ctx)
	if err != nil {
		return false, err
	}
	return st.MicCaptureEnabled, nil
}

// AllowedOrigins is the database-side read of the signaling origin allow-list;
// QUASAR_ALLOWED_ORIGINS overrides it. Read per handshake (behind a short TTL
// in the signal handler), never cached at boot — an admin adding their proxy's
// origin must not need a restart. Missing row reads an empty list, which the
// same-origin exemption already covers.
func (s *Store) AllowedOrigins(ctx context.Context) ([]string, error) {
	st, err := s.Get(ctx)
	if err != nil {
		return []string{}, err
	}
	return st.AllowedOrigins, nil
}

// ReleaseChannel is the release view's per-request read. A missing row reads
// the column defaults, which is what a fresh instance follows.
func (s *Store) ReleaseChannel(ctx context.Context) (channel, edgeBranch string, err error) {
	st, err := s.Get(ctx)
	if err != nil {
		return ReleaseChannelStable, DefaultReleaseEdgeBranch, err
	}
	return st.ReleaseChannel, st.ReleaseEdgeBranch, nil
}

// ReleaseCheckPeriod is the detection job's period, read at every scheduling decision.
func (s *Store) ReleaseCheckPeriod(ctx context.Context) (time.Duration, error) {
	st, err := s.Get(ctx)
	if err != nil {
		return 0, err
	}
	return ReleaseCheckPeriod(st.ReleaseCheck, st.ReleaseChannel), nil
}

// ReleaseWebhook is the notifier's per-pass read (#123): never cached at boot,
// so disabling it stops delivery with no restart. A read error reports disabled
// alongside the error, so a caller that ignores it still fails closed.
func (s *Store) ReleaseWebhook(ctx context.Context) (enabled bool, rawURL string, err error) {
	st, err := s.Get(ctx)
	if err != nil {
		return false, "", err
	}
	return st.ReleaseWebhookEnabled, st.ReleaseWebhookURL, nil
}

// PlatformAutoApply is the unattended-apply opt-in (#122).
func (s *Store) PlatformAutoApply(ctx context.Context) (bool, error) {
	st, err := s.Get(ctx)
	if err != nil {
		return false, err
	}
	return st.PlatformAutoApply, nil
}

// --- the single write path ----------------------------------------------------

// settingsColumns is the column list, written once. Adding a column is one
// edit here, one field on Settings, one line in scanSettings, one field on
// Patch.
const settingsColumns = `registration_mode, storage_provider, library_discovery_enabled,
	library_discovery_interval_minutes, library_discovery_appdetails_enabled,
	mic_capture_enabled, image_update_policy, allowed_origins,
	release_channel, release_edge_branch, release_check,
	release_webhook_enabled, release_webhook_url, platform_auto_apply,
	steam_preparation_enabled, steam_preparation_revision::text,
	steam_warm_enabled, steam_warm_rewarm, steam_warm_idle_minutes, default_transport,
	` + RegionInputDefaultsColumns + `, updated_by::text, updated_at`

// scanner is the shared surface of pgx.Row and pgx.Rows.
type scanner interface{ Scan(dest ...any) error }

func scanSettings(row scanner) (Settings, error) {
	var st Settings
	dest := []any{&st.RegistrationMode, &st.StorageProvider, &st.LibraryDiscoveryEnabled,
		&st.LibraryDiscoveryIntervalMinutes, &st.LibraryDiscoveryAppDetailsEnabled,
		&st.MicCaptureEnabled, &st.ImageUpdatePolicy, &st.AllowedOrigins,
		&st.ReleaseChannel, &st.ReleaseEdgeBranch, &st.ReleaseCheck,
		&st.ReleaseWebhookEnabled, &st.ReleaseWebhookURL, &st.PlatformAutoApply,
		&st.SteamPreparationEnabled, &st.SteamPreparationRevision,
		&st.SteamWarmEnabled, &st.SteamWarmRewarm, &st.SteamWarmIdleMinutes, &st.DefaultTransport}
	dest = append(dest, regionInputDefaultsDest(&st.RegionInputDefaults)...)
	err := row.Scan(append(dest, &st.UpdatedBy, &st.UpdatedAt)...)
	if err != nil {
		return Settings{}, err
	}
	if st.AllowedOrigins == nil {
		st.AllowedOrigins = []string{}
	}
	return st, nil
}

// Patch is the set of fields an admin asked to change. A nil pointer means
// UNCHANGED — every field is optional and absence is never "reset to the
// default". AllowedOrigins is a pointer to a slice so that an explicit empty
// list ("clear it") stays distinguishable from absence.
type Patch struct {
	SteamPreparationEnabled           *bool
	RegistrationMode                  *string
	StorageProvider                   *string
	LibraryDiscoveryEnabled           *bool
	LibraryDiscoveryIntervalMinutes   *int
	LibraryDiscoveryAppDetailsEnabled *bool
	MicCaptureEnabled                 *bool
	ImageUpdatePolicy                 *string
	AllowedOrigins                    *[]string
	ReleaseChannel                    *string
	ReleaseEdgeBranch                 *string
	ReleaseWebhookEnabled             *bool
	// A pointer to a string, and "" is the CLEAR — unlike release_edge_branch,
	// which is never cleared. "No webhook configured" has to be expressible.
	ReleaseWebhookURL *string
	// release_check has three states, so a pointer is not enough: absent is
	// unchanged (ReleaseCheckSet false), set with a nil ReleaseCheck is the
	// explicit null that follows the channel again.
	ReleaseCheckSet      bool
	ReleaseCheck         *string
	PlatformAutoApply    *bool
	SteamWarmEnabled     *bool
	SteamWarmRewarm      *string
	SteamWarmIdleMinutes *int
	DefaultTransport     *string
	RegionInput          RegionInputPatch
}

// ChangedKeys lists the fields this patch sets, for the audit row. Names only —
// a value never leaves this struct.
func (p Patch) ChangedKeys() []string {
	var keys []string
	for _, f := range []struct {
		name string
		set  bool
	}{
		{"steam_preparation_enabled", p.SteamPreparationEnabled != nil},
		{"registration_mode", p.RegistrationMode != nil},
		{"storage_provider", p.StorageProvider != nil},
		{"library_discovery_enabled", p.LibraryDiscoveryEnabled != nil},
		{"library_discovery_interval_minutes", p.LibraryDiscoveryIntervalMinutes != nil},
		{"library_discovery_appdetails_enabled", p.LibraryDiscoveryAppDetailsEnabled != nil},
		{"mic_capture_enabled", p.MicCaptureEnabled != nil},
		{"image_update_policy", p.ImageUpdatePolicy != nil},
		{"allowed_origins", p.AllowedOrigins != nil},
		{"release_channel", p.ReleaseChannel != nil},
		{"release_edge_branch", p.ReleaseEdgeBranch != nil},
		{"release_webhook_enabled", p.ReleaseWebhookEnabled != nil},
		{"release_webhook_url", p.ReleaseWebhookURL != nil},
		{"release_check", p.ReleaseCheckSet},
		{"platform_auto_apply", p.PlatformAutoApply != nil},
		{"steam_warm_enabled", p.SteamWarmEnabled != nil},
		{"steam_warm_rewarm", p.SteamWarmRewarm != nil},
		{"steam_warm_idle_minutes", p.SteamWarmIdleMinutes != nil},
		{"default_transport", p.DefaultTransport != nil},
	} {
		if f.set {
			keys = append(keys, f.name)
		}
	}
	return append(keys, p.RegionInput.changedKeys()...)
}

// Empty reports whether the patch names no known field.
func (p Patch) Empty() bool {
	return p.SteamPreparationEnabled == nil && p.RegistrationMode == nil && p.StorageProvider == nil && p.LibraryDiscoveryEnabled == nil &&
		p.LibraryDiscoveryIntervalMinutes == nil && p.LibraryDiscoveryAppDetailsEnabled == nil &&
		p.MicCaptureEnabled == nil && p.ImageUpdatePolicy == nil && p.AllowedOrigins == nil &&
		p.ReleaseChannel == nil && p.ReleaseEdgeBranch == nil &&
		p.ReleaseWebhookEnabled == nil && p.ReleaseWebhookURL == nil && !p.ReleaseCheckSet &&
		p.PlatformAutoApply == nil &&
		p.SteamWarmEnabled == nil && p.SteamWarmRewarm == nil && p.SteamWarmIdleMinutes == nil &&
		p.DefaultTransport == nil && p.RegionInput.empty()
}

// Apply writes every provided field in one statement inside one transaction —
// a settings save is a single operator intention and must land or not land as
// one (guarded by TestApplyRollsBackEntirelyOnDatabaseRejection). It also
// returns the previous library_discovery_enabled: the caller needs the
// transition, not the result.
//
// COALESCE($n, existing) is "absent means unchanged" in SQL — a nil pointer
// encodes as NULL. The seed statement names no defaults on purpose: the DDL
// stays the only owner of what a fresh row looks like, so a migration changing
// a default cannot silently diverge from this file.
func (s *Store) Apply(ctx context.Context, p Patch, updatedBy string) (st Settings, wasDiscoveryEnabled bool, err error) {
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return Settings{}, false, fmt.Errorf("begin update instance_settings: %w", err)
	}
	defer func() { _ = tx.Rollback(ctx) }()

	if _, err := tx.Exec(ctx, `
		INSERT INTO instance_settings (id, updated_by) VALUES (true, $1::uuid)
		ON CONFLICT (id) DO NOTHING
	`, updatedBy); err != nil {
		return Settings{}, false, fmt.Errorf("seed instance_settings: %w", err)
	}

	// FOR UPDATE in the same transaction as the write, so two admins saving at
	// once cannot both observe false→true and both trigger a scan pass. The
	// seed above guarantees the row exists.
	err = tx.QueryRow(ctx,
		`SELECT library_discovery_enabled FROM instance_settings WHERE id = true FOR UPDATE`).Scan(&wasDiscoveryEnabled)
	if err != nil {
		return Settings{}, false, fmt.Errorf("read instance_settings: %w", err)
	}

	var origins any
	if p.AllowedOrigins != nil {
		list := *p.AllowedOrigins
		if list == nil {
			list = []string{}
		}
		origins = list
	}

	ri := p.RegionInput
	var kbLayout, kbVariant *string
	if ri.Keyboard != nil {
		kbLayout, kbVariant = &ri.Keyboard.Layout, &ri.Keyboard.Variant
	}
	st, err = scanSettings(tx.QueryRow(ctx, `
		UPDATE instance_settings AS s SET
		    registration_mode                    = COALESCE($1::text,    s.registration_mode),
		    storage_provider                     = COALESCE($2::text,    s.storage_provider),
		    library_discovery_enabled            = COALESCE($3::boolean, s.library_discovery_enabled),
		    library_discovery_interval_minutes   = COALESCE($4::int,     s.library_discovery_interval_minutes),
		    library_discovery_appdetails_enabled = COALESCE($5::boolean, s.library_discovery_appdetails_enabled),
		    mic_capture_enabled                  = COALESCE($6::boolean, s.mic_capture_enabled),
		    image_update_policy                  = COALESCE($7::text,    s.image_update_policy),
		    allowed_origins                      = COALESCE($8::text[],  s.allowed_origins),
		    release_channel                      = COALESCE($9::text,    s.release_channel),
		    release_edge_branch                  = COALESCE($10::text,   s.release_edge_branch),
		    release_check                        = CASE WHEN $19::boolean THEN $20::text ELSE s.release_check END,
		    release_webhook_enabled              = COALESCE($13::boolean, s.release_webhook_enabled),
		    release_webhook_url                  = COALESCE($14::text,    s.release_webhook_url),
		    platform_auto_apply                  = COALESCE($15::boolean, s.platform_auto_apply),
		    steam_warm_enabled                   = COALESCE($16::boolean, s.steam_warm_enabled),
		    steam_warm_rewarm                    = COALESCE($17::text,    s.steam_warm_rewarm),
		    steam_warm_idle_minutes              = COALESCE($18::int,     s.steam_warm_idle_minutes),
		    default_transport                    = COALESCE($32::text,    s.default_transport),
		    default_timezone          = COALESCE($21::text,    s.default_timezone),
		    default_language          = COALESCE($22::text,    s.default_language),
		    default_region_format     = CASE WHEN $23::boolean THEN $24::text ELSE s.default_region_format END,
		    default_keyboard_layout   = COALESCE($25::text,    s.default_keyboard_layout),
		    default_keyboard_variant  = COALESCE($26::text,    s.default_keyboard_variant),
		    default_match_cursor      = COALESCE($27::text,    s.default_match_cursor),
		    default_mouse_sensitivity = COALESCE($28::float8,  s.default_mouse_sensitivity),
		    default_raw_mouse         = COALESCE($29::boolean, s.default_raw_mouse),
		    default_flip_scroll       = COALESCE($30::boolean, s.default_flip_scroll),
		    default_nintendo_layout   = COALESCE($31::boolean, s.default_nintendo_layout),
		    steam_preparation_enabled = COALESCE($12::boolean, s.steam_preparation_enabled),
 steam_preparation_revision = s.steam_preparation_revision + CASE WHEN $12::boolean IS NOT NULL AND $12::boolean IS DISTINCT FROM s.steam_preparation_enabled THEN 1 ELSE 0 END,
 updated_by                           = $11::uuid
		WHERE id = true
		RETURNING `+settingsColumns+`
	`, p.RegistrationMode, p.StorageProvider, p.LibraryDiscoveryEnabled,
		p.LibraryDiscoveryIntervalMinutes, p.LibraryDiscoveryAppDetailsEnabled,
		p.MicCaptureEnabled, p.ImageUpdatePolicy, origins,
		p.ReleaseChannel, p.ReleaseEdgeBranch, updatedBy, p.SteamPreparationEnabled,
		p.ReleaseWebhookEnabled, p.ReleaseWebhookURL, p.PlatformAutoApply,
		p.SteamWarmEnabled, p.SteamWarmRewarm, p.SteamWarmIdleMinutes,
		p.ReleaseCheckSet, p.ReleaseCheck,
		ri.Timezone, ri.Language, ri.RegionFormatSet, ri.RegionFormat, kbLayout, kbVariant,
		ri.MatchCursor, ri.MouseSensitivity, ri.RawMouse, ri.FlipScroll, ri.NintendoLayout,
		p.DefaultTransport))
	if err != nil {
		return Settings{}, false, fmt.Errorf("update instance_settings: %w", err)
	}
	if err := tx.Commit(ctx); err != nil {
		return Settings{}, false, fmt.Errorf("commit instance_settings: %w", err)
	}
	return st, wasDiscoveryEnabled, nil
}

// --- single-field helpers (thin wrappers over Apply) --------------------------
// These exist for callers that change exactly one thing. They hold NO SQL of
// their own, which is the point: the column list and the write live in Apply.

func (s *Store) UpdateRegistrationMode(ctx context.Context, mode, updatedBy string) (Settings, error) {
	st, _, err := s.Apply(ctx, Patch{RegistrationMode: &mode}, updatedBy)
	return st, err
}

func (s *Store) UpdateStorageProvider(ctx context.Context, provider, updatedBy string) (Settings, error) {
	st, _, err := s.Apply(ctx, Patch{StorageProvider: &provider}, updatedBy)
	return st, err
}

// UpdateLibraryDiscoveryEnabled also returns the PREVIOUS value, because the
// caller needs the TRANSITION: only false→true earns an immediate scan pass.
func (s *Store) UpdateLibraryDiscoveryEnabled(ctx context.Context, enabled bool, updatedBy string) (Settings, bool, error) {
	return s.Apply(ctx, Patch{LibraryDiscoveryEnabled: &enabled}, updatedBy)
}

func (s *Store) UpdateLibraryDiscoveryIntervalMinutes(ctx context.Context, minutes int, updatedBy string) (Settings, error) {
	st, _, err := s.Apply(ctx, Patch{LibraryDiscoveryIntervalMinutes: &minutes}, updatedBy)
	return st, err
}

func (s *Store) UpdateLibraryDiscoveryAppDetailsEnabled(ctx context.Context, enabled bool, updatedBy string) (Settings, error) {
	st, _, err := s.Apply(ctx, Patch{LibraryDiscoveryAppDetailsEnabled: &enabled}, updatedBy)
	return st, err
}

func (s *Store) UpdateMicCaptureEnabled(ctx context.Context, enabled bool, updatedBy string) (Settings, error) {
	st, _, err := s.Apply(ctx, Patch{MicCaptureEnabled: &enabled}, updatedBy)
	return st, err
}

func (s *Store) UpdateImageUpdatePolicy(ctx context.Context, policy, updatedBy string) (Settings, error) {
	st, _, err := s.Apply(ctx, Patch{ImageUpdatePolicy: &policy}, updatedBy)
	return st, err
}

func (s *Store) UpdateAllowedOrigins(ctx context.Context, list []string, updatedBy string) (Settings, error) {
	st, _, err := s.Apply(ctx, Patch{AllowedOrigins: &list}, updatedBy)
	return st, err
}
