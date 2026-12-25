package main

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"net/http"
	"os"
	"strings"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/access"
	"github.com/accreleus/quasar/control-plane/internal/admission"
	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/accreleus/quasar/control-plane/internal/artwork"
	"github.com/accreleus/quasar/control-plane/internal/audit"
	"github.com/accreleus/quasar/control-plane/internal/auth"
	"github.com/accreleus/quasar/control-plane/internal/buildinfo"
	"github.com/accreleus/quasar/control-plane/internal/compat"
	"github.com/accreleus/quasar/control-plane/internal/config"
	"github.com/accreleus/quasar/control-plane/internal/console"
	"github.com/accreleus/quasar/control-plane/internal/crud"
	"github.com/accreleus/quasar/control-plane/internal/devauth"
	"github.com/accreleus/quasar/control-plane/internal/devices"
	"github.com/accreleus/quasar/control-plane/internal/enrollscript"
	"github.com/accreleus/quasar/control-plane/internal/health"
	"github.com/accreleus/quasar/control-plane/internal/hostcfg"
	"github.com/accreleus/quasar/control-plane/internal/hostenroll"
	"github.com/accreleus/quasar/control-plane/internal/httpx"
	"github.com/accreleus/quasar/control-plane/internal/ice"
	"github.com/accreleus/quasar/control-plane/internal/images"
	"github.com/accreleus/quasar/control-plane/internal/invites"
	"github.com/accreleus/quasar/control-plane/internal/jobs"
	"github.com/accreleus/quasar/control-plane/internal/library"
	"github.com/accreleus/quasar/control-plane/internal/librarydrive"
	"github.com/accreleus/quasar/control-plane/internal/origins"
	"github.com/accreleus/quasar/control-plane/internal/platform"
	"github.com/accreleus/quasar/control-plane/internal/preparation"
	"github.com/accreleus/quasar/control-plane/internal/secrets"
	"github.com/accreleus/quasar/control-plane/internal/session"
	"github.com/accreleus/quasar/control-plane/internal/settings"
	"github.com/accreleus/quasar/control-plane/internal/setup"
	signalpkg "github.com/accreleus/quasar/control-plane/internal/signal"
	"github.com/accreleus/quasar/control-plane/internal/storage"
	"github.com/accreleus/quasar/control-plane/internal/telemetry"
	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgxpool"
)

// Adapts the settings + invites stores to auth.Registration (LP-SEC-01 SEC-03). Must live
// in main: auth importing settings/invites would be an import cycle. RedeemInvite runs
// inside the register transaction, so the invite consume is atomic with the account insert.
type registrationGate struct {
	settings *settings.Store
}

func (g registrationGate) Mode(ctx context.Context) (string, error) {
	return g.settings.RegistrationMode(ctx)
}

func (g registrationGate) RedeemInvite(ctx context.Context, tx pgx.Tx, code string) (string, bool, error) {
	role, err := invites.Redeem(ctx, tx, code)
	if errors.Is(err, invites.ErrInvalidInvite) {
		return "", false, nil
	}
	if err != nil {
		return "", false, err
	}
	return role, true, nil
}

type Services struct {
	cfg *config.Config
	log *slog.Logger

	authHandler     *auth.Handler
	crudHandler     *crud.Handler
	sessionHandler  *session.Handler
	deviceHandler   *devices.Handler
	signalHandler   *signalpkg.Handler
	agentHandler    *agentws.Handler
	storageHandler  *storage.Handler
	cfgHandler      *hostcfg.Handler
	settingsHandler *settings.Handler
	invitesHandler  *invites.Handler
	compatHandler   *compat.Handler
	driveHandler    *librarydrive.Handler
	enrollHandler   *hostenroll.Handler
	consoleHandler  *console.Handler
	platformHandler *platform.Handler
	// The apply half (#116). Nil in a route-recorder build; Register only takes
	// method values, so the drift test still sees the routes.
	platformApply  *platform.ApplyHandler
	platformRemove *platform.RemoveHandler
	platformNotify *platform.NotifyHandler
	applyRunner    *platform.Runner
	fleetRunner    *platform.FleetRunner
	selfDeveloper  *platform.SelfDeveloperRunner
	auditHandler   *audit.Handler
	artworkHandler *artwork.Handler
	secretsHandler *secrets.Handler
	libraryHandler *library.Handler
	imagesHandler  *images.Handler
	setupHandler   *setup.Service
	accessHandler  *access.Service
	jobsHandler    *jobs.Handler
	// Registered unconditionally; with no agent-side runner it returns an empty
	// claim list.
	jobsAgentHandler *jobs.AgentHandler
	pool             *pgxpool.Pool
	// What /enroll-host.sh installs: the configured pins over the installed
	// release's images. Nil serves the configured pins alone.
	enrollPins enrollscript.PinSource

	// authSvc: main.go wires the dev-only agent-auth endpoint (#399) to this same
	// service so there is one hashing and token-issuance path. Unused by RegisterRoutes.
	authSvc *auth.Service

	// janitorStop cancels the background goroutines; Stop() calls it.
	janitorStop context.CancelFunc
	// The jobs framework's single ticker; Stop() waits on it so an in-flight run
	// records its outcome rather than leaving a `running` row for the claim reaper.
	// Design: docs/design/plans/2026-08-12-jobs-framework-and-viewer.md §8.
	jobsDispatcher *jobs.Dispatcher
	// Stop() cancels its lifecycle context, ending in-flight watchStartToRunning.
	coordinator *session.Coordinator
}

// Adapts the dispatcher onto the narrower images.JobEnqueuer, so internal/images
// need not import the jobs framework for a best-effort trigger.
type jobEnqueuer struct{ d *jobs.Dispatcher }

func (q jobEnqueuer) EnqueueJob(ctx context.Context, jobID, hostID string, params any) error {
	_, err := q.d.Enqueue(ctx, jobID, hostID, params)
	return err
}

// homeGCJobID is the registered id AND the id the nudge enqueues; the two must
// stay one name. Agent-side twin: node-agent `session::gc::JOB_ID`.
const homeGCJobID = "home.gc"

// homeReaper implements auth.HomeReaper by enqueuing a `home.gc` run on each
// host that held a deleted user's homes (#92). Best-effort by contract: the
// homes are already orphaned tombstones, so a failure here only means they wait
// for the job's own interval.
type homeReaper struct {
	d   *jobs.Dispatcher
	log *slog.Logger
}

func (h homeReaper) ReapHomesOn(ctx context.Context, hostIDs []string) {
	for _, hostID := range hostIDs {
		switch _, err := h.d.Enqueue(ctx, homeGCJobID, hostID, nil); {
		case err == nil:
			h.log.Info("nudged home GC after a user delete", "host_id", hostID)
		case errors.Is(err, jobs.ErrDisabled):
			// An operator turned the job off; not something to warn about every
			// reaper sweep.
			h.log.Debug("home GC is disabled — not nudging", "host_id", hostID)
		default:
			h.log.Warn("could not nudge home GC after a user delete",
				"host_id", hostID, "err", err)
		}
	}
}

// An unmanaged job's Description is also the API's unmanaged_note (openapi.yaml
// Job). detail is the symbol inside file; empty when the file alone identifies it.
func unmanagedDescription(desc, file, detail string) string {
	if detail == "" {
		return fmt.Sprintf("%s Hard-coded in %s.", desc, file)
	}
	return fmt.Sprintf("%s Hard-coded in %s (%s).", desc, file, detail)
}

func ptrTimeOfDay(t jobs.TimeOfDay) *jobs.TimeOfDay { return &t }

// platformDeps adapts four stores onto the release view's reads. It lives in
// main for the reason registrationGate does: internal/platform importing
// settings and jobs (both of which sit above it) would be a cycle.
//
// checked_at is the last SUCCEEDED detection run and last_error the last FAILED
// one, cleared once a later run succeeded — the two are read independently
// because "failing since then" is a stale checked_at WITH an error, not one or
// the other.
func platformDeps(store *platform.Store, set *settings.Store, jobStore *jobs.Store, sec *secrets.Store) *platform.Deps {
	return &platform.Deps{
		Channel:  set.ReleaseChannel,
		Hosts:    store.Hosts,
		Releases: store.Releases,
		// One read for the whole page: `active_apply` and the
		// `attempt_in_flight` eligibility reason come from the same rows.
		OpenAttempts: store.OpenAttempts,
		Detection: func(ctx context.Context) (platform.DetectionStatus, error) {
			var st platform.DetectionStatus
			succeeded, hadSuccess, err := jobStore.LastRunInState(ctx, platform.DetectJobID, "", jobs.StateSucceeded)
			if err != nil {
				return st, err
			}
			if hadSuccess {
				st.CheckedAt = succeeded.FinishedAt
			}
			failed, hadFailure, err := jobStore.LastRunInState(ctx, platform.DetectJobID, "", jobs.StateFailed)
			if err != nil {
				return st, err
			}
			if hadFailure && failed.Error != "" &&
				(st.CheckedAt == nil || failed.FinishedAt == nil || failed.FinishedAt.After(*st.CheckedAt)) {
				msg := failed.Error
				st.LastError = &msg
			}
			return st, nil
		},
		Webhook: func(ctx context.Context) (*platform.WebhookStatus, error) {
			enabled, rawURL, err := set.ReleaseWebhook(ctx)
			if err != nil {
				return nil, err
			}
			st := platform.WebhookStatus{Enabled: enabled, URL: rawURL}
			// The status boolean, never the secret. A secrets read that fails
			// leaves it to the environment rather than failing the whole
			// Releases page.
			status, statusErr := sec.Status(ctx, secrets.NameReleaseWebhookSecret)
			st.SecretConfigured = releaseWebhookSecretConfigured(
				status.Configured, statusErr, os.Getenv("QUASAR_PLATFORM_RELEASE_WEBHOOK_SECRET"))
			last, err := store.LastDelivery(ctx)
			if err != nil {
				return nil, err
			}
			st.LastDelivery = last
			return &st, nil
		},
	}
}

// releaseWebhookSecretConfigured folds the two places a signing secret can come
// from into the view's `secret_configured` boolean (openapi.yaml defines it as
// the stored secret "or its environment fallback").
//
// The environment counts on the SUCCESS path too, not only when the status read
// errors: secrets.Store.Status answers about instance_secrets alone and reports
// Configured=false with no error when there is no row, so an operator who set
// only QUASAR_PLATFORM_RELEASE_WEBHOOK_SECRET — the path deploy/.env.example
// documents — gets signed deliveries, and a card reading "unsigned" would be a
// lie. A failed status read keeps its old behaviour: the environment alone
// decides, because nothing is known about the stored row.
func releaseWebhookSecretConfigured(stored bool, statusErr error, envSecret string) bool {
	if statusErr != nil {
		return envSecret != ""
	}
	return stored || envSecret != ""
}

