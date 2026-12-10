package bridge

import (
	"bytes"
	"context"
	"errors"
	"io"
	"os"
	"path/filepath"
	"sort"
	"strings"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/config"
)

const (
	// maxDirEntries caps how many entries one ListDir response carries.
	maxDirEntries = 1000
	// defaultReadFileChunk is the chunk size returned when the phone sends no limit.
	defaultReadFileChunk = 256 * 1024
	// maxReadFileChunk caps a single ReadFile chunk.
	maxReadFileChunk = 1024 * 1024
	// maxReadFileBytes caps how much of one file the phone can page through for
	// inline viewing. Larger files are readable up to this offset and then
	// reported truncated.
	maxReadFileBytes = 2 * 1024 * 1024
	// downloadFileSentinel is the `limit` a client sends when it wants to pull the
	// whole file down to the phone instead of previewing it. It lifts the inline
	// preview cap up to maxDownloadFileBytes in the same paging protocol, so no
	// extra RPC is needed for "download this APK/PDF".
	downloadFileSentinel = 1 << 30
	// maxDownloadFileBytes caps a full download; it matches the media stream cap.
	maxDownloadFileBytes = 48 * 1024 * 1024
	// binarySniffBytes is how much of the file head is scanned for NUL bytes.
	binarySniffBytes = 8192
)

// resolveBrowseRoot resolves the workspace root through symlinks once so every
// containment check below compares real paths.
func resolveBrowseRoot(root string) (string, error) {
	resolved, err := filepath.EvalSymlinks(root)
	if err != nil {
		return "", newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, "resolve workspace root", err)
	}
	return resolved, nil
}

// resolveBrowsePath joins rel onto root and guarantees the result stays inside
// root after symlink resolution. It returns the resolved path and the cleaned
// slash-separated path relative to root ("" for the root itself).
func resolveBrowsePath(rootResolved, rel string) (string, string, error) {
	clean := strings.TrimSpace(rel)
	clean = strings.TrimPrefix(clean, "./")
	if clean == "." {
		clean = ""
	}
	if clean == "" {
		return rootResolved, "", nil
	}
	if filepath.IsAbs(clean) || strings.HasPrefix(clean, "/") || strings.Contains(clean, "\x00") {
		return "", "", newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "rel_path must be relative", nil)
	}
	joined := filepath.Join(rootResolved, filepath.FromSlash(clean))
	resolved, err := filepath.EvalSymlinks(joined)
	if err != nil {
		return "", "", newErr(sidekickv1.ErrorCode_ERROR_CODE_NOT_FOUND, "path not found", err)
	}
	if !isSubpath(rootResolved, resolved) {
		return "", "", newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, "path escapes workspace", nil)
	}
	relOut, err := filepath.Rel(rootResolved, resolved)
	if err != nil {
		return "", "", newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, "relative path", err)
	}
	return resolved, filepath.ToSlash(relOut), nil
}

// resolveAbsoluteBrowsePath maps an absolute path that lives inside any configured
// workspace to (resolvedFile, relPath). Agent prose links are usually absolute
// (`file:///home/me/repo/x.html`), and the phone cannot always know which configured
// workspace that path belongs to, so containment is checked here against every
// allow-listed workspace instead of only the session root.
func (s *Service) resolveAbsoluteBrowsePath(abs string) (string, string, error) {
	clean := strings.TrimSpace(abs)
	if strings.Contains(clean, "\x00") {
		return "", "", newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "path contains NUL", nil)
	}
	resolved, err := filepath.EvalSymlinks(clean)
	if err != nil {
		return "", "", newErr(sidekickv1.ErrorCode_ERROR_CODE_NOT_FOUND, "path not found", err)
	}
	for _, ws := range s.Workspaces() {
		expanded, xerr := config.ExpandHome(ws)
		if xerr != nil {
			continue
		}
		wsResolved, rerr := filepath.EvalSymlinks(expanded)
		if rerr != nil {
			continue
		}
		if !isSubpath(wsResolved, resolved) {
			continue
		}
		rel, rerr := filepath.Rel(wsResolved, resolved)
		if rerr != nil {
			continue
		}
		return resolved, filepath.ToSlash(rel), nil
	}
	return "", "", newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, "path is outside configured workspaces", nil)
}

