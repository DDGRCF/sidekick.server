package bridge

import (
	"bytes"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"testing"

	"github.com/DDGRCF/sidekick.server/internal/config"
)

func browseService(t *testing.T, ws string) *Service {
	t.Helper()
	return &Service{Cfg: config.BridgeConfig{Workspaces: []string{ws}}}
}

func TestListDirSortsDirsFirstAndSkipsEscapes(t *testing.T) {
	ws := t.TempDir()
	outside := t.TempDir()

	mustMkdir(t, filepath.Join(ws, "src"))
	mustMkdir(t, filepath.Join(ws, "Alpha"))
	mustWrite(t, filepath.Join(ws, "b.txt"), []byte("hello"))
	mustWrite(t, filepath.Join(ws, "A.txt"), []byte("hi"))
	mustWrite(t, filepath.Join(outside, "secret.txt"), []byte("nope"))
	if err := os.Symlink(filepath.Join(outside, "secret.txt"), filepath.Join(ws, "escape.txt")); err != nil {
		t.Fatal(err)
	}
	mustMkdir(t, filepath.Join(outside, "sub"))
	if err := os.Symlink(filepath.Join(outside, "sub"), filepath.Join(ws, "escape-dir")); err != nil {
		t.Fatal(err)
	}

	svc := browseService(t, ws)
	resp, err := svc.ListDir(t.Context(), "", "", "")
	if err != nil {
		t.Fatalf("ListDir: %v", err)
	}
	if resp.RootCwd != ws {
		t.Fatalf("root_cwd = %q, want %q", resp.RootCwd, ws)
	}
	if resp.RelPath != "" {
		t.Fatalf("rel_path = %q, want empty", resp.RelPath)
	}
	if resp.Truncated {
		t.Fatal("truncated should be false for a small directory")
	}

	var names []string
	var dirs []string
	for _, e := range resp.Entries {
		names = append(names, e.Name)
		if e.IsDir {
			dirs = append(dirs, e.Name)
		}
		if strings.HasPrefix(e.Name, "escape") {
			t.Fatalf("symlink escaping the workspace leaked: %q", e.Name)
		}
	}
	want := []string{"Alpha", "src", "A.txt", "b.txt"}
	if strings.Join(names, ",") != strings.Join(want, ",") {
		t.Fatalf("entries = %v, want %v", names, want)
	}
	if strings.Join(dirs, ",") != "Alpha,src" {
		t.Fatalf("dirs = %v, want [Alpha src]", dirs)
	}
	for _, e := range resp.Entries {
		if e.Name == "b.txt" && e.SizeBytes != 5 {
			t.Fatalf("b.txt size = %d, want 5", e.SizeBytes)
		}
		if e.Name == "src" && !e.IsDir {
			t.Fatal("src should be a directory")
		}
	}
}

func TestListDirSubdirAndRejects(t *testing.T) {
	ws := t.TempDir()
	mustMkdir(t, filepath.Join(ws, "src"))
	mustWrite(t, filepath.Join(ws, "src", "main.go"), []byte("package main"))

	svc := browseService(t, ws)

	resp, err := svc.ListDir(t.Context(), "", "", "src")
	if err != nil {
		t.Fatalf("ListDir src: %v", err)
	}
	if resp.RelPath != "src" || len(resp.Entries) != 1 || resp.Entries[0].Name != "main.go" {
		t.Fatalf("unexpected listing: rel=%q entries=%v", resp.RelPath, resp.Entries)
	}

	if _, err := svc.ListDir(t.Context(), "", "", "../"); err == nil {
		t.Fatal("expected escape via .. to be rejected")
	}
	if _, err := svc.ListDir(t.Context(), "", "", "/etc"); err == nil {
		t.Fatal("expected absolute rel_path to be rejected")
	}
	if _, err := svc.ListDir(t.Context(), "", "", "src/main.go"); err == nil {
		t.Fatal("expected listing a file to be rejected")
	}
	if _, err := svc.ListDir(t.Context(), "", "", "missing"); err == nil {
		t.Fatal("expected missing directory to be rejected")
	}
}

