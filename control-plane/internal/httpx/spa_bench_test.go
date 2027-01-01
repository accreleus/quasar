package httpx_test

import (
	"bytes"
	"compress/gzip"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"testing"

	"github.com/accreleus/quasar/control-plane/internal/httpx"
)

// buildBenchAssetRoot writes a realistic ~400 KB compressible JS bundle and its
// precompressed .br and .gz siblings into a web root WITHOUT play.html, matching
// an ordinary SPA-only web root. The .br payload is realistic compressed-size
// bytes (SPAHandler streams the sibling verbatim without decompressing it).
func buildBenchAssetRoot(b *testing.B) (string, int, int, int) {
	b.Helper()
	root := b.TempDir()
	assets := filepath.Join(root, "assets")
	if err := os.MkdirAll(assets, 0o755); err != nil {
		b.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, "index.html"), []byte("<!doctype html><html/>"), 0o644); err != nil {
		b.Fatal(err)
	}

	// ~400 KB of realistic JS-like text with varied identifiers so gzip produces
	// ~120 KB (matching the real ~397 KB -> ~126 KB SPA entry bundle).
	var raw bytes.Buffer
	var x uint64 = 0x9e3779b97f4a7c15
	const alphabet = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_"
	tok := func(n int) {
		for i := 0; i < n; i++ {
			x ^= x << 13
			x ^= x >> 7
			x ^= x << 17
			raw.WriteByte(alphabet[x%uint64(len(alphabet))])
		}
	}
	for raw.Len() < 400*1024 {
		raw.WriteString("export function ")
		tok(10)
		raw.WriteString("(a,b){const c=a.")
		tok(8)
		raw.WriteString("+b.")
		tok(8)
		raw.WriteString(";return{id:\"")
		tok(12)
		raw.WriteString("\",v:c?a.")
		tok(6)
		raw.WriteString(":b.")
		tok(6)
		raw.WriteString("};}\n")
	}
	rawBytes := raw.Bytes()

	var gzBuf bytes.Buffer
	gzw, err := gzip.NewWriterLevel(&gzBuf, gzip.DefaultCompression)
	if err != nil {
		b.Fatal(err)
	}
	if _, err := gzw.Write(rawBytes); err != nil {
		b.Fatal(err)
	}
	if err := gzw.Close(); err != nil {
		b.Fatal(err)
	}
	gzBytes := gzBuf.Bytes()
	// Brotli-11 on the real SPA entry is ~14.6% smaller than gzip-6.
	brBytes := make([]byte, len(gzBytes)*85/100)
	copy(brBytes, gzBytes[:len(brBytes)])

	base := filepath.Join(assets, "index-bench.js")
	if err := os.WriteFile(base, rawBytes, 0o644); err != nil {
		b.Fatal(err)
	}
	if err := os.WriteFile(base+".gz", gzBytes, 0o644); err != nil {
		b.Fatal(err)
	}
	if err := os.WriteFile(base+".br", brBytes, 0o644); err != nil {
		b.Fatal(err)
	}
	return root, len(rawBytes), len(gzBytes), len(brBytes)
}

func benchmarkSPAHandlerAsset(b *testing.B, acceptEncoding string) {
	root, _, _, _ := buildBenchAssetRoot(b)
	h := httpx.Compress(httpx.SPAHandler(root, true, true, testConnectSrc))
	req := httptest.NewRequest(http.MethodGet, "/assets/index-bench.js", nil)
	req.Header.Set("Accept-Encoding", acceptEncoding)

	// Warm once and check status.
	warm := httptest.NewRecorder()
	h.ServeHTTP(warm, req.Clone(req.Context()))
	if warm.Code != http.StatusOK {
		b.Fatalf("warm status = %d", warm.Code)
	}
	wireBytes := float64(warm.Body.Len())
	enc := warm.Header().Get("Content-Encoding")

	b.ReportAllocs()
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		rr := httptest.NewRecorder()
		h.ServeHTTP(rr, req.Clone(req.Context()))
		if rr.Code != http.StatusOK {
			b.Fatalf("status = %d", rr.Code)
		}
	}
	b.StopTimer()
	b.ReportMetric(wireBytes, "wire-B/op")
	b.Logf("Accept-Encoding=%q -> Content-Encoding=%q wire=%d B", acceptEncoding, enc, int(wireBytes))
}

func BenchmarkSPAHandler_AssetServe_Brotli(b *testing.B) {
	benchmarkSPAHandlerAsset(b, "gzip, deflate, br")
}

func BenchmarkSPAHandler_AssetServe_GzipOnly(b *testing.B) {
	benchmarkSPAHandlerAsset(b, "gzip")
}
