package httpx

import (
	"net/http"
	"time"
)

// WriteTimeout is the response deadline budget for the application listeners.
const WriteTimeout = 10 * time.Second

// The slowest link a static download is waited for.
const minDownloadBytesPerSec = 64 << 10

// extendWriteDeadline replaces this response's WriteTimeout with one sized to the
// file, so a slow multi-megabyte download is not cut mid-body (#1766).
func extendWriteDeadline(w http.ResponseWriter, size int64) {
	d := WriteTimeout + time.Duration(size/minDownloadBytesPerSec)*time.Second
	// Only a test recorder cannot set it, and then there is no deadline to move.
	_ = http.NewResponseController(w).SetWriteDeadline(time.Now().Add(d))
}