// releaseWebhookConfig resolves where a release notification goes, per pass.
// The secret is read at the point of use and dropped, never cached on a struct.
func releaseWebhookConfig(set *settings.Store, sec *secrets.Store, log *slog.Logger) func(context.Context) (platform.WebhookConfig, error) {
	return func(ctx context.Context) (platform.WebhookConfig, error) {
		enabled, rawURL, err := set.ReleaseWebhook(ctx)
		if err != nil {
			return platform.WebhookConfig{}, err
		}
		cfg := platform.WebhookConfig{Enabled: enabled, URL: rawURL}
		// Signing is optional — Slack, Discord and ntfy authenticate by URL —
		// so an unreadable secret sends unsigned rather than not at all. It is
		// logged because the console still calls that secret configured, and a
		// silent downgrade to unsigned is undiagnosable from the outside: a
		// missing or rotated QUASAR_SECRET_KEY is the usual cause.
		v, err := sec.Resolve(ctx, secrets.NameReleaseWebhookSecret,
			os.Getenv("QUASAR_PLATFORM_RELEASE_WEBHOOK_SECRET"))
		if err != nil {
			log.Warn("release notification: the stored signing secret could not be read — sending unsigned",
				"secret", secrets.NameReleaseWebhookSecret, "err", err)
		} else {
			cfg.Secret = v.Secret
		}
		return cfg, nil
	}
}

// releaseEventsAdapter turns agentws' wire vocabulary into internal/platform's.
// It lives in main for the same reason platformDeps does: neither package may
// import the other, and the translation is the seam that keeps it that way.
type releaseEventsAdapter struct{ runner *platform.Runner }

func (a releaseEventsAdapter) AgentReleaseState(ctx context.Context, hostID string, m agentws.ReleaseStateMsg) {
	previous := make([]platform.PreviousDigest, 0, len(m.Previous))
	for _, p := range m.Previous {
		previous = append(previous, platform.PreviousDigest{Name: p.Name, Digest: p.Digest})
	}
	components := make([]platform.ComponentDigest, 0, len(m.Components))
	for _, c := range m.Components {
		components = append(components, platform.ComponentDigest{Name: c.Name, Image: c.Image, Digest: c.Digest})
	}
	a.runner.HandleReleaseState(ctx, hostID, platform.ReleaseStateReport{
		RequestID:  m.RequestID,
		State:      m.State,
		Reason:     m.Reason,
		Components: components,
		Previous:   previous,
		Output:     m.Output,
		Restored:   m.Restored,
	})
}

func (a releaseEventsAdapter) AgentRegistered(ctx context.Context, hostID string, sourceCommit *string) {
	a.runner.HandleRegister(ctx, hostID, sourceCommit)
}

