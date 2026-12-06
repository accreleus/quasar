package agentws

import (
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/ratelimit"
)

func TestServeHTTPCapsPreAuthSocketsPerSource(t *testing.T) {
	for _, tc := range []struct {
		name, reservedKey, first, sameSource, otherSource string
	}{
		{"IPv6 prefix", "2001:db8:1:2::/64", "[2001:db8:1:2::1]:5000", "[2001:db8:1:2::2]:5001", "[2001:db8:1:3::1]:5000"},
		{"IPv4 address", "192.0.2.1", "192.0.2.1:5000", "192.0.2.1:5001", "192.0.2.2:5000"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			h := &Handler{failures: ratelimit.NewFailureLimiter(enrollmentFailureLimit, time.Minute, 16)}
			for i := 0; i < enrollmentMaxInFlightIP; i++ {
				if !h.failures.Reserve(tc.reservedKey, enrollmentMaxInFlightIP, enrollmentMaxInFlight) {
					t.Fatalf("reserve %d refused early", i)
				}
			}
			for _, request := range []struct {
				addr string
				want int
			}{
				{tc.first, http.StatusTooManyRequests},
				{tc.sameSource, http.StatusTooManyRequests},
				{tc.otherSource, http.StatusBadRequest}, // reached the WebSocket upgrade
			} {
				r := httptest.NewRequest(http.MethodGet, "/agent/ws", nil)
				r.RemoteAddr = request.addr
				w := httptest.NewRecorder()
				h.ServeHTTP(w, r)
				if w.Code != request.want {
					t.Errorf("status for %s = %d, want %d", request.addr, w.Code, request.want)
				}
			}
		})
	}
}