func TestReadFileAcceptsAbsolutePathInsideWorkspace(t *testing.T) {
	ws := t.TempDir()
	text := []byte("<h1>hi</h1>\n")
	page := filepath.Join(ws, "demo.html")
	mustWrite(t, page, text)

	svc := browseService(t, ws)

	resp, err := svc.ReadFile(t.Context(), "", "", page, 0, 0)
	if err != nil {
		t.Fatalf("ReadFile(absolute): %v", err)
	}
	if resp.RelPath != "demo.html" || !bytes.Equal(resp.Data, text) {
		t.Fatalf("unexpected absolute read: rel=%q data=%q", resp.RelPath, resp.Data)
	}

	outside := filepath.Join(t.TempDir(), "secret.txt")
	mustWrite(t, outside, []byte("nope"))
	if _, err := svc.ReadFile(t.Context(), "", "", outside, 0, 0); err == nil {
		t.Fatal("expected out-of-workspace absolute path to be rejected")
	}
}

func TestReadFileDownloadModeLiftsPreviewCap(t *testing.T) {
	ws := t.TempDir()
	payload := bytes.Repeat([]byte{0x50, 0x4b, 0x00, 0x11}, 900*1024) // ~3.4 MiB binary
	mustWrite(t, filepath.Join(ws, "app.apk"), payload)

	svc := browseService(t, ws)

	preview, err := svc.ReadFile(t.Context(), "", "", "app.apk", 0, 0)
	if err != nil {
		t.Fatalf("ReadFile preview: %v", err)
	}
	if !preview.Truncated {
		t.Fatal("expected preview to report truncation above the inline cap")
	}

	var got []byte
	var offset uint64
	for {
		resp, rerr := svc.ReadFile(t.Context(), "", "", "app.apk", offset, downloadFileSentinel)
		if rerr != nil {
			t.Fatalf("ReadFile download at %d: %v", offset, rerr)
		}
		if resp.Truncated {
			t.Fatalf("download mode must not truncate a %d byte file", len(payload))
		}
		got = append(got, resp.Data...)
		if resp.Eof {
			break
		}
		offset = resp.NextOffset
	}
	if !bytes.Equal(got, payload) {
		t.Fatalf("download bytes mismatch: got %d want %d", len(got), len(payload))
	}
}

func TestReadFileChunksTextAndDetectsBinary(t *testing.T) {
	ws := t.TempDir()
	text := []byte("package main\n\nfunc main() {}\n")
	mustWrite(t, filepath.Join(ws, "main.go"), text)
	mustWrite(t, filepath.Join(ws, "blob.bin"), []byte{0x00, 0x01, 0x02, 0x03})

	svc := browseService(t, ws)

	resp, err := svc.ReadFile(t.Context(), "", "", "main.go", 0, 0)
	if err != nil {
		t.Fatalf("ReadFile: %v", err)
	}
	if resp.IsBinary {
		t.Fatal("main.go should not be binary")
	}
	if !resp.Eof || resp.TotalSize != uint64(len(text)) || !bytes.Equal(resp.Data, text) {
		t.Fatalf("unexpected read: eof=%v total=%d data=%q", resp.Eof, resp.TotalSize, resp.Data)
	}
	if resp.RelPath != "main.go" {
		t.Fatalf("rel_path = %q", resp.RelPath)
	}

	head, err := svc.ReadFile(t.Context(), "", "", "main.go", 0, 7)
	if err != nil {
		t.Fatalf("ReadFile head: %v", err)
	}
	if head.Eof || string(head.Data) != "package" || head.NextOffset != 7 {
		t.Fatalf("unexpected head: eof=%v data=%q next=%d", head.Eof, head.Data, head.NextOffset)
	}
	tail, err := svc.ReadFile(t.Context(), "", "", "main.go", 7, 0)
	if err != nil {
		t.Fatalf("ReadFile tail: %v", err)
	}
	if !tail.Eof || !bytes.Equal(tail.Data, text[7:]) {
		t.Fatalf("unexpected tail: eof=%v data=%q", tail.Eof, tail.Data)
	}

	bin, err := svc.ReadFile(t.Context(), "", "", "blob.bin", 0, 0)
	if err != nil {
		t.Fatalf("ReadFile binary: %v", err)
	}
	if !bin.IsBinary {
		t.Fatal("blob.bin should be binary")
	}
}

