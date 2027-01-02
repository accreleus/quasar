package httpx

import (
	"mime"
	"net/http"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"time"
)

const (
	cacheImmutable = "public, max-age=31536000, immutable"
	// index.html must revalidate every load, or a new deploy's asset hashes need
	// a hard refresh to appear.
	cacheNoCache = "no-cache"
)

// SPAHandler serves the built React SPA from webRoot.
//
// An /assets/* miss must 404, never fall through to the SPA HTML: that
// MIME-blocks the module script and yields a blank page with no console error.
//
// A web root that also holds play.html gets a second document (#1766): /play and
// /play/* serve it and its files live under <webRoot>/play/ (hashed ones in
// play/assets/). play=false answers /play with the app instead. Without play.html
// none of the /play routing applies.
//
// When compress is true, any static file (SPA assets and /play assets alike)
// may have precompressed .br/.gz siblings; prepareStatic serves them when the
// client accepts the encoding and the request is not a bandwidth probe. When
// compress is false, only the uncompressed original is served.
//
// connectSrc gives a document's connect-src value (ConnectSrc). Its other files keep
// 'self': hashed ones are cached for a year, and so is the policy a worker script carries.
func SPAHandler(webRoot string, play bool, compress bool, connectSrc func(*http.Request) string) http.Handler {
	fs := http.FileServer(http.Dir(webRoot))
	index := filepath.Join(webRoot, "index.html")
	playIndex := filepath.Join(webRoot, "play.html")
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		cleanPath := filepath.Clean("/" + r.URL.Path)

		// Unmatched /v1/* must 404, never fall through to the SPA: ServeMux routes
		// every unregistered /v1 path to this catch-all, so index.html would answer
		// 200 + HTML and make a missing route look like a successful call.
		if strings.HasPrefix(cleanPath, "/v1/") {
			WriteError(w, http.StatusNotFound, CodeNotFound, "not found")
			return
		}

		hasPlay := isRegularFile(playIndex)
		candidate := filepath.Join(webRoot, cleanPath)
		serveStatic := func() {
			if prepareStatic(w, r, candidate, compress) {
				return
			}
			fs.ServeHTTP(w, r)
		}

		// The signaling origin in a document's policy comes from these headers. X-Forwarded-For
		// is left out: only its presence counts, and naming it would split a cache per client.
		documentHeaders := func(setPolicy func(http.Header, string)) {
			w.Header().Add("Vary", "X-Forwarded-Host, X-Forwarded-Proto")
			setPolicy(w.Header(), connectSrc(r))
		}

		if hasPlay && (cleanPath == "/play" || cleanPath == "/play.html" || strings.HasPrefix(cleanPath, "/play/")) {
			isAsset := strings.HasPrefix(cleanPath, "/play/assets/")
			isFile := cleanPath != "/play.html" && isRegularFile(candidate)
			if isAsset && (!play || !isFile) {
				http.NotFound(w, r)
				return
			}
			if !play {
				documentHeaders(setAppPolicy)
				serveDocument(w, r, index)
				return
			}
			if !isFile {
				documentHeaders(setPlayHeaders)
				serveDocument(w, r, playIndex)
				return
			}
			setPlayHeaders(w.Header(), "'self'")
			if isAsset {
				w.Header().Set("Cache-Control", cacheImmutable)
			} else {
				w.Header().Set("Cache-Control", cacheNoCache)
			}
			// Not fs: it would redirect a play/index.html to its directory.
			if !prepareStatic(w, r, candidate, compress) {
				serveFile(w, r, candidate)
			}
			return
		}

		if strings.HasPrefix(cleanPath, "/assets/") {
			if _, err := os.Stat(candidate); err != nil {
				http.NotFound(w, r)
				return
			}
			w.Header().Set("Cache-Control", cacheImmutable)
			serveStatic()
			return
		}

		if fi, err := os.Stat(candidate); err != nil || fi.IsDir() {
			w.Header().Set("Cache-Control", cacheNoCache)
			documentHeaders(setAppPolicy)
			http.ServeFile(w, r, index)
			return
		}
		serveStatic()
	})
}

func isRegularFile(name string) bool {
	fi, err := os.Stat(name)
	return err == nil && fi.Mode().IsRegular()
}

// serveDocument serves the HTML answering a /play path. The zero modtime is
// deliberate: with Last-Modified, a browser holding one document could get a 304
// for the other after the off switch flips, and keep the wrong one.
func serveDocument(w http.ResponseWriter, r *http.Request, name string) {
	f, err := os.Open(name)
	if err != nil {
		http.NotFound(w, r)
		return
	}
	defer f.Close()
	w.Header().Set("Cache-Control", cacheNoCache)
	http.ServeContent(w, r, "document.html", time.Time{}, f)
}

func serveFile(w http.ResponseWriter, r *http.Request, name string) {
	f, err := os.Open(name)
	if err != nil {
		http.NotFound(w, r)
		return
	}
	defer f.Close()
	fi, err := f.Stat()
	if err != nil {
		http.NotFound(w, r)
		return
	}
	http.ServeContent(w, r, filepath.Base(name), fi.ModTime(), f)
}

// prepareStatic gives a static file's download time to finish and, when
// compress is true and the client accepts it, serves a precompressed sibling.
// false: the caller serves the file as it is.
func prepareStatic(w http.ResponseWriter, r *http.Request, name string, compress bool) bool {
	fi, err := os.Stat(name)
	if err != nil || !fi.Mode().IsRegular() {
		return false
	}
	if compress {
		h := w.Header()
		if !slices.Contains(h.Values("Vary"), "Accept-Encoding") {
			h.Add("Vary", "Accept-Encoding")
		}
		// The bandwidth probe must stay identity: see isBandwidthProbe.
		if !isBandwidthProbe(r) {
			for _, enc := range [...]struct{ name, ext string }{{"br", ".br"}, {"gzip", ".gz"}} {
				sib, err := os.Stat(name + enc.ext)
				if !acceptsEncoding(r, enc.name) || err != nil || !sib.Mode().IsRegular() {
					continue
				}
				// From the original name, or ServeContent sniffs the compressed bytes.
				ct := mime.TypeByExtension(filepath.Ext(name))
				if ct == "" {
					ct = "application/octet-stream"
				}
				h.Set("Content-Type", ct)
				h.Set("Content-Encoding", enc.name)
				// ServeContent omits the length once Content-Encoding is set, and a
				// range would be over the encoded bytes: always send the whole file.
				h.Set("Content-Length", strconv.FormatInt(sib.Size(), 10))
				r.Header.Del("Range")
				extendWriteDeadline(w, sib.Size())
				serveFile(w, r, name+enc.ext)
				return true
			}
		}
	}
	extendWriteDeadline(w, fi.Size())
	return false
}