// NewServices wires every subsystem; call Stop() for the goroutines it starts.
// certManager (internal/access) must be built by main.go before this call: a bad
// cert/key on disk must be fatal before any listener or goroutine exists. Nil when
// QUASAR_TLS=off, which the access routes report rather than crashing on.
func NewServices(cfg *config.Config, pool *pgxpool.Pool, log *slog.Logger, certManager *access.Manager) (*Services, error) {
	// Parsed before any database work or goroutine: a malformed key must fail startup
	// rather than surface later as an unreadable secret. An absent key is not an
	// error - nil keyring, still bootable, secret-backed features report unavailable.
	keyring, err := secrets.ParseKeyring(cfg.SecretKey, cfg.SecretKeyPrevious)
	if err != nil {
		return nil, fmt.Errorf("secrets: %w", err)
	}

	// LP-SEC-01 §A.0: seeds registration_mode from the env on first boot only.
	settingsStore := settings.NewStore(pool)
	seedCtx, seedCancel := context.WithTimeout(context.Background(), 10*time.Second)
	seedErr := settingsStore.Seed(seedCtx, cfg.RegistrationMode)
	seedCancel()
	if seedErr != nil {
		return nil, fmt.Errorf("seed instance settings: %w", seedErr)
	}

	authSvc, err := auth.NewService(pool, auth.DefaultParams(), cfg.AuthTokenTTL,
		auth.WithRegistration(registrationGate{settings: settingsStore}))
	if err != nil {
		return nil, fmt.Errorf("auth service: %w", err)
	}

	janitorCtx, janitorStop := context.WithCancel(context.Background())

	// The registry is built before any subsystem so each can register its Definition
	// where it is wired; it is synced and the dispatcher started at the end of this
	// function, once every subsystem has had its chance.
	jobRegistry := jobs.NewRegistry()
	jobStore := jobs.NewStore(pool)
	// Nil until the end of this function. Closures below capture the variable, not
	// a value; none of them runs synchronously during NewServices.
	var jobsDispatcher *jobs.Dispatcher

	jobRegistry.MustRegister(jobs.Definition{
		ID:          "auth.token_janitor",
		Name:        "Auth token janitor",
		Description: "Deletes expired or revoked auth_tokens rows, and device sign-ins and pairings an hour past expiry.",
		Plane:       jobs.PlaneControl,
		Scope:       jobs.ScopeInstance,
		Managed:     true,
		Default:     jobs.Schedule{Kind: jobs.KindInterval, IntervalSecs: 6 * 3600},
		Run: func(ctx context.Context, rc jobs.RunContext) (jobs.Outcome, error) {
			n, err := authSvc.SweepTokens(ctx, log)
			if err != nil {
				return jobs.Outcome{}, err
			}
			d, err := authSvc.SweepDeviceSignIns(ctx)
			if err != nil {
				return jobs.Outcome{}, err
			}
			pd, err := authSvc.SweepDevicePairings(ctx)
			if err != nil {
				return jobs.Outcome{}, err
			}
			return jobs.Succeeded(jobs.Summary{"deleted": n, "device_sign_ins_deleted": d, "device_pairings_deleted": pd}), nil
		},
	})

	// First-admin bootstrap (control-api.md §Authorization). Idempotent, so every boot.
	bootCtx, bootCancel := context.WithTimeout(context.Background(), 10*time.Second)
	bootRes, err := authSvc.EnsureBootstrapAdmin(bootCtx, cfg.BootstrapAdminEmail, cfg.BootstrapAdminUsername, cfg.BootstrapAdminPassword)
	bootCancel()
	if err != nil {
		janitorStop()
		return nil, fmt.Errorf("bootstrap admin: %w", err)
	}
	if bootRes != auth.BootstrapSkipped {
		log.Info("bootstrap admin", "action", bootRes.String(), "email", cfg.BootstrapAdminEmail)
	}

	// This machine's local enrollment token (control-api.md amendment 14 §"Enrollment").
	if cfg.LocalEnrollmentToken != "" {
		localCtx, localCancel := context.WithTimeout(context.Background(), 10*time.Second)
		inserted, err := hostenroll.EnsureLocal(localCtx, pool, cfg.LocalEnrollmentToken, cfg.LocalEnrollmentNodeName)
		localCancel()
		if err != nil {
			janitorStop()
			return nil, fmt.Errorf("local enrollment: %w", err)
		}
		state := "already present"
		if inserted {
			state = "inserted"
		}
		log.Info("local enrollment token", "state", state, "node_name", cfg.LocalEnrollmentNodeName)
	}

	// First-run setup wizard (Spec B W1). Mint the per-boot token only when no admin
	// exists, so a fresh instance can be claimed via POST /v1/setup/claim; otherwise
	// remove any stale token file. Token custody: a 0600 file only, never the log (a
	// logged token is readable by log-aggregation principals who could then claim the
	// instance) and never persisted across boots. The file write must therefore be
	// fatal on failure rather than degrading to a log-only token.
	setupTokenPath := setup.TokenPath()
	var setupSecret string
	adminCtx, adminCancel := context.WithTimeout(context.Background(), 10*time.Second)
	adminExists, adminErr := authSvc.AdminExists(adminCtx)
	adminCancel()
	if adminErr != nil {
		janitorStop()
		return nil, fmt.Errorf("setup: check admin exists: %w", adminErr)
	}
	if adminExists {
		setup.RemoveTokenFile(setupTokenPath, log)
	} else {
		secret, mErr := setup.MintToken()
		if mErr != nil {
			janitorStop()
			return nil, fmt.Errorf("setup: mint token: %w", mErr)
		}
		setupSecret = secret
		if wErr := setup.WriteTokenFile(setupTokenPath, secret); wErr != nil {
			janitorStop()
			return nil, fmt.Errorf("setup: the per-boot setup token file could not be written (it is the ONLY place the token exists — set QUASAR_SETUP_TOKEN_PATH to a writable location): %w", wErr)
		}
		// Never log the token itself, only where to find it.
		log.Warn("FIRST-RUN SETUP: no admin exists — claim the instance at POST /v1/setup/claim with header X-Quasar-Setup-Token",
			"token_file", setupTokenPath,
			"note", "read the token from the file (e.g. docker exec <control-plane> cat "+setupTokenPath+"); it is per-boot — a restart before claim rotates it")
		if !cfg.TLSEnabled() && len(cfg.TrustedProxies) == 0 {
			log.Warn("FIRST-RUN SETUP cannot be claimed as configured: the claim is refused over plain HTTP, and QUASAR_TLS=off with no QUASAR_TRUSTED_PROXIES leaves no other way in",
				"fix", "turn QUASAR_TLS back on, or name the TLS-terminating reverse proxy in QUASAR_TRUSTED_PROXIES")
		}
	}
	setupHandler := setup.NewService(authSvc, settingsStore, setupSecret, log).
		WithTrustedProxies(cfg.TrustedProxies)

	placementPolicy, err := session.ParsePlacementPolicy(cfg.PlacementPolicy)
	if err != nil {
		janitorStop()
		return nil, fmt.Errorf("placement policy: %w", err)
	}
	log.Info("scheduler placement policy", "policy", placementPolicy.String())

	// #383: encode slots are the transactional reservation, live free VRAM only an
	// advisory veto. config.Load validates these, so nothing unparseable reaches the
	// admission SQL. MinFreeMB 0 is the kill switch.
	vramAdmission := session.VramAdmission{
		MinFreeMB:     cfg.VramMinFreeMB,
		InflightMB:    cfg.VramInflightEstimateMB,
		StalenessSecs: cfg.VramStalenessSecs,
	}
	log.Info("scheduler vram veto",
		"min_free_mb", vramAdmission.MinFreeMB,
		"inflight_estimate_mb", vramAdmission.InflightMB,
		"staleness_secs", vramAdmission.StalenessSecs,
		"enabled", vramAdmission.MinFreeMB > 0)

	// The evidence-gated readiness filter (amendment 11). The window reaches the
	// host read path too (crudHandler below): a host that reads `active` while
	// admission abstains is a console that contradicts the scheduler.
	log.Info("scheduler readiness gate", "stale_secs", cfg.ReadinessStaleSecs)

	sessionStore := session.NewStore(pool,
		session.WithPlacementPolicy(placementPolicy),
		session.WithVramAdmission(vramAdmission),
		session.WithReadinessStaleSecs(int(cfg.ReadinessStaleSecs)))

	// The only thing that deletes session telemetry. On the dispatcher rather than
	// its own ticker so it is single-flight across control-plane instances.
	telemetryPolicy := cfg.TelemetryPolicy()
	log.Info("session telemetry retention",
		"rolling_window", telemetryPolicy.Rolling.String(),
		"post_mortem_retention", telemetryPolicy.PostMortem.String(),
		"knobs", "QUASAR_TELEMETRY_ROLLING_WINDOW / QUASAR_TELEMETRY_POSTMORTEM_RETENTION")
	telemetryStore := sessionStore.Telemetry()
	jobRegistry.MustRegister(jobs.Definition{
		ID:   "telemetry.retain",
		Name: "Session telemetry retention",
		Description: "Trims live sessions to the rolling window and sweeps terminal sessions " +
			"past their post-mortem retention. Captures (diag.*) are exempt.",
		Plane:       jobs.PlaneControl,
		Scope:       jobs.ScopeInstance,
		Managed:     true,
		Default:     jobs.Schedule{Kind: jobs.KindInterval, IntervalSecs: 300},
		EnvOverride: "QUASAR_TELEMETRY_RETAIN_INTERVAL",
		Run: func(ctx context.Context, rc jobs.RunContext) (jobs.Outcome, error) {
			rep, err := telemetry.RunRetention(ctx, telemetryStore, telemetryPolicy, log)
			if err != nil {
				return jobs.Outcome{}, err
			}
			return jobs.Succeeded(jobs.Summary{
				"rolling_samples":    rep.RollingSamples,
				"rolling_events":     rep.RollingEvents,
				"postmortem_samples": rep.PostMortemSamples,
				"postmortem_events":  rep.PostMortemEvents,
				"postmortem_clocks":  rep.PostMortemClocks,
				"total":              rep.Total(),
				"truncated":          rep.Truncated,
				"took_ms":            rep.Duration.Milliseconds(),
			}), nil
		},
	})
	cfgStore := hostcfg.NewStore(pool)
	// Fence unstarted RH05 approvals and journal inventory before HTTP admission
	// or agent registration can observe this control-plane incarnation.
	idleBootCtx, idleBootCancel := context.WithTimeout(context.Background(), 10*time.Second)
	idleBoot, bootErr := cfgStore.StartRH05Boot(idleBootCtx)
	idleBootCancel()
	if bootErr != nil {
		janitorStop()
		return nil, fmt.Errorf("start RH05 approval boot: %w", bootErr)
	}
	consoleStore := console.NewStore(pool)
	auditStore := audit.NewStore(pool)
	agentRegistry := agentws.NewRegistry(log)
	relayBus := agentws.NewRelayBus(log)

	// P5-02: the provider setting and each host's effective home root (hostcfg
	// override → agent effective_settings → QUASAR_HOME_ROOT) resolve fresh per
	// launch, so a UI flip needs no restart.
	homeRootEnv := strings.TrimSpace(os.Getenv("QUASAR_HOME_ROOT"))
	homeProvider := storage.New(pool, settingsStore,
		storage.HostRootResolverFuncs{
			Read: func(ctx context.Context, hostID string) (string, error) {
				return cfgStore.HomeRoot(ctx, hostID, homeRootEnv)
			},
			Locked: func(ctx context.Context, tx pgx.Tx, hostID string) (string, error) {
				return cfgStore.HomeRootTx(ctx, tx, hostID, homeRootEnv)
			},
		})
	homeProvider.SetHomeCleanupCapability(agentRegistry.CurrentHomeCleanupCapability)
	jobRegistry.MustRegister(jobs.Definition{
		ID:          "storage.home_janitor",
		Name:        "Home janitor",
		Description: "Hard-deletes tombstoned user_homes rows past grace whose host is gone.",
		Plane:       jobs.PlaneControl,
		Scope:       jobs.ScopeInstance,
		Managed:     true,
		Default:     jobs.Schedule{Kind: jobs.KindInterval, IntervalSecs: 6 * 3600},
		Run: func(ctx context.Context, rc jobs.RunContext) (jobs.Outcome, error) {
			n, err := homeProvider.SweepHomes(ctx, log)
			if err != nil {
				return jobs.Outcome{}, err
			}
			return jobs.Succeeded(jobs.Summary{"deleted_unreapable": n}), nil
		},
	})

	// Captured BEFORE the coordinator exists, so the stale sweep's grace runs
	// from this process's start. Without it a control plane restarting after a
	// quiet period would reap every session in its first tick, before any agent
	// could reconnect (#128).
	bootedAt := time.Now()
	coordinator := session.NewCoordinator(sessionStore, agentRegistry, log,
		session.WithHomeProvider(homeProvider),
		// The terminal-failure edge has no acting admin, so it is recorded here
		// rather than from a handler.
		session.WithAuditor(auditStore),
		// Mic capture (spec §3.5): the launcher reads mic_capture_enabled per launch.
		session.WithMicSettings(settingsStore),
		// #11: uncordon must check the live connection, not just hosts.status — a
		// control-plane restart leaves a draining row whose agent has not reconnected.
		session.WithAgentConnectivity(agentRegistry),
		// #402: the relay buffers agent signaling frames per session while no browser
		// is attached. Register/Unregister are browser-driven, so a headless session
		// would leak its buffer; the coordinator evicts at every terminal transition.
		session.WithSessionForgetter(relayBus),
		// #492: a (re)registering agent is not running the job runs its previous
		// process claimed and will never report them. Closing them here frees the
		// job_runs_open_per_target single-flight slot now instead of an hour later.
		session.WithJobReclaimer(func(ctx context.Context, hostID, reason string) (int, error) {
			if jobsDispatcher == nil {
				return 0, nil
			}
			return jobsDispatcher.ReclaimHostRuns(ctx, hostID, reason)
		}))
	bumpCtx, bumpCancel := context.WithTimeout(context.Background(), time.Minute)
	bumpErr := coordinator.BumpRevisions(bumpCtx)
	bumpCancel()
	if bumpErr != nil {
		janitorStop()
		return nil, fmt.Errorf("bump session revisions: %w", bumpErr)
	}

	// #128: the backstop for the grace window. HostDisconnected and
	// AgentReconnected no longer reap `running` rows -- the agent may be holding
	// them across a control-plane restart -- so something has to terminalise the
	// sessions of a host that never comes back. Process-lifetime, like the other
	// background loops here.
	// janitorCtx, not Background: Stop() cancels it, so the sweep does not keep
	// running through shutdown and leak a goroutine per Services built (the DB
	// tests construct several).
	go coordinator.RunStaleSweep(janitorCtx, bootedAt,
		time.Duration(cfg.SessionGraceSecs)*time.Second)
	log.Info("session stale-host sweep started",
		"grace_secs", cfg.SessionGraceSecs, "booted_at", bootedAt.Format(time.RFC3339))
	go coordinator.RunEntitlementSweep(janitorCtx)
	go coordinator.RunTeardownSweep(janitorCtx)

	jobRegistry.MustRegister(jobs.Definition{
		ID:          "session.parked_expire",
		Name:        "Warm Steam expiry",
		Description: "Stops every parked session past its idle deadline, and every one while warm Steam is off.",
		Plane:       jobs.PlaneControl,
		Scope:       jobs.ScopeInstance,
		Managed:     true,
		Default:     jobs.Schedule{Kind: jobs.KindInterval, IntervalSecs: 60},
		Run: func(ctx context.Context, rc jobs.RunContext) (jobs.Outcome, error) {
			n, err := coordinator.ExpireParked(ctx)
			if err != nil {
				return jobs.Outcome{}, err
			}
			return jobs.Succeeded(jobs.Summary{"stopped": n}), nil
		},
	})

	authHandler := auth.NewHandler(authSvc, auditStore).
		WithVersionPolicy(cfg.MinClientVersion, cfg.LatestClientVersion).
		WithMediaEngineFloor(cfg.MinGStreamerVersion).
		WithTrustedProxies(cfg.TrustedProxies).
		WithPublicBaseURL(cfg.PublicBaseURL).
		WithLogger(log)
	if !cfg.TLSEnabled() && len(cfg.TrustedProxies) == 0 {
		log.Warn("nobody can sign in: QUASAR_TLS=off with no QUASAR_TRUSTED_PROXIES, and sign-in, registration and password change are refused over plain HTTP",
			"fix", "turn QUASAR_TLS back on, or name the TLS-terminating reverse proxy in QUASAR_TRUSTED_PROXIES")
	}
	crudHandler := crud.NewHandler(pool, auditStore)
	crudHandler.SetRegistry(agentRegistry) // lets DELETE /v1/hosts/{id} check live connectivity
	// The same own-machine decision Remove host makes: Forget host must not drop this machine's row.
	crudHandler.SetOwnMachine(ownMachineGuard(cfg))
	crudHandler.SetReadinessStaleSecs(int(cfg.ReadinessStaleSecs))
	crudHandler.SetSessionRevoker(coordinator.StopUnentitledSessions)
	sessionHandler := session.NewHandler(coordinator, sessionStore, auditStore).
		WithPublicBaseURL(cfg.PublicBaseURL).
		WithICEServers(cfg.ICEServers).
		WithMediaEngineGate(authHandler.RequireMediaEngine)
	// #509: log the state either way - "none configured" is the default and also the
	// whole explanation for a WAN session that negotiates but never gets media.
	// Credentials must stay redacted.
	if len(cfg.ICEServers) == 0 {
		log.Info("ice servers: none configured; clients gather host candidates only " +
			"(LAN or VPN reachability required — deploy/README.md, QUASAR_ICE_SERVERS)")
	} else {
		log.Info("ice servers configured", "count", len(cfg.ICEServers),
			"servers", ice.Redact(cfg.ICEServers))
	}
	// Device revoke reuses the coordinator's teardown (LP-SEC-01 §B.6, no wire change).
	deviceStopper := func(ctx context.Context, sessionID, reason string) error {
		_, err := coordinator.Stop(ctx, sessionID, reason)
		return err
	}
	deviceHandler := devices.NewHandler(devices.NewStore(pool), deviceStopper)
	// One shared origin resolver (wizard v2 §S6e, migration 0064). internal/signal
	// enforces with it, internal/access reports from it, and they must get the same
	// instance: two copies drifted, and the diagnostic said "allowed" for an origin
	// the socket refused. AllowedOriginsSet is not redundant with the value - without
	// the presence flag an unset var looks "set to empty" and pins the column off.
	originResolver := origins.NewResolver(cfg.AllowedOrigins, cfg.AllowedOriginsSet, settingsStore, log)
	signalHandler := signalpkg.NewHandler(sessionStore, agentRegistry, relayBus, log, originResolver).
		WithTrustedProxies(cfg.TrustedProxies).
		WithAttachments(coordinator)
	agentHandler := agentws.NewHandler(pool, log, agentRegistry, coordinator, relayBus, cfgStore, consoleStore, idleBoot).
		WithTrustedProxies(cfg.TrustedProxies).
		WithRegisterTimeout(cfg.AgentRegisterTimeout).
		WithAuditor(auditStore)
	if cfg.ConsoleDisconnectGraceSet {
		agentHandler.WithConsoleDisconnectGrace(cfg.ConsoleDisconnectGrace)
	}
	// CM-09 item 2: console re-eval hook, set after both exist. A plain func value
	// because session must not import agentws.Handler, only its agentws.Events subset.
	coordinator.ConsoleReeval = agentHandler.ConsoleSessionTerminated
	coordinator.ConsoleRecheck = agentHandler.ConsoleHoldReleased
	storageHandler := storage.NewHandler(homeProvider, auditStore)
	cfgHandler := hostcfg.NewHandler(cfgStore, agentRegistry, sessionStore, auditStore)
	settingsHandler := settings.NewHandler(settingsStore, auditStore)
	settingsHandler.OnAllowedOriginsChanged = originResolver.Invalidate
	settingsHandler.WebhookHostAllowed = platform.WebhookHostAllowed
	invitesHandler := invites.NewHandler(invites.NewStore(pool), cfg.PublicBaseURL, auditStore)
	compatStore := compat.NewStore(pool)
	compatStore.Auditor = auditStore
	compatStore.Superseder = coordinator.SupersedeParked
	compatStore.Stopper = coordinator.StopByAdmin
	go compatStore.RunStopLoop(janitorCtx, time.Minute)
	go compatStore.RunReconcile(janitorCtx) // retried with backoff; boot does not wait on it (#1122)
	// The compat_tools.converge job (amendment 56): desired state is every enabled GE tool on every
	// compat_tools_v1 host; runs are filled with the host's first difference when it claims one.
	compatConv := compat.NewConverger(pool, jobStore, auditStore, log)
	compatConv.Supported = agentRegistry.SupportsCompatTools
	compatGitHub, err := compat.NewGitHub(log)
	if err != nil {
		janitorStop()
		return nil, fmt.Errorf("compat tools github client: %w", err)
	}
	compatHandler := compat.NewHandler(compatStore, auditStore, compatConv, compatGitHub)
	driveHandler := librarydrive.NewHandler(librarydrive.NewStore(pool), auditStore, agentRegistry)
	enrollHandler := hostenroll.NewHandler(hostenroll.NewStore(pool), auditStore)
	consoleHandler := console.NewHandler(consoleStore, agentRegistry, auditStore)
	auditHandler := audit.NewHandler(auditStore)

	secretStore := secrets.NewStore(pool, keyring, secrets.DefaultRegistry())
	// Log the state, never a key or any part of one.
	log.Info("encrypted secrets", "master_key_configured", secretStore.Available(),
		"key_versions", secretStore.KeyVersions())
	// #522: an unset master key degrades a feature class, and the INFO line above
	// is invisible to an operator who never reads logs. Warn every boot while the
	// deployment stays in that state.
	if w := secretStore.BootWarning(); w != "" {
		log.Warn(w)
	}
	secretsHandler := secrets.NewHandler(secretStore, log, auditStore)

	// §S6a/S6b. Reports on certManager (the cert the listener serves, not a re-read
	// file) and on the shared origin resolver (what the socket enforces, not what the
	// database says). POST /v1/admin/tls/certificate (§S6d) is not here: a
	// header-based transport gate on the shared router was holed repeatedly.
	accessHandler := access.NewService(certManager, originResolver, log)

	// Cover artwork (UI-P7). Fail-open: a failure here never fails startup, the
	// library degrades to the gradient tile and the routes answer 503. The API key
	// is resolved per use from the secrets store (falling back to
	// QUASAR_STEAMGRIDDB_API_KEY), not read here, so a UI change needs no restart.
	var artworkHandler *artwork.Handler
	artworkOpts := artwork.Options{
		ProviderSource: artwork.NewSecretProviderSource(
			secretStore, cfg.ArtworkAPIKey, cfg.ArtworkProviderDisabled(), log),
		MaxImageBytes: int64(cfg.ArtworkMaxBytes),
		SweepInterval: cfg.ArtworkInterval,
	}
	artworkSvc, artErr := artwork.New(artwork.NewStore(pool), cfg.ArtworkDir, artworkOpts, log)
	if artErr != nil {
		log.Warn("artwork service unavailable — the library will render its gradient fallback",
			"err", artErr, "dir", cfg.ArtworkDir)
	} else {
		// Log the state, never the key. Unconfigured is the default, not a warning.
		artInfo := artworkSvc.ProviderStatus(context.Background())
		log.Info("cover artwork", "provider_configured", artInfo.Configured,
			"provider", artInfo.Name, "credential_origin", artInfo.Origin,
			"cache_dir", cfg.ArtworkDir)
		// The artwork.prune_orphans job below does not replace this boot-time pass.
		if n, err := artworkSvc.PruneOrphans(context.Background()); err != nil {
			log.Warn("artwork: orphan prune failed", "err", err)
		} else if n > 0 {
			log.Info("artwork: pruned unreferenced cached images", "count", n)
		}

		// Default matches cfg.ArtworkInterval's own default (900s);
		// QUASAR_ARTWORK_SWEEP_INTERVAL stays authoritative via EnvOverride.
		svc := artworkSvc
		jobRegistry.MustRegister(jobs.Definition{
			ID:          "artwork.sweep",
			Name:        "Artwork grabber",
			Description: "Resolves cover and hero art for apps that have no artwork record, and fetches again any cached image that has gone missing.",
			Plane:       jobs.PlaneControl,
			Scope:       jobs.ScopeInstance,
			Managed:     true,
			Default: jobs.Schedule{
				Kind:         jobs.KindInterval,
				IntervalSecs: 900,
			},
			EnvOverride: "QUASAR_ARTWORK_SWEEP_INTERVAL",
			Run: func(ctx context.Context, rc jobs.RunContext) (jobs.Outcome, error) {
				res := svc.SweepOnce(ctx)
				if !res.ProviderConfigured {
					return jobs.Skipped("no artwork provider configured"), nil
				}
				return jobs.Succeeded(jobs.Summary{
					"apps_considered":  res.AppsConsidered,
					"artwork_resolved": res.ArtworkResolved,
					"no_match":         res.NoMatch,
					"artwork_repaired": res.ArtworkRepaired,
					"logo_icon_filled": res.LogoIconFilled,
				}), nil
			},
		})
		jobRegistry.MustRegister(jobs.Definition{
			ID:          "artwork.prune_orphans",
			Name:        "Artwork orphan prune",
			Description: "Deletes cached artwork blobs no artwork row references.",
			Plane:       jobs.PlaneControl,
			Scope:       jobs.ScopeInstance,
			Managed:     true,
			Default: jobs.Schedule{
				Kind: jobs.KindManual,
			},
			Run: func(ctx context.Context, rc jobs.RunContext) (jobs.Outcome, error) {
				n, err := svc.PruneOrphans(ctx)
				if err != nil {
					return jobs.Outcome{}, err
				}
				return jobs.Succeeded(jobs.Summary{"pruned": n}), nil
			},
		})
	}
	artworkHandler = artwork.NewHandler(artworkSvc, log, auditStore)

	// Steam library discovery (Phase 4, spec §7/§8/§11; migration 0047). Off by
	// default two independent ways: the instance_settings flag (migration 0045), and
	// QUASAR_LIBRARY_SCAN_INTERVAL, which forces the janitor off regardless of the
	// database. The janitor reads settings per pass, never here, so a UI toggle needs
	// no restart.
	//
	// libraryResolver is the one env-override-else-database resolver (resolve.go),
	// handed to both janitor and handler so the admin status panel cannot disagree
	// with what the scheduler did. appDetails is built enabled=true unconditionally;
	// the real gate is libraryResolver.AppDetailsEnabled, checked in handler.go
	// before Classify (its static switch survives only for
	// TestAppDetailsDisabledMakesNoRequest).
	libraryStore := library.NewStore(pool)
	appDetails := library.NewAppDetails(true, log)
	libraryResolver := library.NewResolver(settingsStore,
		cfg.LibraryScanIntervalSet, cfg.LibraryScanInterval,
		cfg.SteamAppDetailsLookupSet, cfg.SteamAppDetailsLookup)
	log.Info("library discovery",
		"scan_interval_env_set", cfg.LibraryScanIntervalSet, "scan_interval_env", cfg.LibraryScanInterval,
		"appdetails_lookup_env_set", cfg.SteamAppDetailsLookupSet, "appdetails_lookup_env", cfg.SteamAppDetailsLookup)
	libraryJanitor := library.NewJanitor(libraryStore, settingsStore, libraryResolver, log)
	libraryHandler := library.NewHandler(libraryStore, homeProvider, settingsStore,
		appDetails, libraryResolver, log, auditStore)
	if artErr == nil {
		// A scan resolves artwork for the tiles it creates right after it commits (#384);
		// artwork.sweep stays the backstop for anything that pass misses.
		libraryHandler.SetArtwork(artworkSvc)
	}

	// The job's period is the resolved scan interval (IntervalSource), so Settings, Libraries,
	// Scan interval and QUASAR_LIBRARY_SCAN_INTERVAL drive it with no second write. The seeded
	// interval_secs below is never read for scheduling.
	jobRegistry.MustRegister(jobs.Definition{
		ID:          "library.discovery",
		Name:        "Steam library discovery",
		Description: "Enqueues and reconciles per-(user, app, host) library scans.",
		Plane:       jobs.PlaneControl,
		Scope:       jobs.ScopeInstance,
		Managed:     true,
		Default: jobs.Schedule{
			Kind:         jobs.KindInterval,
			IntervalSecs: 360 * 60,
		},
		EnvOverride:       "QUASAR_LIBRARY_SCAN_INTERVAL",
		IntervalSource:    libraryResolver.ScanInterval,
		IntervalOwner:     "instance_settings.library_discovery_interval_minutes",
		IntervalOwnerHint: "Settings, Libraries, Scan interval",
		Run: func(ctx context.Context, rc jobs.RunContext) (jobs.Outcome, error) {
			res, skip := libraryJanitor.RunOnce(ctx)
			if skip != "" {
				return jobs.Skipped(skip), nil
			}
			return jobs.Succeeded(jobs.Summary{
				"enqueued":           res.Enqueued,
				"returned_abandoned": res.ReturnedAbandoned,
				"expired":            res.Expired,
				"pruned":             res.Pruned,
			}), nil
		},
	})

	// Enabling discovery must not wait for the next scheduled pass: a pass that read
	// `false` already scheduled its successor a full interval out, so without this
	// nudge switching the feature on could take most of a day to produce one tile.
	// A plain func value because internal/library imports internal/settings, so
	// settings must never import library back. Enqueue runs on its own goroutine so
	// it can never stall an admin's PATCH.
	settingsHandler.OnLibraryDiscoveryEnabled = func() {
		go func() {
			ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
			defer cancel()
			if _, err := jobsDispatcher.Enqueue(ctx, "library.discovery", "", nil); err != nil {
				log.Warn("library discovery: could not nudge a pass via the jobs framework", "err", err)
			}
		}()
	}

	// App-image catalog + ensure. semantics: control-api.md §"App-image catalog +
	// management" (sync is fail-open - the cached catalog keeps serving and the
	// failure surfaces as sync_error). The ensurer is wired as agentws' ImageEvents,
	// not the coordinator's Events: image presence has a separate owner
	// (agentws/images.go). The Store gets the Ensurer after both exist, so actions
	// and the auto update policy dispatch through one seam and cannot diverge.
	imagesStore := images.NewStore(pool)
	imagesStore.SetLogger(log)
	// Trust boundary: only provider names the operator listed in
	// QUASAR_LIBRARY_PROVIDERS are auto-installed, never one a compromised catalog
	// claims. Must be set before the reconciler goroutine below can read it.
	imagesStore.SetProviderAllowlist(os.Getenv("QUASAR_LIBRARY_PROVIDERS"))
	imagesHandler := images.NewHandler(imagesStore, auditStore)
	imagesEnsurer := images.NewEnsurer(pool, agentRegistry, log)
	coordinator.SetLazyImagePreparer(imagesEnsurer)
	imagesStore.SetEnsurer(imagesEnsurer)
	imagesHandler.SetRetryEnsurer(imagesEnsurer)
	imagesCleanup := images.NewCleanupService(janitorCtx, pool, agentRegistry)
	imagesCleanup.SetEnsurer(imagesEnsurer)
	imagesCleanup.SetAuditor(auditStore)
	imagesStore.SetCleanupService(imagesCleanup)
	imagesEnsurer.SetCleanupService(imagesCleanup)
	go imagesCleanup.RunRetention(janitorCtx)
	imagesHandler.SetCleanupService(imagesCleanup)
	crudHandler.SetImageReconciler(imagesEnsurer.EnsureAll)
	crudHandler.SetImageEvidence(imagesEnsurer.CurrentImageEvidence)
	go imagesEnsurer.RunRequirementReconcile(janitorCtx)
	preparationStore := preparation.New(pool)
	agentHandler.SetPreparation(preparationStore)
	agentHandler.OnPreparationReport = imagesEnsurer.ReconcilePreparation
	agentHandler.OnCompatTools = func(ctx context.Context, hostID string) { compatConv.Host(ctx, hostID, false) }
	agentHandler.SetImageEvents(imagesEnsurer)
	agentHandler.SetImageCleanupEvents(imagesCleanup)

	// Provider reconciliation. semantics: control-api.md §"P5 side effect".
	//
	// One level-triggered, coalescing reconciler: every trigger pokes the same worker,
	// which reads the current library_discovery_enabled and drives the world to match.
	// Level, not edge: a goroutine per transition is a race with no ordering - an
	// enable descheduled behind a later disable lands after it, leaving apps enabled
	// with discovery off. A worker, not a mutex: with a goroutine per trigger each
	// timeout starts before the lock is acquired, so a disable queued behind a slow
	// ensure can expire and die with no future trigger to fix it.
	//
	// providerReconcileC is cap-1 with a non-blocking send: poking a full channel is a
	// no-op, since the queued pass reads the level itself, and goroutine growth is
	// bounded at one. Migration 0060's library_discovery_suspended carries "only an
	// explicit enable may re-enable apps" in the data, so any enabled-level pass
	// restores exactly the apps this reconciler suspended.
	providerReconcileC := make(chan struct{}, 1)
	reconcileProviders := func() {
		select {
		case providerReconcileC <- struct{}{}:
		default: // a pass is already queued; it will read the level for us
		}
	}
	// Own context, so it is never inside another operation's spent budget.
	convergeProviderApps := func(enabled bool) {
		ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
		defer cancel()
		if !enabled {
			// Suspend only: never uninstall the image and never delete an app,
			// which would cascade the discovered tiles.
			if _, err := imagesStore.SuspendProviderApps(ctx); err != nil {
				log.Error("library provider suspend failed", "err", err)
			}
			return
		}
		if _, err := imagesStore.RestoreProviderApps(ctx); err != nil {
			log.Error("library provider restore failed", "err", err)
		}
	}
	go func() {
		for range providerReconcileC {
			func() {
				ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
				defer cancel()

				enabled, err := settingsStore.LibraryDiscoveryEnabled(ctx)
				if err != nil {
					log.Error("library provider reconcile: read discovery switch failed", "err", err)
					return
				}
				if !enabled {
					convergeProviderApps(false)
					return
				}
				if err := imagesStore.EnsureProviders(ctx); err != nil {
					log.Error("library provider auto-ensure failed", "err", err)
				}
				// Re-read on a fresh context: EnsureProviders is long and may have
				// exhausted ctx. A disable committed while it ran must win.
				rctx, rcancel := context.WithTimeout(context.Background(), 15*time.Second)
				enabled, err = settingsStore.LibraryDiscoveryEnabled(rctx)
				rcancel()
				if err != nil {
					log.Error("library provider reconcile: re-read discovery switch failed", "err", err)
					return
				}
				convergeProviderApps(enabled)
			}()
		}
	}()
	// All four triggers are the same call: both settings flips, every successful
	// catalog sync (a provider unresolved at enable can finally resolve), and startup
	// (converges an upgrade already enabled, or a process that exited mid-pass).
	settingsHandler.EnsureLibraryProviders = reconcileProviders
	settingsHandler.DisableLibraryProviders = reconcileProviders
	imagesStore.SetOnSyncSuccess(reconcileProviders)
	reconcileProviders()

	// Registered here, unconditionally, not next to devauth.Register in main.go:
	// registering a job after jobRegistry.Sync has run keeps it out of the `jobs`
	// table until the next boot, and this reaper must run flag or no flag.
	jobRegistry.MustRegister(jobs.Definition{
		ID:          "devauth.reaper",
		Name:        "Dev-agent-auth identity reaper",
		Description: "Deletes expired throwaway (#399 dev-agent-auth) identities.",
		Plane:       jobs.PlaneControl,
		Scope:       jobs.ScopeInstance,
		Managed:     true,
		Default:     jobs.Schedule{Kind: jobs.KindInterval, IntervalSecs: int32(devauth.ReapInterval.Seconds())},
		Run: func(ctx context.Context, rc jobs.RunContext) (jobs.Outcome, error) {
			rep, err := devauth.ReapOnce(ctx, authSvc, log)
			if err != nil && rep == (auth.ReapReport{}) {
				// The listing query failed. Per-row failures ReapOnce swallows.
				return jobs.Outcome{}, err
			}
			return jobs.Succeeded(jobs.Summary{
				"deleted":      rep.Deleted,
				"in_session":   rep.InSession,
				"pending_home": rep.PendingHome,
				"failed":       rep.Failed,
				"hosts_nudged": rep.HostsNudged,
			}), nil
		},
	})

	// Agent-plane jobs. No Run func: the control plane owns the schedule and the run
	// record, the host owns the work. Materialized here, claimed over
	// GET /v1/agent/jobs/pending, run by node-agent/src/agent.rs, closed by
	// POST /v1/agent/jobs/report; protocol/agent-api.md is untouched. Kill switches
	// widen: each job's `enabled` flag (disabled never runs, not even manually) ->
	// QUASAR_JOBS -> host-side knobs, which report `skipped` with a reason.
	jobRegistry.MustRegister(jobs.Definition{
		ID:          "template.warmup",
		Name:        "Golden-home template warm-up",
		Description: "Prepares the adopted official Steam image in a disposable home. Requires the Steam source policy, a ready image, and current host acknowledgement. Explicit host opt-outs remain authoritative.",
		Plane:       jobs.PlaneAgent,
		Scope:       jobs.ScopeHost,
		Managed:     true,
		// Event, not interval: trigger is images.Ensurer.AgentImageState ->
		// Dispatcher.Enqueue. No default window; an operator PATCHes one (design §8.3).
		Default: jobs.Schedule{Kind: jobs.KindEvent},
		// A host refusing to build is a deferral reported by the runner; the
		// dispatcher's persisted backoff (30s doubling to 15min) replaces the agent's
		// in-memory ladder, which evaporated on every reconnect. An event run's params
		// come from the image that reached `ready`; a manual run has none, so it must
		// resolve them here or the host fails the run with `params incomplete`.
		ResolveParams:  imagesEnsurer.WarmupParamsForHost,
		ValidateParams: preparationStore.AllowJob,
		OnTerminal: func(ctx context.Context, run jobs.Run) {
			changed, err := preparationStore.ReconcileClosedJob(ctx, run.HostID, run.Params)
			if err != nil {
				log.Warn("Steam preparation closed-job reconciliation failed", "host_id", run.HostID, "err", err)
			} else if changed {
				imagesEnsurer.ReconcilePreparation(run.HostID)
			}
		},
	})
	jobRegistry.MustRegister(jobs.Definition{
		ID:          compat.JobID,
		Name:        "Compatibility tools",
		Description: "Installs every enabled GE-Proton release on each host and removes the others, one action per run, under the trust rules (control-api.md §Compatibility tools). Disabling this job stops installs and removals and changes nothing on disk.",
		Plane:       jobs.PlaneAgent,
		Scope:       jobs.ScopeHost,
		Managed:     true,
		Default:     jobs.Schedule{Kind: jobs.KindEvent},
		FillParams:  compatConv.Params,
		OnTerminal:  compatConv.Closed,
	})
	jobRegistry.MustRegister(jobs.Definition{
		ID:          homeGCJobID,
		Name:        "Home backing-store GC",
		Description: "Reaps the docker volume or directory behind each user home the control plane has tombstoned: past its 24 h grace period, or at once when the owning user is gone (#175, #92).",
		Plane:       jobs.PlaneAgent,
		Scope:       jobs.ScopeHost,
		Managed:     true,
		// Reproduces the agent ticker exactly: adoption must not change its timing.
		Default: jobs.Schedule{Kind: jobs.KindInterval, IntervalSecs: 6 * 3600},
	})

	// Platform-release detection (#104/#110). Weekly in a one-hour window that
	// opens 02:00 Monday UTC, or daily at 02:00 UTC (release_check, amendment 48):
	// a self-hosted instance learns about a release on the operator's quiet hour. "Check now" is this job's run-now
	// action and bypasses the window, as it does for every job.
	platformStore := platform.NewStore(pool)
	releaseRepo := platform.ConfiguredReleaseRepo()
	var releaseDetector *platform.Detector
	if releaseRepo != "" {
		releaseClient, err := platform.NewReleaseClient()
		if err != nil {
			janitorStop()
			return nil, fmt.Errorf("platform release egress client: %w", err)
		}
		releaseDetector = platform.NewDetector(
			platform.NewGitHubSource(releaseClient, platform.ConfiguredReleaseAPI(), releaseRepo,
				os.Getenv("QUASAR_PLATFORM_RELEASE_TOKEN"), platform.ReleaseAssetHosts()),
			platformStore, log)
		// An owned install's recovery actor grades each new stable release's signature (#824).
		if cfg.RecoveryControlSocket != "" {
			releaseDetector = releaseDetector.WithVerifier(platform.NewActorClient(cfg.RecoveryControlSocket))
		}

		// The edge channel reads the images themselves, so it needs the registry
		// client rather than the GitHub one. The platform registry is added to
		// the image allowlist here so repointing it takes one knob, not two.
		platformRegistry := platform.ConfiguredPlatformRegistry()
		platformImages := images.NewRegistryResolverForHosts(nil, images.RegistryEgressHosts(platformRegistry))
		releaseDetector = releaseDetector.WithEdge(
			platform.NewRegistryEdgeSource(platformImages, platformRegistry, releaseRepo),
			settingsStore.ReleaseChannel).
			WithPreview(platform.NewRegistryPreviewSource(platformImages, platformRegistry, releaseRepo))
	}
	// Platform-release APPLY (#116, amendment 2). The runner is the per-host
	// state machine; its three effects are wired here because internal/platform
	// must not import internal/session or internal/agentws (the one-way
	// dependency the control-plane/agent split rests on).
	//
	// Cordon is the EXISTING drain with force=false: this path never stops a
	// session, because the recreate does that and doing it twice can only fail
	// halfway. Uncordon's ErrHostNotResumable on an offline host is expected —
	// a host mid-recreate has no agent, and its register brings it back online.
	admissionStore := admission.NewStore(pool)
	// Developer apply (amendment 14): the namespaces checked up front, and where
	// the images' build identity is read — the allowed namespaces' registries over
	// the hardened client, plus any plain-HTTP test registry the operator names.
	developerNamespaces := platform.ParseNamespaces(os.Getenv("QUASAR_UPDATER_ALLOWED_NAMESPACES"))
	insecureRegistries := platform.ConfiguredInsecureRegistries()
	developerImages := platform.NewRegistryDeveloperImages(platform.RoutedInspector{
		Plain:      images.NewPlainHTTPRegistryResolver(insecureRegistries, 30*time.Second),
		PlainHosts: insecureRegistries,
		TLS: images.NewRegistryResolverForHosts(nil, images.RegistryEgressHosts(
			append(platform.NamespaceHosts(developerNamespaces), platform.ConfiguredPlatformRegistry())...)),
	})
	applyRunner := platform.NewRunner(platformStore, platform.ApplyDeps{
		DeveloperCommit: developerImages.Commit,
		AcquireOwned: func(ctx context.Context, attemptID, hostID string) error {
			if _, err := admissionStore.Acquire(ctx, hostID, admission.Owner{Kind: admission.Platform, ID: attemptID}, "Platform apply"); err != nil {
				return err
			}
			// Best-effort: expiry and the apply's own drain stop parked sessions too.
			if err := coordinator.StopParkedOnHost(ctx, hostID); err != nil {
				log.Warn("platform apply: stopping parked sessions failed", "host_id", hostID, "err", err)
			}
			return nil
		},
		ReleaseOwned: func(ctx context.Context, attemptID, hostID string) error {
			_, err := admissionStore.Release(ctx, hostID, admission.Owner{Kind: admission.Platform, ID: attemptID}, agentRegistry.IsConnected(hostID))
			if errors.Is(err, admission.ErrHostNotFound) {
				return nil
			}
			return err
		},
		Send: func(ctx context.Context, hostID string, cmd platform.ApplyCommand) (platform.Ack, error) {
			components := make([]agentws.ReleaseComponent, 0, len(cmd.Components))
			for _, c := range cmd.Components {
				components = append(components, agentws.ReleaseComponent{
					Name: c.Name, Image: c.Image, Digest: c.Digest,
				})
			}
			ack, err := agentRegistry.SendReleaseApply(ctx, hostID, cmd.RequestID, agentws.ReleaseApplyCmd{
				// The command id is the request id: one apply, one identity,
				// and an ack that names the thing it accepted.
				RequestID: cmd.RequestID,
				Release: agentws.ReleaseApplyRef{
					ID: cmd.Release.ID, Version: cmd.Release.Version,
					SourceCommit: cmd.Release.SourceCommit,
				},
				Components: components,
				Force:      cmd.Force,
			})
			return platform.Ack{OK: ack.OK, Error: ack.Error}, err
		},
		Connected: agentRegistry.IsConnected,
	}, log)
	agentHandler.SetReleaseEvents(releaseEventsAdapter{runner: applyRunner})
	// An edge release stores no manifest, so its digest is resolved from the
	// commit's image tag at apply time, off the same allowlisted registry the
	// edge detector reads.
	platformRegistryResolver := images.NewRegistryResolverForHosts(nil, images.RegistryEgressHosts(platform.ConfiguredPlatformRegistry()))
	edgeApply := platform.NewEdgeApplyResolver(platformRegistryResolver,
		platform.ConfiguredPlatformRegistry(), platform.ConfiguredReleaseRepo())
	// Preflight's one network collector: do the release's digests resolve at
	// the registry (amendment 9). Invalidated on "Check now" and before an apply.
	imageResolver := platform.NewImageResolver(platformRegistryResolver, edgeApply, 0)
	// The control plane applies ITSELF through the recovery actor on its own
	// machine, over the control socket, never over an agent connection
	// (agent-api.md §release_apply). Without one, nothing can replace it.
	var selfExecutor platform.UpdaterAPI
	if cfg.RecoveryControlSocket != "" {
		selfExecutor = platform.NewActorClient(cfg.RecoveryControlSocket)
	}
	// Two facts say "owned": the socket picks the executor, the machine shape
	// the fleet run's owned rules. The recovery actor's recipe sets both; one
	// without the other is a hand-edited configuration.
	if owned, shaped := cfg.RecoveryControlSocket != "", applyMachineShape(cfg).Role != ""; owned != shaped {
		log.Warn("owned-install configuration is half set: the control socket and the machine shape disagree",
			"token", "owned-install-config-mismatch", "control_socket_set", owned, "machine_shape_set", shaped)
	}
	selfApplier := platform.NewSelfApplier(platformStore, selfExecutor, log)
	selfApplier.DeveloperCommit = developerImages.Commit
	selfApplier.DeveloperSchema = developerImages.SchemaOf
	// The control plane's own machine on an owned install; nil otherwise, and
	// then nothing below reads a socket.
	ownMachine := platform.NewOwnMachineReader(cfg.RecoveryControlSocket)
	// A stale preflight must not authorise a run: dropped before an apply
	// decision and by "Check now".
	refreshPreflight := func() {
		imageResolver.Invalidate()
		ownMachine.Invalidate()
	}

	pDeps := platformDeps(platformStore, settingsStore, jobStore, secretStore)
	pDeps.UpdaterPresent = selfApplier.UpdaterPresent
	pDeps.ControlPlanePreflight = func(context.Context) platform.PreflightFacts {
		return platform.PreflightFacts{NoRecoveryActor: true}
	}
	if ownMachine != nil {
		ownMachine.Log = log
		pDeps.ControlPlanePreflight = ownMachine.PreflightFacts
		pDeps.ControlPlaneMachine = ownMachine.Identity
		pDeps.ControlPlaneInstallMode = ownMachine.InstallMode
		pDeps.ControlPlaneDatabaseBytes = platformStore.DatabaseBytes
	}
	pDeps.MachineShape = machineShape(cfg)
	pDeps.ImageFor = imageResolver.Check
	// #169: the live registry, not the `status` column, answers "is this host's
	// agent there". The column is stale across every control-plane restart —
	// and a fleet run contains one — and the run's own cordon then rewrites it
	// to `draining`, which is not `offline`. Same function the per-host apply
	// runner already waits on (`Connected` below).
	pDeps.AgentConnected = agentRegistry.IsConnected
	platformHandler := platform.NewHandler(pDeps, log)
	// The fleet run cordons the WHOLE instance for its whole life: every host in
	// it is about to be recreated at its own step. Whether the control-plane step
	// also DRAINS is a per-release decision (#153) that lives in the sequencer.
	fleetCordons := platform.FleetCordons{
		AcquireOwned: func(ctx context.Context, runID, hostID string) error {
			if _, err := admissionStore.Acquire(ctx, hostID, admission.Owner{Kind: admission.Platform, ID: runID}, "Platform apply"); err != nil {
				return err
			}
			// Best-effort: expiry and the apply's own drain stop parked sessions too.
			if err := coordinator.StopParkedOnHost(ctx, hostID); err != nil {
				log.Warn("platform apply: stopping parked sessions failed", "host_id", hostID, "err", err)
			}
			return nil
		},
		ReleaseOwned: func(ctx context.Context, runID, hostID string) error {
			_, err := admissionStore.Release(ctx, hostID, admission.Owner{Kind: admission.Platform, ID: runID}, agentRegistry.IsConnected(hostID))
			if errors.Is(err, admission.ErrHostNotFound) {
				return nil
			}
			return err
		},
		IsConnected: agentRegistry.IsConnected,
		DrainOwned: func(ctx context.Context, _, hostID string) error {
			return coordinator.StopHostSessions(ctx, hostID)
		},
	}
	// Outbound release notification (#123). The webhook is resolved per pass and
	// the detection job calls Notify AFTER a successful pass: a failed delivery
	// is a summary line, never a failed detection.
	webhookConfig := releaseWebhookConfig(settingsStore, secretStore, log)
	releaseNotifier := platform.NewNotifier(platformStore, platform.NotifyDeps{
		View:   platformHandler.ReleaseView,
		Config: webhookConfig,
	}, log)
	platformNotify := platform.NewNotifyHandler(
		platformHandler.ReleaseView, webhookConfig, nil, auditStore, log)

	fleetRunner := platform.NewFleetRunner(platformStore, applyRunner, selfApplier,
		platform.ManifestOrEdge{Edge: edgeApply}, fleetCordons, platformHandler.ReleaseView, log).
		WithMachineShape(applyMachineShape(cfg))
	platformApply := platform.NewApplyHandler(platformStore, applyRunner, platformHandler.ReleaseView, auditStore, log).
		WithPreflightRefresh(refreshPreflight).
		WithEdgeResolver(edgeApply).
		WithFleet(fleetRunner).
		WithDeveloperApply(developerImages, developerNamespaces)
	// A developer apply to this control plane is a standalone control-plane
	// attempt; it holds every host's admission for its duration (#363).
	selfDeveloper := platform.NewSelfDeveloperRunner(platformStore, selfApplier, fleetCordons,
		developerImages.Commit, log)
	selfDeveloper.Migrates = developerImages.Migrates
	platformApply.WithSelfDeveloper(selfDeveloper)
	if ownMachine != nil {
		platformApply.WithOwnMachine(ownMachine)
		fleetRunner.WithOwnMachine(ownMachine)
	}
	platformApply.WithMachineShape(applyMachineShape(cfg))
	// Remove host (amendment 14). "Cordon exactly as a per-host apply does" would use the
	// attempt owner, but a removal writes no attempt row for that owner to belong to, so
	// it takes the manual-drain owner: a removal that stops part-way then leaves a drain
	// the operator can lift from the console.
	platformRemove := platform.NewRemoveHandler(platform.RemoveDeps{
		Store:     platformStore,
		Connected: agentRegistry.IsConnected,
		// The shape the recovery actor wrote into this control plane's configuration,
		// known whether or not the actor answers (control-api.md, machine_node_name).
		SharesOwnMachine: ownMachineGuard(cfg),
		Cordon: func(ctx context.Context, hostID string) (func(context.Context), error) {
			held, err := admissionStore.List(ctx, hostID)
			if err != nil {
				return nil, err
			}
			found := false
			for _, r := range held {
				found = found || r.OwnerKind == admission.Manual
			}
			if _, err := admissionStore.Acquire(ctx, hostID, admission.ManualOwner, admission.ReasonManualDrain); err != nil {
				return nil, err
			}
			return func(ctx context.Context) {
				if found {
					return
				}
				if _, err := admissionStore.Release(ctx, hostID, admission.ManualOwner, agentRegistry.IsConnected(hostID)); err != nil {
					log.Warn("host removal: the cordon it took could not be lifted", "host_id", hostID, "err", err)
				}
			}, nil
		},
		StopSessions: coordinator.StopHostSessions,
		Send: func(ctx context.Context, hostID, requestID string) (platform.Ack, error) {
			ack, err := agentRegistry.SendHostRemove(ctx, hostID, requestID)
			return platform.Ack{OK: ack.OK, Error: ack.Error}, err
		},
		Host: crudHandler.HostBody,
	}, auditStore, log)
	// Closed after construction: the view reports the active run, and the run's
	// skips live on the sequencer the apply handler owns.
	pDeps.ActiveRun = platformApply.ActiveRun
	// An apply the previous process was driving is re-adopted, not orphaned: its
	// deadline is re-armed from started_at, and the row's persisted request id is
	// what still correlates the agent's release_state. A fleet run is re-adopted
	// the same way — including after the restart its own first target caused.
	applyRunner.Adopt(context.Background())
	// A run that already ENDED can still owe the fleet its scheduling back: the
	// terminal state is written before the cordons are lifted, so a failure — or
	// a death — in that window leaves hosts `draining` with nothing non-terminal
	// for Adopt to find. Bounded, idempotent, and once per start (#176).
	//
	// BEFORE Adopt, and it refuses to run while a fleet run is active. An old
	// run's record is a claim about a moment that has passed, so replaying it
	// against a fleet a live run has deliberately cordoned would put hosts back
	// into scheduling mid-update. Here, nothing is active in the database, no run
	// has been started by this process, and the API is not serving yet.
	fleetRunner.ResumeCordonRestores(context.Background())
	// The three adopters partition the open attempts: applyRunner every host
	// attempt, fleetRunner a run's control-plane attempt (run_id set), and
	// selfDeveloper a standalone control-plane attempt (run_id NULL).
	fleetRunner.Adopt(context.Background())
	selfDeveloper.Adopt(context.Background())

	// Unattended automatic apply (#122). Constructed here because it needs the
	// fleet runner's Start and the view that reports the active run — it is a
	// TRIGGER on the existing sequencer, not a second one. It never sends
	// `force`: CreateUnattendedRun does not take it.
	autoApplier := platform.NewAutoApplier(platformStore, platform.AutoApplyDeps{
		Enabled: settingsStore.PlatformAutoApply,
		View:    platformHandler.ReleaseView,
		Start:   fleetRunner.Start,
		Audit: func(ctx context.Context, action, targetID string, details map[string]any) {
			// Empty actor: no admin did this.
			audit.TryRecord(ctx, auditStore, "", action, "platform", targetID, details)
		},
	}, log)

	releaseDetect := releaseDetectDefinition(settingsStore.ReleaseCheckPeriod, os.Getenv, log)
	releaseDetect.Run = func(ctx context.Context, rc jobs.RunContext) (jobs.Outcome, error) {
		if releaseDetector == nil {
			return jobs.Skipped("no platform release repository configured (QUASAR_PLATFORM_RELEASE_REPO)"), nil
		}
		refreshPreflight()
		rep, err := releaseDetector.Detect(ctx)
		if err != nil {
			// A failed pass notifies nobody and starts nothing (#1003). A build it
			// did record (the branch half needs no listing) is stored, and it waits
			// for the next pass that SUCCEEDS for both. That is deliberate: the
			// listing is what says which release is newest, so a partial view must
			// never drive a notification or an unattended apply.
			return jobs.Outcome{}, err
		}
		summary := rep.Summary()
		for k, v := range releaseNotifier.Notify(ctx).Summary() {
			summary[k] = v
		}
		// The detection schedule IS the unattended-apply window (#122), so
		// this is the trigger — it runs only on a pass that succeeded, and it
		// never fails the job: a release the instance chose not to install is
		// not a detection failure. Why it did or did not act is in the summary.
		for k, v := range autoApplier.Consider(ctx).Summary() {
			summary[k] = v
		}
		return jobs.Succeeded(summary), nil
	}
	jobRegistry.MustRegister(releaseDetect)

	// Unmanaged legacy jobs (§8.6). Never claimed, never scheduled, "run now"
	// refuses with job_unmanaged (protocol/openapi.yaml unmanaged_note,
	// control-api.md "Unmanaged jobs are listed on purpose").
	for _, u := range []struct {
		id, name, desc, plane, scope, file, detail string
	}{
		{"images.provider_reconcile", "Library-provider reconciler", "Suspends provider apps while library discovery is off, and restores them when it is back on.", "control", "instance", "cmd/quasar-control/app.go", "the level-triggered providerReconcileC worker"},
		{"images.ensure_retry", "Image-ensure retry", "Retries a failed image pull or build, waiting longer after each attempt.", "control", "instance", "internal/images/ensure.go", "scheduleRetry"},
		{"images.registration_reconcile", "Image registration reconciler", "Records which images a reconnecting agent reports it already has.", "control", "instance", "internal/images/ensure.go", "AgentImagesRegistered"},
		{"session.start_watchdog", "Session start watchdog", "Fails a session that never reaches running in time.", "control", "instance", "internal/session/launcher.go", "watchStartToRunning"},
		{"console.selfheal", "Console self-heal backoff", "Backs off, then stops retrying, when a console session keeps dying at start.", "control", "host", "internal/agentws/handler.go", "consoleAuto backoff"},
		{"session.cert_bench", "Encoder cert benchmark", "Benchmarks a host's encoders when an admin asks for it.", "control", "instance", "internal/session/cert_handler.go", ""},
		{"library.scanner", "Steam library ACF scanner", "Polls the control plane for a Steam library scan to run, and reports the result. Its cadence comes from the Steam library discovery job.", "agent", "host", "node-agent/src/agent.rs", "spawn_library_scanner"},
		{"console.hotplug_watcher", "Device hotplug watcher", "Watches for console and storage devices being plugged in or removed.", "agent", "host", "node-agent/src/session/console_hotplug.rs", ""},
		{"images.workers", "Image workers", "Runs the image pull, build and remove requests the control plane sends this host.", "agent", "host", "node-agent/src/images/mod.rs", "spawn_worker"},
	} {
		jobRegistry.MustRegister(jobs.Definition{
			ID:          u.id,
			Name:        u.name,
			Description: unmanagedDescription(u.desc, u.file, u.detail),
			Plane:       jobs.Plane(u.plane),
			Scope:       jobs.Scope(u.scope),
			Managed:     false,
			Default:     jobs.Schedule{Kind: jobs.KindEvent},
		})
	}

	// Sync runs after migrations and before the dispatcher starts. A sync failure must
	// be fatal, or the dispatcher schedules against a table not describing this build.
	jobsCfg := jobs.Config{
		Enabled:       cfg.JobsEnabled,
		TickInterval:  time.Duration(cfg.JobsTickSecs) * time.Second,
		Timezone:      cfg.JobsTimezone,
		HistoryLimit:  int(cfg.JobsRunRetention),
		RetentionDays: int(cfg.JobsRunRetentionDays),
		ClaimTimeout:  time.Duration(cfg.JobsClaimTimeoutSecs) * time.Second,
	}
	syncCtx, syncCancel := context.WithTimeout(context.Background(), 15*time.Second)
	_, syncErr := jobRegistry.Sync(syncCtx, jobStore, jobsCfg.Timezone, jobsCfg.HistoryLimit, log)
	syncCancel()
	if syncErr != nil {
		janitorStop()
		return nil, fmt.Errorf("jobs registry sync: %w", syncErr)
	}
	jobsDispatcher = jobs.New(jobStore, jobRegistry, jobsCfg, log)
	compatConv.Disp = jobsDispatcher
	jobsDispatcher.Start(janitorCtx)
	// The #488 warm-up's event trigger: the one place the control plane learns an
	// image reached `ready`. Wired after the dispatcher exists; until then, and when
	// QUASAR_JOBS leaves it inert, an image_state is ingested as before.
	imagesEnsurer.SetJobEnqueuer(jobEnqueuer{jobsDispatcher})
	// Deleting a user orphans its homes; this turns the next reap from "within
	// the 6h home.gc interval" into "on the next agent poll" (#92).
	authSvc.SetHomeReaper(homeReaper{jobsDispatcher, log})
	jobsHandler := jobs.NewHandler(jobStore, jobRegistry, jobsDispatcher, log, auditStore)

	// Agent auth is homeProvider, the same storage.Manager passed to the storage and
	// library handlers: one node_secret verification across all /v1/agent/* surfaces.
	jobsAgentHandler := jobs.NewAgentHandler(jobStore, jobsDispatcher, homeProvider, log)
	startPreparationPolicyDelivery(janitorCtx, preparationStore, agentRegistry, settingsHandler, imagesEnsurer.ReconcilePreparation, log)

	return &Services{
		cfg:              cfg,
		log:              log,
		authHandler:      authHandler,
		crudHandler:      crudHandler,
		sessionHandler:   sessionHandler,
		deviceHandler:    deviceHandler,
		signalHandler:    signalHandler,
		agentHandler:     agentHandler,
		storageHandler:   storageHandler,
		cfgHandler:       cfgHandler,
		settingsHandler:  settingsHandler,
		invitesHandler:   invitesHandler,
		compatHandler:    compatHandler,
		driveHandler:     driveHandler,
		enrollHandler:    enrollHandler,
		consoleHandler:   consoleHandler,
		platformHandler:  platformHandler,
		platformApply:    platformApply,
		platformRemove:   platformRemove,
		applyRunner:      applyRunner,
		fleetRunner:      fleetRunner,
		selfDeveloper:    selfDeveloper,
		auditHandler:     auditHandler,
		artworkHandler:   artworkHandler,
		platformNotify:   platformNotify,
		secretsHandler:   secretsHandler,
		libraryHandler:   libraryHandler,
		imagesHandler:    imagesHandler,
		setupHandler:     setupHandler,
		accessHandler:    accessHandler,
		jobsHandler:      jobsHandler,
		jobsAgentHandler: jobsAgentHandler,

		pool:           pool,
		enrollPins:     installedEnrollPins(cfg.EnrollPins, cfg.EnrollFallback, platformStore, buildinfo.Get().SourceCommit, ownMachineSource(ownMachine), log),
		authSvc:        authSvc,
		janitorStop:    janitorStop,
		jobsDispatcher: jobsDispatcher,
		coordinator:    coordinator,
	}, nil
}

