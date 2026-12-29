package auth

import (
	"bytes"
	"context"
	"encoding/json"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/jackc/pgx/v5/pgxpool"
)

// TestWriteClientTooOldBody pins the 426 body shape shared by the login gate
// (P9-08) and the bearer gate (#380). control-api.md promises the two are
// byte-identical, so both go through this one writer.
func TestWriteClientTooOldBody(t *testing.T) {
	t.Run("with latest advisory", func(t *testing.T) {
		h := &Handler{minClientVersion: "1.0.0", latestClientVersion: "1.3.0"}
		rr := httptest.NewRecorder()
		h.writeClientTooOld(rr)

		if rr.Code != http.StatusUpgradeRequired {
			t.Fatalf("status = %d, want 426", rr.Code)
		}
		var body map[string]any
		if err := json.Unmarshal(rr.Body.Bytes(), &body); err != nil {
			t.Fatalf("decode body: %v", err)
		}
		errObj, _ := body["error"].(map[string]any)
		if errObj["code"] != "client_too_old" {
			t.Errorf("error.code = %v, want client_too_old", errObj["code"])
		}
		if body["min_client_version"] != "1.0.0" {
			t.Errorf("min_client_version = %v, want 1.0.0", body["min_client_version"])
		}
		if body["latest_client_version"] != "1.3.0" {
			t.Errorf("latest_client_version = %v, want 1.3.0", body["latest_client_version"])
		}
	})

	t.Run("latest omitted when unconfigured", func(t *testing.T) {
		h := &Handler{minClientVersion: "1.0.0"}
		rr := httptest.NewRecorder()
		h.writeClientTooOld(rr)

		var body map[string]any
		if err := json.Unmarshal(rr.Body.Bytes(), &body); err != nil {
			t.Fatalf("decode body: %v", err)
		}
		if _, ok := body["latest_client_version"]; ok {
			t.Error("latest_client_version present with no advisory configured")
		}
	})
}

// These are pure middleware unit tests (no database): RequireAdmin reads the
// user RequireAuth injected into the request context and gates on role. They
// run even without TEST_DATABASE_URL.

func TestRequireAdminAllowsAdmin(t *testing.T) {
	h := &Handler{}
	called := false
	next := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		called = true
		w.WriteHeader(http.StatusOK)
	})

	req := httptest.NewRequest(http.MethodPost, "/v1/apps", nil)
	req = req.WithContext(context.WithValue(req.Context(), userCtxKey, User{ID: "u1", Role: RoleAdmin}))
	rr := httptest.NewRecorder()

	h.RequireAdmin(next).ServeHTTP(rr, req)

	if rr.Code != http.StatusOK || !called {
		t.Fatalf("admin token: want 200 with next called, got %d (called=%v)", rr.Code, called)
	}
}

func TestRequireAdminDeniesNonAdmin(t *testing.T) {
	h := &Handler{}
	next := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		t.Fatal("next must not be reached for a non-admin token")
	})

	req := httptest.NewRequest(http.MethodPost, "/v1/apps", nil)
	req = req.WithContext(context.WithValue(req.Context(), userCtxKey, User{ID: "u1", Role: RoleUser}))
	rr := httptest.NewRecorder()

	h.RequireAdmin(next).ServeHTTP(rr, req)

	if rr.Code != http.StatusForbidden {
		t.Fatalf("non-admin token: want 403, got %d", rr.Code)
	}
}

func TestRequireAdminWithoutUserIs401(t *testing.T) {
	h := &Handler{}
	next := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		t.Fatal("next must not be reached without an authenticated user")
	})

	// No user in context (RequireAuth not run / failed): defensive 401.
	req := httptest.NewRequest(http.MethodPost, "/v1/apps", nil)
	rr := httptest.NewRecorder()

	h.RequireAdmin(next).ServeHTTP(rr, req)

	if rr.Code != http.StatusUnauthorized {
		t.Fatalf("missing user: want 401, got %d", rr.Code)
	}
}

// TestRequireAuthStoreErrorReturns503 proves that a non-ErrUserNotFound error
// from store.authenticate yields 503 with Retry-After rather than 401 (which
// would sign out every active client during a brief database fault). Runs
// without TEST_DATABASE_URL by closing a lazy pgxpool so QueryRow fails
// immediately with "closed pool".
func TestRequireAuthStoreErrorReturns503(t *testing.T) {
	pool, err := pgxpool.New(context.Background(), "postgres://127.0.0.1:1/unused")
	if err != nil {
		t.Fatalf("pgxpool.New: %v", err)
	}
	pool.Close()

	var logged bytes.Buffer
	h := NewHandler(&Service{store: &store{pool: pool}}).
		WithLogger(slog.New(slog.NewTextHandler(&logged, nil)))

	next := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		t.Fatal("next must not be called when token verification fails")
	})

	const rawToken = "secret-bearer-token-must-not-be-logged"
	req := httptest.NewRequest(http.MethodGet, "/v1/me", nil)
	req.Header.Set("Authorization", "Bearer "+rawToken)
	rr := httptest.NewRecorder()

	h.RequireAuth(next).ServeHTTP(rr, req)

	if rr.Code != http.StatusServiceUnavailable {
		t.Fatalf("store error: want 503, got %d (%s)", rr.Code, rr.Body.String())
	}
	if ra := rr.Header().Get("Retry-After"); ra != authUnavailableRetryAfterSeconds {
		t.Fatalf("Retry-After = %q, want %q", ra, authUnavailableRetryAfterSeconds)
	}
	var body map[string]any
	if err := json.Unmarshal(rr.Body.Bytes(), &body); err != nil {
		t.Fatalf("decode body: %v", err)
	}
	if errCode(body) != "internal" {
		t.Fatalf("error.code = %q, want internal (%v)", errCode(body), body)
	}
	logOut := logged.String()
	if !strings.Contains(logOut, "token verification failed") {
		t.Errorf("expected warning log for failed token verification, got %q", logOut)
	}
	if strings.Contains(logOut, rawToken) || strings.Contains(logOut, hashToken(rawToken)) {
		t.Errorf("token material leaked into log: %q", logOut)
	}
}