// ListDir lists one directory inside the session's workspace. Read-only: it
// never touches file contents and never leaves the allow-listed workspace.
func (s *Service) ListDir(ctx context.Context, sessionID, reqCwd, relPath string) (*sidekickv1.ListDirResponse, error) {
	root, _, err := s.resolveSessionOrWorkspace(ctx, sessionID, reqCwd)
	if err != nil {
		return nil, err
	}
	rootResolved, err := resolveBrowseRoot(root)
	if err != nil {
		return nil, err
	}
	dir, relOut, err := resolveBrowsePath(rootResolved, relPath)
	if err != nil {
		return nil, err
	}
	info, err := os.Stat(dir)
	if err != nil {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_NOT_FOUND, "directory not found", err)
	}
	if !info.IsDir() {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "not a directory", nil)
	}
	raw, err := os.ReadDir(dir)
	if err != nil {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, "read directory", err)
	}

	entries := make([]*sidekickv1.DirEntry, 0, len(raw))
	truncated := false
	for _, d := range raw {
		if len(entries) >= maxDirEntries {
			truncated = true
			break
		}
		full := filepath.Join(dir, d.Name())
		// Stat follows symlinks; a link pointing out of the workspace is skipped
		// instead of leaking the target's metadata.
		st, serr := os.Stat(full)
		if serr != nil {
			continue
		}
		if resolved, rerr := filepath.EvalSymlinks(full); rerr != nil || !isSubpath(rootResolved, resolved) {
			continue
		}
		entries = append(entries, &sidekickv1.DirEntry{
			Name:      d.Name(),
			IsDir:     st.IsDir(),
			SizeBytes: uint64(max64(st.Size(), 0)),
			ModUnixMs: st.ModTime().UnixMilli(),
		})
	}
	sort.SliceStable(entries, func(i, j int) bool {
		if entries[i].IsDir != entries[j].IsDir {
			return entries[i].IsDir
		}
		return strings.ToLower(entries[i].Name) < strings.ToLower(entries[j].Name)
	})

	return &sidekickv1.ListDirResponse{
		RootCwd:   root,
		RelPath:   relOut,
		Entries:   entries,
		Truncated: truncated,
	}, nil
}

// ReadFile returns one chunk of a workspace file. Text and binary files are
// both served; is_binary only tells the phone not to render it as code.
func (s *Service) ReadFile(ctx context.Context, sessionID, reqCwd, relPath string, offset uint64, limit uint32) (*sidekickv1.ReadFileResponse, error) {
	root, _, err := s.resolveSessionOrWorkspace(ctx, sessionID, reqCwd)
	if err != nil {
		return nil, err
	}
	if strings.TrimSpace(relPath) == "" {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "rel_path required", nil)
	}
	rootResolved, err := resolveBrowseRoot(root)
	if err != nil {
		return nil, err
	}
	path, relOut, err := resolveBrowsePath(rootResolved, relPath)
	if err != nil {
		// Agent prose links are absolute. Accept them when they land inside any
		// allow-listed workspace instead of failing the whole tap.
		if filepath.IsAbs(strings.TrimSpace(relPath)) {
			absPath, absRel, absErr := s.resolveAbsoluteBrowsePath(relPath)
			if absErr != nil {
				return nil, absErr
			}
			path, relOut, err = absPath, absRel, nil
		} else {
			return nil, err
		}
	}
	info, err := os.Stat(path)
	if err != nil {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_NOT_FOUND, "file not found", err)
	}
	if !info.Mode().IsRegular() {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "not a regular file", nil)
	}
	total := uint64(info.Size())
	if offset > total {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "offset exceeds file size", nil)
	}
	if limit == 0 {
		limit = defaultReadFileChunk
	}
	downloadMode := limit >= downloadFileSentinel
	if downloadMode {
		// One megabyte per round trip: a 28 MiB APK then needs 28 requests, not 112.
		limit = maxReadFileChunk
	}
	if limit > maxReadFileChunk {
		limit = maxReadFileChunk
	}
	capBytes := uint64(maxReadFileBytes)
	if downloadMode {
		capBytes = maxDownloadFileBytes
	}
	truncated := total > capBytes

	f, err := os.Open(path)
	if err != nil {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, "open file", err)
	}
	defer func() { _ = f.Close() }()

	isBinary, err := sniffBinary(f)
	if err != nil {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, "read file head", err)
	}

	if truncated && offset >= capBytes {
		return &sidekickv1.ReadFileResponse{
			RelPath:    relOut,
			TotalSize:  total,
			NextOffset: offset,
			Eof:        true,
			IsBinary:   isBinary,
			Truncated:  true,
		}, nil
	}

	end := offset + uint64(limit)
	if end > total {
		end = total
	}
	if end > capBytes {
		end = capBytes
	}
	buf := make([]byte, end-offset)
	n, rerr := f.ReadAt(buf, int64(offset))
	if rerr != nil && !errors.Is(rerr, io.EOF) {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, "read file", rerr)
	}
	buf = buf[:n]
	next := offset + uint64(n)
	eof := next >= total || (truncated && next >= capBytes)

	return &sidekickv1.ReadFileResponse{
		RelPath:    relOut,
		TotalSize:  total,
		Data:       buf,
		NextOffset: next,
		Eof:        eof,
		IsBinary:   isBinary,
		Truncated:  truncated,
	}, nil
}

// sniffBinary reports whether the head of the file contains a NUL byte.
func sniffBinary(f *os.File) (bool, error) {
	head := make([]byte, binarySniffBytes)
	n, err := f.ReadAt(head, 0)
	if err != nil && !errors.Is(err, io.EOF) {
		return false, err
	}
	return bytes.IndexByte(head[:n], 0) >= 0, nil
}

func max64(a, b int64) int64 {
	if a > b {
		return a
	}
	return b
}