// RegisterRoutes attaches all HTTP handlers to mux. The RequireAuth → RequireAdmin
// chain is load-bearing (control-api.md §Authorization): which endpoints are
// admin-gated must not change without explicit human sign-off.
func (s *Services) RegisterRoutes(mux httpx.Router) {
	mux.HandleFunc("GET /health", health.Handler(s.pool))
	s.authHandler.Register(mux)
	s.crudHandler.Register(mux, s.authHandler.RequireAuth, s.authHandler.RequireAdmin)
	s.sessionHandler.Register(mux, s.authHandler.RequireAuth, s.authHandler.RequireAdmin)
	s.deviceHandler.Register(mux, s.authHandler.RequireAuth)
	s.signalHandler.Register(mux)
	s.agentHandler.Register(mux)
	s.storageHandler.Register(mux, s.authHandler.RequireAuth, s.authHandler.RequireAdmin)
	s.cfgHandler.Register(mux, s.authHandler.RequireAuth, s.authHandler.RequireAdmin)

	// The server-enforced gate. Access is never UI-gated.
	admin := func(next http.Handler) http.Handler {
		return s.authHandler.RequireAuth(s.authHandler.RequireAdmin(next))
	}
	s.settingsHandler.Register(mux, admin)
	s.settingsHandler.RegisterDescriptor(mux, s.authHandler.RequireAuth)
	s.invitesHandler.Register(mux, admin)
	s.compatHandler.Register(mux, admin)
	s.driveHandler.Register(mux, admin)
	s.enrollHandler.Register(mux, admin)
	s.consoleHandler.Register(mux, admin)
	s.platformHandler.Register(mux, admin)
	s.platformApply.Register(mux, admin)
	s.platformRemove.Register(mux, admin)
	s.platformNotify.Register(mux, admin)
	s.auditHandler.Register(mux, admin)
	s.secretsHandler.Register(mux, admin)
	s.artworkHandler.Register(mux, s.authHandler.RequireAuth, s.authHandler.RequireAdmin)
	// Its two /v1/agent/library/* routes authenticate by node_secret, not a bearer.
	s.libraryHandler.Register(mux, admin)
	s.imagesHandler.Register(mux, admin)

	// Not behind `admin`: /v1/agent/jobs/* authenticates by node_secret.
	s.jobsAgentHandler.Register(mux)

	// Registered unconditionally; the auth split is inside Register. status + claim
	// are unauthenticated because they must work before any admin, and so any bearer
	// token, exists; claim has its own per-boot-token gate and self-disables with 409.
	// POST /v1/setup/complete takes the admin gate.
	s.setupHandler.Register(mux, admin)

	// Auth split inside Register: GET /v1/tls/certificate.pem is unauthenticated
	// because a client that does not yet trust the cert often cannot log in to fetch
	// it, and it discloses only the public half. access-check takes the admin gate.
	s.accessHandler.Register(mux, admin)

	s.jobsHandler.Register(mux, admin)

	// QUASAR_WEB_ROOT. Non-API paths fall through to index.html for client-side
	// routing; in dev the Vite proxy does this instead (vite.config.ts).
	if s.cfg.WebRoot != "" {
		s.log.Info("serving SPA", "root", s.cfg.WebRoot)
		mux.Handle("/", httpx.SPAHandler(s.cfg.WebRoot, s.cfg.PlayDocument, httpx.ConnectSrc(s.cfg.PublicBaseURL)))
		pins := s.enrollPins
		if pins == nil {
			static := s.cfg.EnrollPins.Or(s.cfg.EnrollFallback)
			pins = func(context.Context) enrollscript.Pins { return static }
		}
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		if p := pins(ctx); p.SeedImage == "" || p.AgentImage == "" {
			s.log.Warn("Add host has no images to install: the installed release names none, this machine's " +
				"recovery actor reports none it runs, and QUASAR_ENROLL_SEED_IMAGE / QUASAR_ENROLL_AGENT_IMAGE are unset")
		}
		cancel()
		mux.Handle("/enroll-host.sh", enrollscript.HandlerFrom(s.cfg.WebRoot, pins, s.log))
	}
}

