package session

import (
	"context"
	"errors"
	"fmt"

	"github.com/jackc/pgx/v5"

	"github.com/accreleus/quasar/control-plane/internal/profile"
)

// ErrProfileOverrideDisabled is returned when a non-admin caller explicitly
// chooses a profile but policy says this app/global config must decide.
var ErrProfileOverrideDisabled = errors.New("stream profile override disabled")

type ProfilePolicySettings struct {
	GlobalDefaultProfileID *string `json:"global_default_profile_id"`
	UserOverridesAllowed   bool    `json:"user_overrides_allowed"`
}

type UserProfilePreferences struct {
	DefaultProfileID *string `json:"default_profile_id"`
	// "show" (the default) or "dismiss_safe" (amendment 39, migration 0105).
	SteamDialogs string `json:"steam_dialogs"`
}

// ValidSteamDialogs mirrors the user_profile_preferences CHECK.
func ValidSteamDialogs(v string) bool { return v == "show" || v == steamDialogsDismiss }

func (s *Store) GetProfilePolicy(ctx context.Context) (ProfilePolicySettings, error) {
	var p ProfilePolicySettings
	err := s.pool.QueryRow(ctx, `
		SELECT global_default_profile_id, user_overrides_allowed
		FROM stream_profile_policy
		WHERE id = true
	`).Scan(&p.GlobalDefaultProfileID, &p.UserOverridesAllowed)
	if err != nil {
		return ProfilePolicySettings{}, fmt.Errorf("get profile policy: %w", err)
	}
	return p, nil
}

func (s *Store) UpdateProfilePolicy(ctx context.Context, globalDefaultProfileID *string, userOverridesAllowed bool, adminUserID string) (ProfilePolicySettings, error) {
	if globalDefaultProfileID != nil && *globalDefaultProfileID != "" {
		// Must check launch_profiles (migration 0036's FK target): a rung id from
		// stream_profiles would pass here and fail at write time as a 500.
		ok, err := s.LaunchProfileExists(ctx, *globalDefaultProfileID)
		if err != nil {
			return ProfilePolicySettings{}, err
		}
		if !ok {
			return ProfilePolicySettings{}, ErrProfileUnknown
		}
	}
	var p ProfilePolicySettings
	err := s.pool.QueryRow(ctx, `
		UPDATE stream_profile_policy
		SET global_default_profile_id = NULLIF($1, ''),
		    user_overrides_allowed = $2,
		    updated_by = NULLIF($3, '')::uuid
		WHERE id = true
		RETURNING global_default_profile_id, user_overrides_allowed
	`, strOrEmpty(globalDefaultProfileID), userOverridesAllowed, adminUserID).Scan(&p.GlobalDefaultProfileID, &p.UserOverridesAllowed)
	if err != nil {
		return ProfilePolicySettings{}, fmt.Errorf("update profile policy: %w", err)
	}
	return p, nil
}

// GetUserProfilePreferences reads default_profile_id only; SteamDialogs is
// GetSteamDialogs. The launch path calls this, and must not read columns newer
// than the profile (TestMigration0036BehaviourNeutrality runs it on an old schema).
func (s *Store) GetUserProfilePreferences(ctx context.Context, userID string) (UserProfilePreferences, error) {
	var prefs UserProfilePreferences
	err := s.pool.QueryRow(ctx, `
		SELECT default_profile_id
		FROM user_profile_preferences
		WHERE user_id::text = $1
	`, userID).Scan(&prefs.DefaultProfileID)
	if errors.Is(err, pgx.ErrNoRows) {
		return prefs, nil
	}
	if err != nil {
		return UserProfilePreferences{}, fmt.Errorf("get user profile preferences: %w", err)
	}
	return prefs, nil
}

func (s *Store) UpdateUserProfilePreferences(ctx context.Context, userID string, defaultProfileID *string) (UserProfilePreferences, error) {
	if defaultProfileID != nil && *defaultProfileID != "" {
		// Must check launch_profiles, same as UpdateProfilePolicy.
		ok, err := s.LaunchProfileExists(ctx, *defaultProfileID)
		if err != nil {
			return UserProfilePreferences{}, err
		}
		if !ok {
			return UserProfilePreferences{}, ErrProfileUnknown
		}
	}
	var prefs UserProfilePreferences
	err := s.pool.QueryRow(ctx, `
		INSERT INTO user_profile_preferences (user_id, default_profile_id)
		VALUES ($1::uuid, NULLIF($2, ''))
		ON CONFLICT (user_id) DO UPDATE
		SET default_profile_id = EXCLUDED.default_profile_id
		RETURNING default_profile_id
	`, userID, strOrEmpty(defaultProfileID)).Scan(&prefs.DefaultProfileID)
	if err != nil {
		return UserProfilePreferences{}, fmt.Errorf("update user profile preferences: %w", err)
	}
	return prefs, nil
}

// GetSteamDialogs is the user's steam_dialogs; no row reads "show".
func (s *Store) GetSteamDialogs(ctx context.Context, userID string) (string, error) {
	v := "show"
	err := s.pool.QueryRow(ctx, `SELECT steam_dialogs FROM user_profile_preferences WHERE user_id::text = $1`,
		userID).Scan(&v)
	if err != nil && !errors.Is(err, pgx.ErrNoRows) {
		return "", fmt.Errorf("get steam dialogs: %w", err)
	}
	return v, nil
}

