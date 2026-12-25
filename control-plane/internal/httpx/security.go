package httpx

import "net/http"

// The directives the app's policy and the /play policy share; only script and worker differ.
// form-action is spelled out because it does not fall back to default-src.
const (
	cspHead = "default-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'; object-src 'none'; img-src 'self' data: blob:; font-src 'self' data:; style-src 'self' 'unsafe-inline'; "
	cspTail = "; media-src 'self' blob:; connect-src "

	// The two hashes pin web/index.html's anti-FOUC inline scripts and MUST be recomputed
	// when either script's text changes, or the browser CSP-blocks it silently.
	// Guarded by TestCSPAllowsWebIndexInlineScripts.
	appScriptSrc = "script-src 'self' 'sha256-JyTIELzOXtUuYYDzvKo5xumSZoFM9u+g1oWa3B+7nGo=' 'sha256-EcGgvKpbPwFbv8Ad/fJ8ZDUJx//FEfHU+grt4Hmvxjs='"
)

func setAppPolicy(h http.Header, connectSrc string) {
	h.Set("Content-Security-Policy", cspHead+appScriptSrc+cspTail+connectSrc)
}

// setPlayHeaders replaces the app's policy on the /play document and its files
// only (#1766): wasm compilation, same-origin workers, and the cross-origin
// isolation SharedArrayBuffer needs. A worker takes its policy and its embedder
// policy from its own script response, so every file under /play/ carries them.
func setPlayHeaders(h http.Header, connectSrc string) {
	h.Set("Content-Security-Policy", cspHead+"script-src 'self' 'wasm-unsafe-eval'; worker-src 'self'"+cspTail+connectSrc)
	h.Set("Cross-Origin-Opener-Policy", "same-origin")
	h.Set("Cross-Origin-Embedder-Policy", "require-corp")
	h.Set("Cross-Origin-Resource-Policy", "same-origin")
}

// SecurityHeaders applies browser hardening to every API and SPA response.
// TLS/HSTS is terminated by the hardened reverse-proxy deployment profile.
func SecurityHeaders(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		h := w.Header()
		// Only a document connects anywhere but its own origin; SPAHandler widens
		// connect-src on those (ConnectSrc).
		setAppPolicy(h, "'self'")
		h.Set("X-Content-Type-Options", "nosniff")
		h.Set("X-Frame-Options", "DENY")
		h.Set("Referrer-Policy", "no-referrer")
		// microphone=(self), not (): an empty allowlist makes every getUserMedia
		// audio call reject NotAllowedError regardless of user consent.
		h.Set("Permissions-Policy", "camera=(), geolocation=(), microphone=(self), payment=(), usb=()")
		h.Set("Cross-Origin-Opener-Policy", "same-origin")
		next.ServeHTTP(w, r)
	})
}
