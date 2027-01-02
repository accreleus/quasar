// Package dbtest provisions isolated, migration-seeded Postgres databases for
// Go integration tests.
//
// Each package binary migrates one template database once (sync.Once) and
// clones a fresh database per test via CREATE DATABASE ... TEMPLATE ...
// STRATEGY FILE_COPY (~22 ms on tmpfs Postgres). Tests get a pristine
// post-migration schema without repeating migrate.Run or hand-maintaining
// DELETE/re-seed lists, and independent tests in the same package can safely
// run with t.Parallel().
//
// Administrative DDL uses short-lived pgx.Connect connections rather than a
// package-level pgxpool so no background goroutines survive test teardown
// (compatible with goleak.VerifyTestMain with zero ignores).
package dbtest

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"net/url"
	"os"
	"runtime"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/jackc/pgx/v5/pgxpool"

	"github.com/accreleus/quasar/control-plane/internal/migrate"
	"github.com/accreleus/quasar/control-plane/migrations"
)

// maxConcurrentDBs and perTestMaxConns keep worst-case connection usage under
// Postgres's default max_connections=100 (97 non-superuser slots) even when
// go-test-parallel.sh runs 4 parallelized packages at once:
// 4 packages * 4 clones * 5 conns = 80, leaving 17 slots for admin DDL and
// secondary pools.
const (
	maxConcurrentDBs = 4
	perTestMaxConns  = 5
)

type pkgEnv struct {
	once     sync.Once
	initErr  error
	baseURL  string
	initSQL  string
	tmplName string
	prefix   string
	adminMu  sync.Mutex
	seq      atomic.Uint64

	slots     chan struct{}
	activeMu  sync.Mutex
	activeSet map[string]struct{}
}

var (
	envsMu   sync.Mutex
	envs     = map[string]*pkgEnv{}
	testURLs sync.Map // test name -> cloned DB URL
)

// Open returns a *pgxpool.Pool connected to a freshly cloned, isolated database
// seeded by migrations.FS. Skips the test when TEST_DATABASE_URL is unset.
// The pool is closed and the cloned database is dropped in t.Cleanup.
func Open(t testing.TB) *pgxpool.Pool {
	t.Helper()
	pool, _ := openInternal(t, callerPackage(2), "")
	return pool
}

// OpenWithInit is like Open, running initSQL once on the template database
// immediately after migrations so every cloned test database starts from that
// exact baseline at zero per-test cost.
func OpenWithInit(t testing.TB, initSQL string) *pgxpool.Pool {
	t.Helper()
	pool, _ := openInternal(t, callerPackage(2), initSQL)
	return pool
}

// OpenURL is like Open and also returns the cloned database's connection URL
// for tests that must open a second independent pool against the same database.
func OpenURL(t testing.TB) (*pgxpool.Pool, string) {
	t.Helper()
	return openInternal(t, callerPackage(2), "")
}

// URLFor returns the cloned database URL opened for t (or its enclosing parent
// test). Fails t immediately if Open was not called for t or a parent, so
// callers cannot silently fall back to the shared unmigrated base database.
func URLFor(t testing.TB) string {
	t.Helper()
	for name := t.Name(); name != ""; {
		if v, ok := testURLs.Load(name); ok {
			return v.(string)
		}
		idx := strings.LastIndexByte(name, '/')
		if idx < 0 {
			break
		}
		name = name[:idx]
	}
	t.Fatalf("dbtest.URLFor(%q): Open was not called for this test or an enclosing parent", t.Name())
	return ""
}

func openInternal(t testing.TB, pkg, initSQL string) (*pgxpool.Pool, string) {
	t.Helper()
	baseURL := os.Getenv("TEST_DATABASE_URL")
	if baseURL == "" {
		t.Skip("TEST_DATABASE_URL not set; skipping DB integration test")
	}

	env := getEnv(baseURL, pkg, initSQL)
	env.once.Do(func() {
		env.initErr = env.initTemplate()
	})
	if env.initErr != nil {
		t.Fatalf("dbtest init template: %v", env.initErr)
	}

	releaseSlot := env.acquireSlot(t.Name())

	cloneName := fmt.Sprintf("%s_%d_%d", env.prefix, os.Getpid(), env.seq.Add(1))
	cloneURL, err := replaceDBName(env.baseURL, cloneName)
	if err != nil {
		releaseSlot()
		t.Fatalf("dbtest clone url: %v", err)
	}

	if err := env.createClone(cloneName); err != nil {
		releaseSlot()
		t.Fatalf("dbtest create clone %s: %v", cloneName, err)
	}

	cfg, err := pgxpool.ParseConfig(cloneURL)
	if err != nil {
		_ = env.dropDB(cloneName)
		releaseSlot()
		t.Fatalf("dbtest parse clone config: %v", err)
	}
	cfg.MaxConns = perTestMaxConns
	cfg.MinConns = 0
	cfg.MaxConnIdleTime = 5 * time.Second

	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	pool, err := pgxpool.NewWithConfig(ctx, cfg)
	if err != nil {
		_ = env.dropDB(cloneName)
		releaseSlot()
		t.Fatalf("dbtest connect %s: %v", cloneName, err)
	}

	testURLs.Store(t.Name(), cloneURL)
	t.Cleanup(func() {
		testURLs.Delete(t.Name())
		pool.Close()
		if err := env.dropDB(cloneName); err != nil {
			t.Logf("dbtest drop %s: %v", cloneName, err)
		}
		releaseSlot()
	})
	return pool, cloneURL
}