// installedEnrollPins answers Add host's images per request, field by field: the
// operator's QUASAR_ENROLL_* override, else the installed release's recovery-actor and
// node-agent images, else the ones this control plane's own machine runs (#385: a
// developer apply is no release), else the install-time QUASAR_ENROLL_FALLBACK_* images.
// Read per request because detection or an apply can change the answer after boot.
// commit is this build's (nil when unstamped: no release can be installed); own is nil
// with no recovery actor.
func installedEnrollPins(configured, fallback enrollscript.Pins, store *platform.Store, commit *string, own platform.OwnMachineSource, log *slog.Logger) enrollscript.PinSource {
	return func(ctx context.Context) enrollscript.Pins {
		if configured.SeedImage != "" && configured.AgentImage != "" {
			return configured
		}
		release := enrollscript.Pins{}
		if commit != nil && store != nil {
			seed, agent, ok, err := store.InstalledEnrollImages(ctx, *commit)
			if err != nil {
				log.Warn("Add host: could not read the installed release's images", "err", err)
			}
			if ok {
				release = enrollscript.Pins{SeedImage: seed, AgentImage: agent}
			}
		}
		return configured.Or(release).Or(runningEnrollPins(ctx, own)).Or(fallback)
	}
}

// runningEnrollPins is empty per field when the actor did not answer or named no
// image Add host may serve.
func runningEnrollPins(ctx context.Context, own platform.OwnMachineSource) enrollscript.Pins {
	if own == nil {
		return enrollscript.Pins{}
	}
	m, ok := own.Read(ctx)
	if !ok {
		return enrollscript.Pins{}
	}
	var out enrollscript.Pins
	if enrollscript.ValidImage(m.Running.RecoveryActor) {
		out.SeedImage = m.Running.RecoveryActor
	}
	if enrollscript.ValidImage(m.Running.NodeAgent) {
		out.AgentImage = m.Running.NodeAgent
	}
	return out
}

