package devices

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/auth"
)

// A token minted by a device sign-in dies with its device, through the real
// DELETE /v1/me/devices/{id} (control-api.md §Device sign-in, "Revocation").
func TestDeviceSignInTokenDiesWithItsDevice(t *testing.T) {
	pool := testDB(t)
	authSvc, err := auth.NewService(pool, auth.DefaultParams(), time.Hour)
	if err != nil {
		t.Fatalf("auth service: %v", err)
	}
	mux := http.NewServeMux()
	authHandler := auth.NewHandler(authSvc)
	authHandler.Register(mux)
	NewHandler(NewStore(pool), func(context.Context, string, string) error { return nil }).Register(mux, authHandler.RequireAuth)
	srv := httptest.NewTLSServer(mux)
	t.Cleanup(srv.Close)

	mustRegister(t, authSvc, "tvowner@x.io", "tvowner", "quasar-fixture-pw-10")
	tok := loginHTTP(t, srv.URL, "tvowner@x.io", "quasar-fixture-pw-10", "phone")

	decode := func(resp *http.Response, want int) map[string]any {
		t.Helper()
		defer resp.Body.Close()
		var out map[string]any
		_ = json.NewDecoder(resp.Body).Decode(&out)
		if resp.StatusCode != want {
			t.Fatalf("%s: got %d want %d (%v)", resp.Request.URL.Path, resp.StatusCode, want, out)
		}
		return out
	}
	start := decode(doRequest(t, http.MethodPost, srv.URL+"/v1/auth/device/start", "",
		map[string]any{"device_key": "tv", "device_name": "Lounge TV", "platform": "tvos"}), 200)
	decode(doRequest(t, http.MethodPost, srv.URL+"/v1/auth/device/approve", tok,
		map[string]any{"user_code": start["user_code"]}), 204)
	issued := decode(doRequest(t, http.MethodPost, srv.URL+"/v1/auth/device/token", "",
		map[string]any{"device_code": start["device_code"]}), 200)
	devTok := issued["access_token"].(string)
	decode(doRequest(t, http.MethodGet, srv.URL+"/v1/me", devTok, nil), 200)

	var tvID string
	for _, d := range listDevices(t, srv.URL, tok) {
		if d.DeviceKey == "tv" {
			tvID = d.ID
		}
	}
	if tvID == "" {
		t.Fatal("the signed-in device is not in GET /v1/me/devices")
	}
	decode(doRequest(t, http.MethodDelete, srv.URL+"/v1/me/devices/"+tvID, tok, nil), 204)
	decode(doRequest(t, http.MethodGet, srv.URL+"/v1/me", devTok, nil), 401)
}