// SetSteamDialogs writes steam_dialogs alone, leaving the profile unchanged.
// The caller has checked ValidSteamDialogs.
func (s *Store) SetSteamDialogs(ctx context.Context, userID, value string) (UserProfilePreferences, error) {
	return s.SaveProfilePreferences(ctx, userID, nil, false, &value)
}

// SaveProfilePreferences is the PATCH write, both fields in one statement:
// default_profile_id when setProfile (nil clears it), steam_dialogs when
// non-nil. The caller has checked ValidSteamDialogs.
func (s *Store) SaveProfilePreferences(ctx context.Context, userID string, defaultProfileID *string, setProfile bool, steamDialogs *string) (UserProfilePreferences, error) {
	if setProfile && defaultProfileID != nil && *defaultProfileID != "" {
		ok, err := s.LaunchProfileExists(ctx, *defaultProfileID)
		if err != nil {
			return UserProfilePreferences{}, err
		}
		if !ok {
			return UserProfilePreferences{}, ErrProfileUnknown
		}
	}
	var prefs UserProfilePreferences
	err := s.pool.QueryRow(ctx, `
		INSERT INTO user_profile_preferences (user_id, default_profile_id, steam_dialogs)
		VALUES ($1::uuid, CASE WHEN $3::boolean THEN NULLIF($2, '') END, COALESCE($4::text, 'show'))
		ON CONFLICT (user_id) DO UPDATE SET
		    default_profile_id = CASE WHEN $3::boolean THEN EXCLUDED.default_profile_id
		                              ELSE user_profile_preferences.default_profile_id END,
		    steam_dialogs = COALESCE($4::text, user_profile_preferences.steam_dialogs)
		RETURNING default_profile_id, steam_dialogs
	`, userID, strOrEmpty(defaultProfileID), setProfile, steamDialogs).Scan(&prefs.DefaultProfileID, &prefs.SteamDialogs)
	if err != nil {
		return UserProfilePreferences{}, fmt.Errorf("save user profile preferences: %w", err)
	}
	return prefs, nil
}

func (s *Store) ProfileOverrideAllowed(ctx context.Context, app LaunchApp, isAdmin bool) (bool, error) {
	if isAdmin {
		return true, nil
	}
	if app.ProfilePolicy == "force" {
		return false, nil
	}
	policy, err := s.GetProfilePolicy(ctx)
	if err != nil {
		return false, err
	}
	return policy.UserOverridesAllowed, nil
}

// ResolveDefaultProfile picks the launch profile a no-profile_id launch uses:
// app pin (prefer/force) -> user preference (only while user overrides are
// allowed) -> global default -> recommendation.
// `restriction` is the app's launchable allow-list; a user preference or global
// default outside it is skipped, falling through to the next source (ultimately
// recommendedID, computed over the filtered catalogue) rather than launching an
// app-restricted profile at an account/instance default that ignores the
// restriction. So is one `usable` refuses (usableDefaults; nil refuses nothing).
// The app's own pin is never skipped.
func (s *Store) ResolveDefaultProfile(ctx context.Context, userID string, app LaunchApp, recommendedID string, restriction AppProfileRestriction, usable func(id string) bool) (string, error) {
	if (app.ProfilePolicy == "prefer" || app.ProfilePolicy == "force") && app.DefaultProfileID != nil && *app.DefaultProfileID != "" {
		return *app.DefaultProfileID, nil
	}
	takes := func(id *string) bool {
		return id != nil && *id != "" && restriction.Permits(*id) && (usable == nil || usable(*id))
	}
	policy, err := s.GetProfilePolicy(ctx)
	if err != nil {
		return "", err
	}
	// The stored default is honoured only while overrides are allowed
	// (control-api.md); it is kept, not cleared, so it applies again when they are.
	if policy.UserOverridesAllowed {
		prefs, err := s.GetUserProfilePreferences(ctx, userID)
		if err != nil {
			return "", err
		}
		if takes(prefs.DefaultProfileID) {
			return *prefs.DefaultProfileID, nil
		}
	}
	if takes(policy.GlobalDefaultProfileID) {
		return *policy.GlobalDefaultProfileID, nil
	}
	// "" when the filtered catalogue is empty; falls through to the legacy tier
	// path, capped by app defaults.
	return recommendedID, nil
}

// usableDefaults is ResolveDefaultProfile's `usable` for one launch: a default must
// be user-facing (evals holds only those) and not ineligible for the device. evals
// must come from lp.evalIn, the gate's own input, so the skip and its 409 agree.
// A launch with a codec is judged on that codec's rung, by the gate, not here. nil
// for an admin, whom neither rule stops.
// semantics: control-api.md §Launch by profile (amendment 129)
func usableDefaults(evals []profile.LaunchProfileEval, lp LaunchParams) func(id string) bool {
	if lp.IsAdmin {
		return nil
	}
	return func(id string) bool {
		for _, pe := range evals {
			if pe.LaunchProfile.ID == id {
				return lp.Override.codecOverride() != "" || pe.Eligibility != profile.EligibilityIneligible
			}
		}
		return false
	}
}

func strOrEmpty(s *string) string {
	if s == nil {
		return ""
	}
	return *s
}