func getEnv(baseURL, pkg, initSQL string) *pkgEnv {
	key := baseURL + "\x00" + pkg + "\x00" + initSQL
	envsMu.Lock()
	defer envsMu.Unlock()
	if e, ok := envs[key]; ok {
		return e
	}
	sum := sha256.Sum256([]byte(key))
	prefix := "dbt_" + hex.EncodeToString(sum[:5])
	e := &pkgEnv{
		baseURL:   baseURL,
		initSQL:   initSQL,
		prefix:    prefix,
		tmplName:  prefix + "_t",
		slots:     make(chan struct{}, maxConcurrentDBs),
		activeSet: map[string]struct{}{},
	}
	envs[key] = e
	return e
}

// acquireSlot bounds concurrent open test databases per package binary while
// letting a test or subtest that already holds a slot re-enter without deadlock.
func (e *pkgEnv) acquireSlot(testName string) func() {
	e.activeMu.Lock()
	for active := range e.activeSet {
		if testName == active || strings.HasPrefix(testName, active+"/") {
			e.activeMu.Unlock()
			return func() {}
		}
	}
	e.activeMu.Unlock()

	e.slots <- struct{}{}

	e.activeMu.Lock()
	e.activeSet[testName] = struct{}{}
	e.activeMu.Unlock()

	var once sync.Once
	return func() {
		once.Do(func() {
			e.activeMu.Lock()
			delete(e.activeSet, testName)
			e.activeMu.Unlock()
			<-e.slots
		})
	}
}

func (e *pkgEnv) initTemplate() error {
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()

	admin, err := pgx.Connect(ctx, e.baseURL)
	if err != nil {
		return fmt.Errorf("connect admin db: %w", err)
	}
	if _, err := admin.Exec(ctx, "DROP DATABASE IF EXISTS "+e.tmplName+" WITH (FORCE)"); err != nil {
		_ = admin.Close(ctx)
		return fmt.Errorf("drop old template %s: %w", e.tmplName, err)
	}
	if _, err := admin.Exec(ctx, "CREATE DATABASE "+e.tmplName); err != nil {
		_ = admin.Close(ctx)
		return fmt.Errorf("create template %s: %w", e.tmplName, err)
	}
	_ = admin.Close(ctx)

	tmplURL, err := replaceDBName(e.baseURL, e.tmplName)
	if err != nil {
		return fmt.Errorf("template url: %w", err)
	}
	if err := migrate.Run(migrations.FS, tmplURL); err != nil {
		return fmt.Errorf("migrate template %s: %w", e.tmplName, err)
	}
	if e.initSQL != "" {
		conn, err := pgx.Connect(ctx, tmplURL)
		if err != nil {
			return fmt.Errorf("connect template %s for initSQL: %w", e.tmplName, err)
		}
		_, execErr := conn.Exec(ctx, e.initSQL)
		_ = conn.Close(ctx)
		if execErr != nil {
			return fmt.Errorf("initSQL on template %s: %w", e.tmplName, execErr)
		}
	}
	return nil
}

func (e *pkgEnv) createClone(cloneName string) error {
	e.adminMu.Lock()
	defer e.adminMu.Unlock()

	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()

	admin, err := pgx.Connect(ctx, e.baseURL)
	if err != nil {
		return fmt.Errorf("connect admin db: %w", err)
	}
	defer func() { _ = admin.Close(ctx) }()

	// Clean up any leftover database from a previously killed test binary.
	if _, err := admin.Exec(ctx, "DROP DATABASE IF EXISTS "+cloneName+" WITH (FORCE)"); err != nil {
		return fmt.Errorf("drop stale clone %s: %w", cloneName, err)
	}

	// Retry briefly on SQLSTATE 55006 (object_in_use) in case Postgres is still
	// finalizing backend exit right after migrate.Run / initSQL closed its conn.
	stmt := fmt.Sprintf("CREATE DATABASE %s TEMPLATE %s STRATEGY FILE_COPY", cloneName, e.tmplName)
	backoffs := []time.Duration{10 * time.Millisecond, 25 * time.Millisecond, 50 * time.Millisecond, 100 * time.Millisecond}
	for attempt := 0; attempt <= len(backoffs); attempt++ {
		_, err = admin.Exec(ctx, stmt)
		if err == nil {
			return nil
		}
		var pgErr *pgconn.PgError
		if !errors.As(err, &pgErr) || pgErr.Code != "55006" || attempt == len(backoffs) {
			return err
		}
		time.Sleep(backoffs[attempt])
	}
	return err
}

func (e *pkgEnv) dropDB(name string) error {
	e.adminMu.Lock()
	defer e.adminMu.Unlock()

	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()

	admin, err := pgx.Connect(ctx, e.baseURL)
	if err != nil {
		return err
	}
	defer func() { _ = admin.Close(ctx) }()
	_, err = admin.Exec(ctx, "DROP DATABASE IF EXISTS "+name+" WITH (FORCE)")
	return err
}

func replaceDBName(rawURL, dbName string) (string, error) {
	u, err := url.Parse(rawURL)
	if err != nil {
		return "", err
	}
	u.Path = "/" + dbName
	return u.String(), nil
}

// callerPackage returns the import path of the package at the given stack depth
// so each test package gets its own deterministic template database prefix.
func callerPackage(skip int) string {
	pc, _, _, ok := runtime.Caller(skip)
	if !ok {
		return "default"
	}
	fn := runtime.FuncForPC(pc)
	if fn == nil {
		return "default"
	}
	name := fn.Name()
	lastSlash := strings.LastIndex(name, "/")
	rest := name
	if lastSlash >= 0 {
		rest = name[lastSlash+1:]
	}
	if dot := strings.Index(rest, "."); dot >= 0 {
		return name[:lastSlash+1+dot]
	}
	return name
}
