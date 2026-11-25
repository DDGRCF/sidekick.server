package adminui

import (
	"io/fs"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"testing/fstest"
)

func testFS() fs.FS {
	return fstest.MapFS{
		"index.html":             {Data: []byte("<!doctype html><title>root</title>")},
		"users/index.html":       {Data: []byte("<!doctype html><title>users</title>")},
		"_next/static/app.js":    {Data: []byte("console.log(1)")},
		"_next/static/app.css":   {Data: []byte("body{}")},
		"_next/static/chunk.txt": {Data: []byte("plain")},
		"favicon.ico":            {Data: []byte("ico")},
	}
}

func do(t *testing.T, h http.Handler, method, target string) *httptest.ResponseRecorder {
	t.Helper()
	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, httptest.NewRequest(method, target, nil))
	return rec
}

func TestServesIndexForRoot(t *testing.T) {
	h := newHandler(testFS())
	rec := do(t, h, http.MethodGet, BasePath+"/")

	if rec.Code != http.StatusOK {
		t.Fatalf("status = %d, want 200", rec.Code)
	}
	if got := rec.Header().Get("Content-Type"); !strings.HasPrefix(got, "text/html") {
		t.Fatalf("content-type = %q", got)
	}
	if got := rec.Header().Get("Cache-Control"); got != "no-store" {
		t.Fatalf("cache-control = %q, want no-store", got)
	}
	if !strings.Contains(rec.Body.String(), "root") {
		t.Fatalf("body = %q", rec.Body.String())
	}
}

func TestServesPageDirectory(t *testing.T) {
	h := newHandler(testFS())

	rec := do(t, h, http.MethodGet, BasePath+"/users/")
	if rec.Code != http.StatusOK || !strings.Contains(rec.Body.String(), "users") {
		t.Fatalf("status = %d body = %q", rec.Code, rec.Body.String())
	}

	// Slash-less page URLs are redirected so relative assets keep resolving.
	rec = do(t, h, http.MethodGet, BasePath+"/users")
	if rec.Code != http.StatusMovedPermanently {
		t.Fatalf("status = %d, want 301", rec.Code)
	}
	if got := rec.Header().Get("Location"); got != BasePath+"/users/" {
		t.Fatalf("location = %q", got)
	}
}

func TestServesAssetsWithImmutableCache(t *testing.T) {
	h := newHandler(testFS())
	rec := do(t, h, http.MethodGet, BasePath+"/_next/static/app.js")

	if rec.Code != http.StatusOK {
		t.Fatalf("status = %d, want 200", rec.Code)
	}
	if got := rec.Header().Get("Cache-Control"); !strings.Contains(got, "immutable") {
		t.Fatalf("cache-control = %q", got)
	}
	if got := rec.Header().Get("Content-Type"); !strings.Contains(got, "javascript") {
		t.Fatalf("content-type = %q", got)
	}
}

func TestMissingAssetIs404(t *testing.T) {
	h := newHandler(testFS())
	rec := do(t, h, http.MethodGet, BasePath+"/_next/static/missing.js")
	if rec.Code != http.StatusNotFound {
		t.Fatalf("status = %d, want 404 (must not fall back to HTML)", rec.Code)
	}
}

func TestUnknownPageFallsBackToIndex(t *testing.T) {
	h := newHandler(testFS())
	rec := do(t, h, http.MethodGet, BasePath+"/whatever/")
	if rec.Code != http.StatusOK || !strings.Contains(rec.Body.String(), "root") {
		t.Fatalf("status = %d body = %q", rec.Code, rec.Body.String())
	}
}

func TestPathTraversalStaysInsideRoot(t *testing.T) {
	h := newHandler(testFS())
	// Traversal is cleaned away: the request can never escape the embedded root.
	rec := do(t, h, http.MethodGet, BasePath+"/../../etc/passwd")
	if rec.Code != http.StatusOK || rec.Body.String() != "<!doctype html><title>root</title>" {
		t.Fatalf("status = %d body = %q", rec.Code, rec.Body.String())
	}
}

func TestHeadHasNoBody(t *testing.T) {
	h := newHandler(testFS())
	rec := do(t, h, http.MethodHead, BasePath+"/_next/static/app.js")
	if rec.Code != http.StatusOK {
		t.Fatalf("status = %d, want 200", rec.Code)
	}
	if rec.Body.Len() != 0 {
		t.Fatalf("HEAD body = %q", rec.Body.String())
	}
}

func TestRejectsWrites(t *testing.T) {
	h := newHandler(testFS())
	rec := do(t, h, http.MethodPost, BasePath+"/")
	if rec.Code != http.StatusMethodNotAllowed {
		t.Fatalf("status = %d, want 405", rec.Code)
	}
}

func TestNotBuiltFallback(t *testing.T) {
	h := newHandler(fstest.MapFS{})
	rec := do(t, h, http.MethodGet, BasePath+"/")

	if rec.Code != http.StatusServiceUnavailable {
		t.Fatalf("status = %d, want 503", rec.Code)
	}
	if !strings.Contains(rec.Body.String(), "make admin-ui") {
		t.Fatalf("body = %q", rec.Body.String())
	}
}

func TestEmbeddedDistIsPresent(t *testing.T) {
	if _, err := fs.Stat(dist, "dist"); err != nil {
		t.Fatalf("embedded dist dir missing: %v", err)
	}
	if Handler() == nil {
		t.Fatal("nil handler")
	}
}