// ownMachineSource never returns a typed nil.
func ownMachineSource(reader *platform.OwnMachineReader) platform.OwnMachineSource {
	if reader == nil {
		return nil
	}
	return reader
}

// Stop cancels the background goroutines and the coordinator's lifecycle context.
func (s *Services) Stop() {
	s.janitorStop()
	// Wait for an in-flight job to record its outcome; abandoning it leaves a
	// `running` row the claim reaper only aborts an hour later.
	if s.jobsDispatcher != nil {
		s.jobsDispatcher.Wait()
	}
	// In-flight applies are cancelled, not failed: their rows stay open and the
	// next boot's Adopt resumes them.
	if s.fleetRunner != nil {
		s.fleetRunner.Close()
	}
	if s.selfDeveloper != nil {
		s.selfDeveloper.Close()
	}
	if s.applyRunner != nil {
		s.applyRunner.Close()
	}
	s.coordinator.Close()
}

// machineShape is this control plane's own machine shape, as served in the
// platform identity: only what the recipe configured (null otherwise, per
// control-api.md "The control plane's own machine").
func machineShape(cfg *config.Config) platform.MachineShape {
	return platform.MachineShape{Role: cfg.MachineRole, NodeName: cfg.MachineNodeName}
}

// applyMachineShape is the shape every apply decides the combined host by: its
// recovery actor moves only with the control plane. Fails closed: it also takes
// the local enrollment token's node name as a combined host's, so a control
// plane given that token without the shape variables still leaves it out.
func applyMachineShape(cfg *config.Config) platform.MachineShape {
	if cfg.MachineRole == "" && cfg.LocalEnrollmentNodeName != "" {
		return platform.MachineShape{Role: platform.MachineRoleCombined, NodeName: cfg.LocalEnrollmentNodeName}
	}
	return machineShape(cfg)
}

