// Package adminui serves the embedded admin console (Next.js static export).
//
// The UI source lives in ../../_admin (a Node project kept outside the Go
// package tree). `make admin-ui` builds it and copies the static export into
// ./dist, which is embedded here, so the relay needs no Node.js at runtime.
package adminui

import (
	"embed"
	"io"
	"io/fs"
	"mime"
	"net/http"
	"path"
	"strconv"
	"strings"
)

// BasePath is the URL prefix the UI is mounted on. It must match the
// `basePath` in admin/next.config.ts.
const BasePath = "/admin/ui"

//go:embed all:dist
var dist embed.FS

// notBuiltPage is served when the export is missing (fresh clone, or a Go-only build).
const notBuiltPage = `<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8"><title>admin UI 未构建</title>
<style>body{font:14px/1.6 system-ui,sans-serif;max-width:40rem;margin:12vh auto;padding:0 1.5rem;color:#111}
code{background:#f4f4f5;padding:.15em .35em;border-radius:.3em}</style></head>
<body><h1>admin UI 未构建</h1>
<p>这个 relay 二进制里没有打包管理界面。在 <code>app/server</code> 下执行：</p>
<p><code>make admin-ui</code></p>
<p>然后重新构建 relay。</p></body></html>`

type handler struct {
	root fs.FS
}

// Handler returns the http.Handler serving the embedded UI without the BasePath prefix.
// Mount it with gin.WrapH on BasePath+"/*filepath".
func Handler() http.Handler {
	root, err := fs.Sub(dist, "dist")
	if err != nil {
		return http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
			writeNotBuilt(w)
		})
	}
	return newHandler(root)
}

func newHandler(root fs.FS) http.Handler {
	return handler{root: root}
}

func (h handler) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodGet && r.Method != http.MethodHead {
		w.Header().Set("Allow", "GET, HEAD")
		http.Error(w, "method not allowed", http.StatusMethodNotAllowed)
		return
	}

	raw := strings.TrimPrefix(r.URL.Path, BasePath)
	rel := path.Clean("/" + raw)
	// path.Clean drops the trailing slash that marks an exported page directory.
	if rel != "/" && strings.HasSuffix(raw, "/") {
		rel += "/"
	}

	switch {
	case rel == "/":
		h.serveHTML(w, r, "/index.html")
	case strings.HasSuffix(rel, "/"):
		if h.exists(rel + "index.html") {
			h.serveHTML(w, r, rel+"index.html")
			return
		}
		// Unknown page: let the client-side router handle it.
		h.serveHTML(w, r, "/index.html")
	case h.exists(rel):
		h.serveAsset(w, r, rel)
	case h.exists(rel + "/index.html"):
		// Exported pages live at <page>/index.html; keep URLs slash-terminated.
		target := r.URL.Path + "/"
		if r.URL.RawQuery != "" {
			target += "?" + r.URL.RawQuery
		}
		http.Redirect(w, r, target, http.StatusMovedPermanently)
	case path.Ext(rel) != "":
		// A missing asset must not be answered with HTML.
		http.NotFound(w, r)
	default:
		h.serveHTML(w, r, "/index.html")
	}
}

func (h handler) exists(name string) bool {
	info, err := fs.Stat(h.root, strings.TrimPrefix(name, "/"))
	if err != nil || info.IsDir() {
		return false
	}
	return true
}

func (h handler) serveHTML(w http.ResponseWriter, r *http.Request, name string) {
	if !h.exists(name) {
		writeNotBuilt(w)
		return
	}
	hdr := w.Header()
	hdr.Set("Content-Type", "text/html; charset=utf-8")
	// HTML must never be cached: it references hashed asset names.
	hdr.Set("Cache-Control", "no-store")
	hdr.Set("X-Content-Type-Options", "nosniff")
	hdr.Set("X-Frame-Options", "DENY")
	hdr.Set("Referrer-Policy", "no-referrer")
	h.serveFile(w, r, name)
}

func (h handler) serveAsset(w http.ResponseWriter, r *http.Request, name string) {
	hdr := w.Header()
	if ct := mime.TypeByExtension(path.Ext(name)); ct != "" {
		hdr.Set("Content-Type", ct)
	}
	if strings.HasPrefix(strings.TrimPrefix(name, "/"), "_next/static/") {
		hdr.Set("Cache-Control", "public, max-age=31536000, immutable")
	} else {
		hdr.Set("Cache-Control", "public, max-age=3600")
	}
	hdr.Set("X-Content-Type-Options", "nosniff")
	h.serveFile(w, r, name)
}

func (h handler) serveFile(w http.ResponseWriter, r *http.Request, name string) {
	f, err := h.root.Open(strings.TrimPrefix(name, "/"))
	if err != nil {
		http.NotFound(w, r)
		return
	}
	defer func() {
		_ = f.Close()
	}()
	info, err := f.Stat()
	if err != nil || info.IsDir() {
		http.NotFound(w, r)
		return
	}
	w.Header().Set("Content-Length", strconv.FormatInt(info.Size(), 10))
	if r.Method == http.MethodHead {
		return
	}
	_, _ = io.Copy(w, f)
}

func writeNotBuilt(w http.ResponseWriter) {
	w.Header().Set("Content-Type", "text/html; charset=utf-8")
	w.Header().Set("Cache-Control", "no-store")
	w.WriteHeader(http.StatusServiceUnavailable)
	_, _ = io.WriteString(w, notBuiltPage)
}
