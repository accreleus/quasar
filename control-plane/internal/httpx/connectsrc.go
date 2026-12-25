package httpx

import (
	"context"
	"net"
	"net/http"
	"net/url"
	"regexp"
	"slices"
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
// client signals on, and the fleet's media endpoints (mediaURLs, read per document so a
// new host or public URL needs only a reload). A page already open keeps its policy; a
// WebTransport endpoint it does not list falls back to WebRTC.
//
// The signaling origin is listed even when it is the page's own host: 'self' covers
// wss: only through CSP3 §6.7.2.8 step 4, which older Safari lacks (WebKit bug 235873).
//
// shortcut: one source per distinct endpoint origin, fine up to a proxy's response
// header limit (nginx: 4 KB, about 100 hosts); past that put hosts behind shared names.
func ConnectSrc(publicBaseURL string, mediaURLs func(context.Context) []string) func(*http.Request) string {
	return func(r *http.Request) string {
		sources := []string{"'self'"}
		add := func(source string) {
			if source != "" && !slices.Contains(sources, source) {
				sources = append(sources, source)
			}
		}
		add(cspSource(SignalingOrigin(r, publicBaseURL)))
		for _, u := range mediaURLs(r.Context()) {
			add(mediaSource(u))
		}
		return strings.Join(sources, " ")
	}
}

// cspHost is CSP3's host-part without wildcards. Request headers reach it, and url.Parse
// lets ; and , through in a host, so nothing else may enter the policy.
var cspHost = regexp.MustCompile(`^[a-z0-9-]+(\.[a-z0-9-]+)*$`)

// cspSource is rawURL's origin as a host-source, or "" when CSP cannot express it.
func cspSource(rawURL string) string {
	u, err := url.Parse(rawURL)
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

// mediaSource also covers an IPv6 literal, which the host-source grammar has no form for:
// it allows any host on that one port rather than breaking an IPv6-only host.
func mediaSource(rawURL string) string {
	u, err := url.Parse(rawURL)
	if err != nil || u.Scheme != "https" {
		return ""
	}
	if strings.Contains(u.Hostname(), ":") && net.ParseIP(u.Hostname()) != nil {
		port := u.Port()
		if port == "" {
			port = "443"
		}
		return "https://*:" + port
	}
	return cspSource(rawURL)
}