// ownMachineGuard is the own-machine decision Forget and Remove host share
// (#1288, #1395). It adds one case to the shape's own fail-closed rule: an
// install with a recovery actor on its own machine (a control socket) but no
// machine shape to name that machine. The actor proves an agent may be on this
// machine — the recipe writes both, so this is an older or a hand-edited
// configuration — and nothing says which host it is, so no host can be told
// apart from it. Refusing them all beats dropping the row of the control plane's
// own machine, and the operator corrects it by re-creating the control plane
// with a platform update from Fleet ▸ Releases, then retries.
func ownMachineGuard(cfg *config.Config) func(nodeName string) bool {
	shape := applyMachineShape(cfg)
	if cfg.RecoveryControlSocket != "" && shape.Role == "" {
		return func(string) bool { return true }
	}
	return shape.RefusesHostRemoval
}

// detectIntervalEnv is platform.release_detect's EnvOverride (docs/configuration.md).
const detectIntervalEnv = "QUASAR_PLATFORM_RELEASE_DETECT_INTERVAL"

// releaseDetectDefinition is platform.release_detect without its Run. Its period is
// release_check, daily on preview and weekly otherwise (amendment 48), unless the
// env override parses; the window stays the Jobs tab's and opens every day on daily.
func releaseDetectDefinition(period func(context.Context) (time.Duration, error), getenv func(string) string, log *slog.Logger) jobs.Definition {
	if raw := strings.TrimSpace(getenv(detectIntervalEnv)); raw != "" {
		if _, byEnv, _ := jobs.EffectiveInterval(jobs.Job{}, detectIntervalEnv, getenv); !byEnv {
			log.Warn("platform release detection: ignoring a malformed "+detectIntervalEnv+"; the period follows release_check",
				"value", raw)
		}
	}
	return jobs.Definition{
		ID:          platform.DetectJobID,
		Name:        "Platform release detection",
		Description: "Reads the configured repository's releases and records new platform releases and their manifests.",
		Plane:       jobs.PlaneControl,
		Scope:       jobs.ScopeInstance,
		Managed:     true,
		Default: jobs.Schedule{
			Kind:         jobs.KindInterval,
			IntervalSecs: 7 * 24 * 3600,
			WindowStart:  ptrTimeOfDay(jobs.MustTimeOfDay("02:00")),
			WindowEnd:    ptrTimeOfDay(jobs.MustTimeOfDay("03:00")),
			WindowDays:   []int{int(time.Monday)},
			Timezone:     "UTC",
		},
		EnvOverride: detectIntervalEnv,
		IntervalSource: func(ctx context.Context) (time.Duration, bool, error) {
			if d, byEnv, _ := jobs.EffectiveInterval(jobs.Job{}, detectIntervalEnv, getenv); byEnv {
				return d, true, nil
			}
			d, err := period(ctx)
			return d, false, err
		},
		IntervalOwner:      "instance_settings.release_check",
		IntervalOwnerHint:  "Fleet, Releases",
		DailyOpensEveryDay: true,
	}
}
