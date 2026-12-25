package librarydrive

import (
	"bytes"
	"encoding/json"
	"errors"
	"io"
	"log/slog"
	"net/http"
	"regexp"
	"slices"

	"github.com/accreleus/quasar/control-plane/internal/audit"
	"github.com/accreleus/quasar/control-plane/internal/auth"
	"github.com/accreleus/quasar/control-plane/internal/httpx"
)

var uuidRe = regexp.MustCompile(`^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$`)

// Supporter answers `supported`: the host's current connection advertised library_drives_v1
// and terminal_home_cleanup_v1. agentws.Registry is the implementation.
type Supporter interface {
	SupportsLibraryDrives(hostID string) bool
}

type Handler struct {
	store     *Store
	auditor   audit.Recorder
	supporter Supporter
}

// NewHandler: a nil supporter reads every drive as unsupported.
func NewHandler(store *Store, auditor audit.Recorder, supporter Supporter) *Handler {
	return &Handler{store: store, auditor: auditor, supporter: supporter}
}

// Register wires the admin routes. admin must compose RequireAuth → RequireAdmin.
func (h *Handler) Register(mux httpx.Router, admin func(http.Handler) http.Handler) {
	mux.Handle("GET /v1/admin/library-drives", admin(http.HandlerFunc(h.handleList)))
	mux.Handle("POST /v1/admin/library-drives", admin(http.HandlerFunc(h.handleCreate)))
	mux.Handle("PATCH /v1/admin/library-drives/{id}", admin(http.HandlerFunc(h.handlePatch)))
	mux.Handle("DELETE /v1/admin/library-drives/{id}", admin(http.HandlerFunc(h.handleDelete)))
	mux.Handle("POST /v1/admin/library-drives/{id}/release", admin(http.HandlerFunc(h.handleRelease)))
	mux.Handle("PUT /v1/admin/library-drives/{id}/assignments", admin(http.HandlerFunc(h.handleAssign)))
	mux.Handle("GET /v1/admin/library-drives/{id}/folders", admin(http.HandlerFunc(h.handleFolders)))
}

func (h *Handler) withSupport(d Drive) Drive {
	d.Supported = h.supporter != nil && h.supporter.SupportsLibraryDrives(d.HostID)
	return d
}

// decodeBody reads one JSON object with no unknown key, no null and nothing after it. No
// request schema of these routes allows a null, and Go would read one as an absent key.
func decodeBody(w http.ResponseWriter, r *http.Request, dst any) bool {
	raw, err := io.ReadAll(http.MaxBytesReader(w, r.Body, 1<<16))
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.DisallowUnknownFields()
	var loose any
	if err != nil || dec.Decode(dst) != nil || dec.Decode(&json.RawMessage{}) != io.EOF ||
		json.Unmarshal(raw, &loose) != nil || hasNull(loose) {
		httpx.WriteError(w, http.StatusBadRequest, httpx.CodeValidationFailed, "malformed body, unknown field or null")
		return false
	}
	return true
}

func hasNull(v any) bool {
	switch t := v.(type) {
	case nil:
		return true
	case map[string]any:
		for _, e := range t {
			if hasNull(e) {
				return true
			}
		}
	case []any:
		return slices.ContainsFunc(t, hasNull)
	}
	return false
}

func invalid(w http.ResponseWriter, message string) {
	httpx.WriteError(w, http.StatusBadRequest, httpx.CodeValidationFailed, message)
}

// actor and the drive id of a {id} route; a malformed id names no drive.
func (h *Handler) request(w http.ResponseWriter, r *http.Request, needID bool) (auth.User, string, bool) {
	user, ok := auth.UserFromContext(r.Context())
	if !ok {
		httpx.WriteError(w, http.StatusUnauthorized, httpx.CodeUnauthorized, "authentication required")
		return auth.User{}, "", false
	}
	id := r.PathValue("id")
	if needID && !uuidRe.MatchString(id) {
		httpx.WriteError(w, http.StatusNotFound, httpx.CodeNotFound, "no such library drive")
		return auth.User{}, "", false
	}
	return user, id, true
}

// writeError maps a store error; what names the thing a 404 did not find.
func writeError(w http.ResponseWriter, err error, what string) {
	var conflict ConflictError
	var bad InvalidError
	switch {
	case errors.Is(err, ErrNotFound):
		httpx.WriteError(w, http.StatusNotFound, httpx.CodeNotFound, what)
	case errors.As(err, &conflict):
		httpx.WriteErrorReason(w, http.StatusConflict, httpx.CodeConflict, conflict.Reason, conflict.Message)
	case errors.As(err, &bad):
		invalid(w, string(bad))
	default:
		slog.Error("library drive request failed", "err", err)
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "library drive request failed")
	}
}

func (h *Handler) handleList(w http.ResponseWriter, r *http.Request) {
	drives, retired, err := h.store.List(r.Context())
	if err != nil {
		writeError(w, err, "")
		return
	}
	for i := range drives {
		drives[i] = h.withSupport(drives[i])
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]any{"items": drives, "retired": retired})
}