func TestReadFileRejectsAndTruncates(t *testing.T) {
	ws := t.TempDir()
	outside := t.TempDir()
	mustMkdir(t, filepath.Join(ws, "src"))
	mustWrite(t, filepath.Join(outside, "secret.txt"), []byte("nope"))
	if err := os.Symlink(filepath.Join(outside, "secret.txt"), filepath.Join(ws, "escape.txt")); err != nil {
		t.Fatal(err)
	}
	big := bytes.Repeat([]byte("a"), maxReadFileBytes+1024)
	mustWrite(t, filepath.Join(ws, "big.log"), big)

	svc := browseService(t, ws)

	if _, err := svc.ReadFile(t.Context(), "", "", "", 0, 0); err == nil {
		t.Fatal("expected empty rel_path to be rejected")
	}
	if _, err := svc.ReadFile(t.Context(), "", "", "src", 0, 0); err == nil {
		t.Fatal("expected directory read to be rejected")
	}
	if _, err := svc.ReadFile(t.Context(), "", "", "../secret.txt", 0, 0); err == nil {
		t.Fatal("expected .. escape to be rejected")
	}
	if _, err := svc.ReadFile(t.Context(), "", "", "escape.txt", 0, 0); err == nil {
		t.Fatal("expected symlink escape to be rejected")
	}
	if _, err := svc.ReadFile(t.Context(), "", "", "main.go", 999999, 0); err == nil {
		t.Fatal("expected offset past EOF to be rejected")
	}

	resp, err := svc.ReadFile(t.Context(), "", "", "big.log", 0, 0)
	if err != nil {
		t.Fatalf("ReadFile big: %v", err)
	}
	if !resp.Truncated || resp.Eof {
		t.Fatalf("big file should be truncated and not eof: truncated=%v eof=%v", resp.Truncated, resp.Eof)
	}
	if uint64(len(resp.Data)) != defaultReadFileChunk {
		t.Fatalf("chunk = %d bytes, want %d", len(resp.Data), defaultReadFileChunk)
	}
	if resp.TotalSize != uint64(len(big)) {
		t.Fatalf("total_size = %d, want %d", resp.TotalSize, len(big))
	}

	past, err := svc.ReadFile(t.Context(), "", "", "big.log", uint64(maxReadFileBytes), 0)
	if err != nil {
		t.Fatalf("ReadFile past cap: %v", err)
	}
	if len(past.Data) != 0 || !past.Eof || !past.Truncated {
		t.Fatalf("reading past the cap should stop: data=%d eof=%v truncated=%v", len(past.Data), past.Eof, past.Truncated)
	}
}

func TestListDirTruncatesLargeDirectories(t *testing.T) {
	ws := t.TempDir()
	for i := 0; i < maxDirEntries+5; i++ {
		mustWrite(t, filepath.Join(ws, "f"+strconv.Itoa(10000+i)+".txt"), []byte("x"))
	}
	svc := browseService(t, ws)
	resp, err := svc.ListDir(t.Context(), "", "", "")
	if err != nil {
		t.Fatalf("ListDir: %v", err)
	}
	if !resp.Truncated || len(resp.Entries) != maxDirEntries {
		t.Fatalf("expected truncation at %d entries: truncated=%v got=%d", maxDirEntries, resp.Truncated, len(resp.Entries))
	}
}

func mustMkdir(t *testing.T, path string) {
	t.Helper()
	if err := os.MkdirAll(path, 0o755); err != nil {
		t.Fatal(err)
	}
}

func mustWrite(t *testing.T, path string, data []byte) {
	t.Helper()
	if err := os.WriteFile(path, data, 0o644); err != nil {
		t.Fatal(err)
	}
}

func TestWorkspaceDownloadBoundaries(t *testing.T) {
	ws := t.TempDir()
	path := filepath.Join(ws, "large.bin")
	mustWrite(t, path, []byte("test"))
	svc := browseService(t, ws)
	for _, size := range []int64{100 << 20, maxDownloadFileBytes, maxDownloadFileBytes + 1} {
		if err := os.Truncate(path, size); err != nil {
			t.Fatal(err)
		}
		last := min(size, int64(maxDownloadFileBytes)) - 1
		got, err := svc.ReadFile(t.Context(), "", "", "large.bin", uint64(last), downloadFileSentinel)
		if err != nil {
			t.Fatal(err)
		}
		if len(got.Data) != 1 || !got.Eof || got.Truncated != (size > maxDownloadFileBytes) {
			t.Fatalf("size=%d: length=%d eof=%v truncated=%v", size, len(got.Data), got.Eof, got.Truncated)
		}
	}
}
