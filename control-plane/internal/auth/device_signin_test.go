package auth

import (
	"net"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
)

func TestVerificationBase(t *testing.T) {
	_, proxy, _ := net.ParseCIDR("10.0.0.0/8")
	h := NewHandler(nil).WithTrustedProxies([]*net.IPNet{proxy})
	r := httptest.NewRequest(http.MethodPost, "/", nil)
	r.Host = "lan.local:8443"
	r.Header.Set("X-Forwarded-Host", "public.example, inner")
	r.RemoteAddr = "192.0.2.1:1234" // not a named proxy: the forwarded host is ignored
	if got := h.verificationBase(r); got != "https://lan.local:8443" {
		t.Fatalf("direct: %s", got)
	}
	r.RemoteAddr = "10.1.2.3:1234"
	if got := h.verificationBase(r); got != "https://public.example" {
		t.Fatalf("trusted proxy: %s", got)
	}
	h.WithPublicBaseURL("https://quasar.example.com/")
	if got := h.verificationBase(r); got != "https://quasar.example.com" {
		t.Fatalf("PUBLIC_BASE_URL: %s", got)
	}
}

func TestUserCodes(t *testing.T) {
	for range 200 {
		uc, err := newUserCode()
		if err != nil || len(uc) != 8 || strings.Trim(uc, userCodeAlphabet) != "" {
			t.Fatalf("newUserCode = %q, %v", uc, err)
		}
		if got, ok := normaliseUserCode(" " + strings.ToLower(hyphenate(uc)) + "\t"); !ok || got != uc {
			t.Fatalf("normalise(%q) = %q, %v", uc, got, ok)
		}
	}
	for _, bad := range []string{"", "BCDFGHJ", "BCDFGHJKB", "BCDF-GHJ0", "AEIOUBCD", "BCDF_GHJK", strings.Repeat(" ", 25) + "BCDFGHJK"} {
		if _, ok := normaliseUserCode(bad); ok {
			t.Fatalf("normalise(%q) accepted", bad)
		}
	}
}