func (h *Handler) handleCreate(w http.ResponseWriter, r *http.Request) {
	user, _, ok := h.request(w, r, false)
	if !ok {
		return
	}
	var req struct {
		Name          *string `json:"name"`
		AppID         *string `json:"app_id"`
		HostID        *string `json:"host_id"`
		HostPath      *string `json:"host_path"`
		ContainerPath *string `json:"container_path"`
		Enabled       *bool   `json:"enabled"`
	}
	if !decodeBody(w, r, &req) {
		return
	}
	if req.Name == nil || req.AppID == nil || req.HostID == nil || req.HostPath == nil || req.ContainerPath == nil {
		invalid(w, "name, app_id, host_id, host_path and container_path are required")
		return
	}
	if !uuidRe.MatchString(*req.AppID) || !uuidRe.MatchString(*req.HostID) {
		invalid(w, "app_id and host_id must be lowercase UUIDs")
		return
	}
	if err := ValidName(*req.Name); err != nil {
		invalid(w, err.Error())
		return
	}
	if err := ValidHostPath(*req.HostPath); err != nil {
		invalid(w, "host_path "+err.Error())
		return
	}
	if err := ValidContainerPath(*req.ContainerPath); err != nil {
		invalid(w, "container_path "+err.Error())
		return
	}
	in := Write{Name: *req.Name, AppID: *req.AppID, HostID: *req.HostID,
		HostPath: *req.HostPath, ContainerPath: *req.ContainerPath, Enabled: req.Enabled == nil || *req.Enabled}
	d, err := h.store.Create(r.Context(), in)
	if err != nil {
		writeError(w, err, "no such app or host")
		return
	}
	audit.TryRecord(r.Context(), h.auditor, user.ID, "library_drive.create", "library_drive", d.ID, map[string]any{
		"name": d.Name, "app_id": d.AppID, "host_id": d.HostID,
		"host_path": d.HostPath, "container_path": d.ContainerPath, "enabled": d.Enabled})
	httpx.WriteJSON(w, http.StatusCreated, h.withSupport(d))
}

func (h *Handler) handlePatch(w http.ResponseWriter, r *http.Request) {
	user, id, ok := h.request(w, r, true)
	if !ok {
		return
	}
	var req struct {
		Name    *string `json:"name"`
		Enabled *bool   `json:"enabled"`
	}
	if !decodeBody(w, r, &req) {
		return
	}
	if req.Name == nil && req.Enabled == nil {
		invalid(w, "at least one of name and enabled is required")
		return
	}
	if req.Name != nil {
		if err := ValidName(*req.Name); err != nil {
			invalid(w, err.Error())
			return
		}
	}
	d, details, err := h.store.Patch(r.Context(), id, req.Name, req.Enabled)
	if err != nil {
		writeError(w, err, "no such library drive")
		return
	}
	if details != nil {
		audit.TryRecord(r.Context(), h.auditor, user.ID, "library_drive.update", "library_drive", id, details)
	}
	httpx.WriteJSON(w, http.StatusOK, h.withSupport(d))
}

func (h *Handler) handleDelete(w http.ResponseWriter, r *http.Request) {
	user, id, ok := h.request(w, r, true)
	if !ok {
		return
	}
	details, err := h.store.Retire(r.Context(), id)
	if err != nil {
		writeError(w, err, "no such library drive")
		return
	}
	audit.TryRecord(r.Context(), h.auditor, user.ID, "library_drive.delete", "library_drive", id, details)
	w.WriteHeader(http.StatusNoContent)
}

func (h *Handler) handleRelease(w http.ResponseWriter, r *http.Request) {
	user, id, ok := h.request(w, r, true)
	if !ok {
		return
	}
	details, err := h.store.Release(r.Context(), id)
	if err != nil {
		writeError(w, err, "no such library drive")
		return
	}
	audit.TryRecord(r.Context(), h.auditor, user.ID, "library_drive.release", "library_drive", id, details)
	w.WriteHeader(http.StatusNoContent)
}

func (h *Handler) handleAssign(w http.ResponseWriter, r *http.Request) {
	user, id, ok := h.request(w, r, true)
	if !ok {
		return
	}
	var req struct {
		Subjects *[]struct {
			Type string  `json:"subject_type"`
			ID   *string `json:"subject_id"`
		} `json:"subjects"`
	}
	if !decodeBody(w, r, &req) {
		return
	}
	if req.Subjects == nil || len(*req.Subjects) > maxSubjects {
		invalid(w, "subjects must be a list of at most 500")
		return
	}
	seen := map[string]bool{}
	subjects := make([]Subject, 0, len(*req.Subjects))
	for _, item := range *req.Subjects {
		sub := Subject{Type: item.Type, ID: item.ID}
		shape := (item.Type == "all" && item.ID == nil) ||
			(item.Type == "user" && item.ID != nil && uuidRe.MatchString(*item.ID))
		if !shape || seen[subjectKey(sub)] {
			invalid(w, `each subject is {"subject_type":"all"} or {"subject_type":"user","subject_id":<uuid>}, each at most once`)
			return
		}
		seen[subjectKey(sub)] = true
		subjects = append(subjects, sub)
	}
	d, details, err := h.store.Assign(r.Context(), id, subjects)
	if err != nil {
		writeError(w, err, "no such library drive or user")
		return
	}
	if details != nil {
		audit.TryRecord(r.Context(), h.auditor, user.ID, "library_drive.assign", "library_drive", id, details)
	}
	httpx.WriteJSON(w, http.StatusOK, h.withSupport(d))
}

func (h *Handler) handleFolders(w http.ResponseWriter, r *http.Request) {
	_, id, ok := h.request(w, r, true)
	if !ok {
		return
	}
	items, err := h.store.Folders(r.Context(), id)
	if err != nil {
		writeError(w, err, "no such library drive")
		return
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]any{"items": items})
}
