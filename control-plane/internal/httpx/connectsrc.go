package httpx

import (
	"net/http"
	"net/url"
	"regexp"
	"strings"
)

// SignalingOrigin derives the ws/wss origin the client signals on from the request,
// per signaling.md's "derive from origin" rule.
//
// A secure page must receive wss:// or the browser blocks it as mixed content -
// true for the native TLS listener (r.TLS, #376) and behind a TLS-terminating
// proxy, which reaches us over plain HTTP with X-Forwarded-Proto: https.
//
// A proxy that rewrites Host to its upstream (the nginx default) would make us hand
// the browser our own private listener, so a PROXIED request resolves the host
// most-authoritative-first: PUBLIC_BASE_URL, the only source a client cannot
// influence; then X-Forwarded-Host, which is client-settable and therefore used
// only in the answer to that same caller.
//
// A request with no X-Forwarded-* header is not proxied and keeps r.Host, so a
// PUBLIC_BASE_URL set for invite links cannot break direct LAN access.
func SignalingOrigin(r *http.Request, publicBaseURL string) string {
	scheme := "ws"
	if r.TLS != nil || strings.EqualFold(r.Header.Get("X-Forwarded-Proto"), "https") {
		scheme = "wss"
	}
	xfHost := r.Header.Get("X-Forwarded-Host")
	if xfHost == "" && r.Header.Get("X-Forwarded-Proto") == "" && r.Header.Get("X-Forwarded-For") == "" {
		return scheme + "://" + r.Host // not proxied
	}
	if u, err := url.Parse(publicBaseURL); err == nil && u.Host != "" {
		switch u.Scheme {
		case "https":
			return "wss://" + u.Host
		case "http":
			return "ws://" + u.Host
		}
	}
	// A comma list means a chain of proxies; the left-most is the client's.
	xfHost, _, _ = strings.Cut(xfHost, ",")
	if xfHost = strings.TrimSpace(xfHost); xfHost != "" {
		return scheme + "://" + xfHost
	}
	return scheme + "://" + r.Host
}

// ConnectSrc returns the connect-src value for a document: 'self', the origin this
// client signals on, and https: for WebTransport, which dials a host's own origin.
//
// Never list the hosts' origins here: every document request is anonymous, so the list
// would tell anyone who can load the sign-in page where the fleet is.
// Guarded by TestDocumentPolicyNamesNoHost.
//
// The signaling origin is listed even when it is the page's own host: 'self' covers
// wss: only through CSP3 §6.7.2.8 step 4, which older Safari lacks (WebKit bug 235873).
func ConnectSrc(publicBaseURL string) func(*http.Request) string {
	return func(r *http.Request) string {
		if signaling := cspSource(SignalingOrigin(r, publicBaseURL)); signaling != "" {
			return "'self' " + signaling + " https:"
		}
		return "'self' https:"
	}
}

// cspHost is CSP3's host-part without wildcards. Request headers reach it, and url.Parse
// lets ; and , through in a host, so nothing else may enter the policy.
var cspHost = regexp.MustCompile(`^[a-z0-9-]+(\.[a-z0-9-]+)*$`)

// cspSource is origin as a host-source, or "" when CSP cannot express its host (an IPv6
// address, an underscore, a non-ASCII name). 'self' still covers the page's own host.
func cspSource(origin string) string {
	u, err := url.Parse(origin)
	if err != nil {
		return ""
	}
	host := strings.ToLower(u.Hostname())
	if !cspHost.MatchString(host) {
		return ""
	}
	if port := u.Port(); port != "" {
		host += ":" + port
	}
	return u.Scheme + "://" + host
}
