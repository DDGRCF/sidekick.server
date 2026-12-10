package bridge

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"
	"time"
	"unicode"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/state"
)

const (
	// MaxStreamMediaBytes bounds on-demand chunked media streaming (audio/video/image/apk)
	// served directly from workspace files on disk.
	MaxStreamMediaBytes = 48 * 1024 * 1024

	// MaxUploadMediaBytes bounds single uploaded attachment size per phone->bridge transfer.
	MaxUploadMediaBytes = 16 * 1024 * 1024

	// maxActiveUploads bounds concurrent staged upload sessions in RAM/temp files per store.
	maxActiveUploads = 8
	uploadIdleTTL    = 10 * time.Minute
)

type uploadSession struct {
	peerID    string
	sessionID string
	cwd       string
	filename  string
	mimeType  string
	kind      sidekickv1.MediaKind
	totalSize uint64
	written   uint64
	tempPath  string
	file      *os.File
	updatedAt time.Time
	inUse     bool
}

// UploadWorkspace returns the validated workspace path for an active upload session.
func (m *MediaStore) UploadWorkspace(peerID, uploadID, sessionID string) (string, bool) {
	uid := strings.TrimSpace(uploadID)
	if m == nil || uid == "" {
		return "", false
	}
	key := peerID + ":" + uid
	m.mu.Lock()
	sess, ok := m.uploads[key]
	var cwd string
	if ok && sess != nil && sess.sessionID == sessionID {
		cwd = sess.cwd
	} else {
		ok = false
	}
	m.mu.Unlock()
	return cwd, ok && cwd != ""
}

// ReceiveUploadChunk verifies framing, bounds, workspace containment, and SHA-256
// integrity for a phone->bridge chunked media upload, committing the file under
// <cwd>/.sidekick/attachments/<sha12>_<safeName> once eof=true arrives.
func (m *MediaStore) ReceiveUploadChunk(peerID, cwd string, req *sidekickv1.UploadMediaRequest) (*sidekickv1.UploadMediaResponse, error) {
	if req == nil {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "upload request is required", nil)
	}
	uploadID := strings.TrimSpace(req.GetUploadId())
	if uploadID == "" || len(uploadID) > 128 {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "invalid upload_id", nil)
	}
	if req.GetTotalSize() == 0 {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "upload total_size must be > 0", nil)
	}
	if req.GetTotalSize() > MaxUploadMediaBytes {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "attachment exceeds 16 MiB limit", nil)
	}
	data := req.GetData()
	if uint64(len(data)) > MaxMediaChunkBytes {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "upload chunk exceeds 512 KiB limit", nil)
	}
	if req.GetOffset()+uint64(len(data)) > req.GetTotalSize() {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "upload chunk overflows total_size", nil)
	}

	resolvedCwd, err := filepath.EvalSymlinks(cwd)
	if err != nil {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, "workspace unavailable", err)
	}
	resolvedCwd = filepath.Clean(resolvedCwd)

	key := peerID + ":" + uploadID
	safeName := sanitizeUploadFilename(req.GetFilename(), req.GetMimeType(), req.GetKind())
	attachDir := filepath.Join(resolvedCwd, ".sidekick", "attachments")

	m.mu.Lock()
	if m.uploads == nil {
		m.uploads = make(map[string]*uploadSession)
	}
	m.pruneStaleUploadsLocked(time.Now())

	sess, exists := m.uploads[key]
	if !exists {
		if req.GetOffset() != 0 {
			m.mu.Unlock()
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "first upload chunk must start at offset 0", nil)
		}
		if len(m.uploads) >= maxActiveUploads {
			m.mu.Unlock()
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, "too many concurrent uploads", nil)
		}
		if err := ensureAttachmentsDir(resolvedCwd, attachDir); err != nil {
			m.mu.Unlock()
			return nil, err
		}
		tmpFile, err := os.CreateTemp(attachDir, ".upload-*")
		if err != nil {
			m.mu.Unlock()
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, "stage temp file", err)
		}
		if err := tmpFile.Chmod(0o600); err != nil {
			_ = tmpFile.Close()
			_ = os.Remove(tmpFile.Name())
			m.mu.Unlock()
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, "chmod stage file", err)
		}
		sess = &uploadSession{
			peerID:    peerID,
			sessionID: req.GetSessionId(),
			cwd:       resolvedCwd,
			filename:  safeName,
			mimeType:  req.GetMimeType(),
			kind:      req.GetKind(),
			totalSize: req.GetTotalSize(),
			tempPath:  tmpFile.Name(),
			file:      tmpFile,
			updatedAt: time.Now(),
			inUse:     true,
		}
		m.uploads[key] = sess
	} else {
		if sess.inUse {
			m.mu.Unlock()
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "concurrent upload chunk for same upload_id", nil)
		}
		if sess.cwd != resolvedCwd {
			m.mu.Unlock()
			m.abortUpload(key)
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, "upload workspace mismatch", nil)
		}
		sess.inUse = true
	}
	m.mu.Unlock()

	defer func() {
		m.mu.Lock()
		if cur, ok := m.uploads[key]; ok && cur == sess {
			cur.updatedAt = time.Now()
			cur.inUse = false
		}
		m.mu.Unlock()
	}()

	if req.GetOffset() != sess.written {
		m.abortUpload(key)
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT,
			fmt.Sprintf("unexpected upload offset %d (expected %d)", req.GetOffset(), sess.written), nil)
	}
	if req.GetTotalSize() != sess.totalSize {
		m.abortUpload(key)
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "total_size changed mid-upload", nil)
	}
	if len(data) > 0 {
		if _, err := sess.file.Write(data); err != nil {
			m.abortUpload(key)
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, "write upload chunk", err)
		}
		sess.written += uint64(len(data))
	}

	if !req.GetEof() {
		return &sidekickv1.UploadMediaResponse{
			UploadId:   uploadID,
			NextOffset: sess.written,
			Committed:  false,
		}, nil
	}

	if sess.written != sess.totalSize {
		m.abortUpload(key)
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT,
			fmt.Sprintf("incomplete upload: got %d bytes, want %d", sess.written, sess.totalSize), nil)
	}

	if err := sess.file.Close(); err != nil {
		m.abortUpload(key)
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, "close staged upload", err)
	}
	sess.file = nil

	sum, err := hashFileSHA256(sess.tempPath)
	if err != nil {
		m.abortUpload(key)
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, "hash staged upload", err)
	}
	expectedSha := req.GetSha256Plain()
	if len(expectedSha) != sha256.Size || !bytes.Equal(sum, expectedSha) {
		m.abortUpload(key)
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "uploaded media sha256 mismatch", nil)
	}

	attachDir = filepath.Join(sess.cwd, ".sidekick", "attachments")
	if err := ensureAttachmentsDir(sess.cwd, attachDir); err != nil {
		m.abortUpload(key)
		return nil, err
	}

	sha12 := hex.EncodeToString(sum)[:12]
	finalName := sha12 + "_" + sess.filename
	finalPath := filepath.Join(attachDir, finalName)
	if err := os.Rename(sess.tempPath, finalPath); err != nil {
		m.abortUpload(key)
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, "commit attachment file", err)
	}

	m.mu.Lock()
	delete(m.uploads, key)
	mimeType := sess.mimeType
	if mimeType == "" {
		mimeType = mimeTypeForMediaExt(strings.ToLower(filepath.Ext(finalName)))
	}
	entry := mediaEntry{
		kind:      kindFromMedia(sess.kind, mimeType, finalName),
		mimeType:  mimeType,
		filename:  sess.filename,
		filePath:  finalPath,
		sizeBytes: sess.totalSize,
		sha256:    sum,
	}
	m.putItemLocked(entryShaID(sum), entry)
	m.mu.Unlock()

	relPath := filepath.ToSlash(filepath.Join(".sidekick", "attachments", finalName))
	return &sidekickv1.UploadMediaResponse{
		UploadId:    uploadID,
		NextOffset:  sess.totalSize,
		Committed:   true,
		RelPath:     relPath,
		Sha256Plain: append([]byte(nil), sum...),
	}, nil
}

func (m *MediaStore) pruneStaleUploadsLocked(now time.Time) {
	for k, s := range m.uploads {
		if !s.inUse && now.Sub(s.updatedAt) > uploadIdleTTL {
			if s.file != nil {
				_ = s.file.Close()
			}
			if s.tempPath != "" {
				_ = os.Remove(s.tempPath)
			}
			delete(m.uploads, k)
		}
	}
}

func (m *MediaStore) abortUpload(key string) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if s, ok := m.uploads[key]; ok {
		if s.file != nil {
			_ = s.file.Close()
		}
		if s.tempPath != "" {
			_ = os.Remove(s.tempPath)
		}
		delete(m.uploads, key)
	}
}

func ensureAttachmentsDir(resolvedCwd, attachDir string) error {
	sidekickDir := filepath.Join(resolvedCwd, ".sidekick")
	if err := os.MkdirAll(attachDir, 0o750); err != nil {
		return newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, "create attachments dir", err)
	}
	resolvedSidekick, err := filepath.EvalSymlinks(sidekickDir)
	if err != nil {
		return newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, "resolve .sidekick dir", err)
	}
	resolvedAttach, err := filepath.EvalSymlinks(attachDir)
	if err != nil {
		return newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, "resolve attachments dir", err)
	}
	if !isSubpath(resolvedCwd, resolvedSidekick) || !isSubpath(resolvedCwd, resolvedAttach) {
		return newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, "attachments dir escapes workspace", nil)
	}
	gitignorePath := filepath.Join(resolvedAttach, ".gitignore")
	if _, err := os.Stat(gitignorePath); errors.Is(err, os.ErrNotExist) {
		_ = os.WriteFile(gitignorePath, []byte("*\n!.gitignore\n"), 0o644)
	}
	return nil
}

func isSubpath(root, target string) bool {
	rel, err := filepath.Rel(filepath.Clean(root), filepath.Clean(target))
	if err != nil {
		return false
	}
	return rel == "." || (rel != ".." && !strings.HasPrefix(rel, ".."+string(filepath.Separator)))
}

func sanitizeUploadFilename(rawName, mimeType string, kind sidekickv1.MediaKind) string {
	base := filepath.Base(strings.TrimSpace(rawName))
	base = strings.ReplaceAll(base, "\\", "_")
	var b strings.Builder
	for _, r := range base {
		if unicode.IsControl(r) || r == '/' || r == ':' {
			b.WriteByte('_')
		} else {
			b.WriteRune(r)
		}
	}
	clean := strings.Trim(b.String(), ". ")
	if clean == "" || clean == "." || clean == ".." {
		clean = "attachment"
	}
	if filepath.Ext(clean) == "" {
		if ext := defaultExtForMedia(mimeType, kind); ext != "" {
			clean += ext
		}
	}
	if len(clean) > 80 {
		ext := filepath.Ext(clean)
		stem := strings.TrimSuffix(clean, ext)
		maxStem := 80 - len(ext)
		if maxStem < 8 {
			clean = clean[:80]
		} else {
			clean = stem[:maxStem] + ext
		}
	}
	return clean
}

func defaultExtForMedia(mimeType string, kind sidekickv1.MediaKind) string {
	m := strings.ToLower(mimeType)
	switch {
	case strings.Contains(m, "png"):
		return ".png"
	case strings.Contains(m, "webp"):
		return ".webp"
	case strings.Contains(m, "gif"):
		return ".gif"
	case strings.Contains(m, "jpeg"), strings.Contains(m, "jpg"):
		return ".jpg"
	case strings.Contains(m, "mp4"):
		return ".mp4"
	case strings.Contains(m, "quicktime"):
		return ".mov"
	case strings.Contains(m, "webm"):
		return ".webm"
	case strings.Contains(m, "matroska"):
		return ".mkv"
	case strings.Contains(m, "mpeg"):
		return ".mp3"
	case strings.Contains(m, "mp4a"), strings.Contains(m, "aac"):
		return ".m4a"
	case strings.Contains(m, "wav"):
		return ".wav"
	case strings.Contains(m, "opus"):
		return ".opus"
	case strings.Contains(m, "ogg"):
		return ".ogg"
	case strings.Contains(m, "flac"):
		return ".flac"
	case strings.Contains(m, "pdf"):
		return ".pdf"
	case strings.Contains(m, "json"):
		return ".json"
	case strings.Contains(m, "markdown"):
		return ".md"
	case strings.Contains(m, "csv"):
		return ".csv"
	case strings.Contains(m, "html"):
		return ".html"
	case strings.Contains(m, "xml"):
		return ".xml"
	case strings.Contains(m, "yaml"):
		return ".yaml"
	case strings.Contains(m, "zip"):
		return ".zip"
	case strings.Contains(m, "gzip"):
		return ".gz"
	case strings.Contains(m, "x-tar"):
		return ".tar"
	case strings.Contains(m, "7z"):
		return ".7z"
	case strings.Contains(m, "wordprocessingml"):
		return ".docx"
	case strings.Contains(m, "msword"):
		return ".doc"
	case strings.Contains(m, "spreadsheetml"):
		return ".xlsx"
	case strings.Contains(m, "ms-excel"):
		return ".xls"
	case strings.Contains(m, "presentationml"):
		return ".pptx"
	case strings.Contains(m, "ms-powerpoint"):
		return ".ppt"
	case strings.HasPrefix(m, "text/"):
		return ".txt"
	}
	switch kind {
	case sidekickv1.MediaKind_MEDIA_KIND_IMAGE:
		return ".jpg"
	case sidekickv1.MediaKind_MEDIA_KIND_VIDEO:
		return ".mp4"
	case sidekickv1.MediaKind_MEDIA_KIND_AUDIO:
		return ".m4a"
	default:
		return ".bin"
	}
}

func hashFileSHA256(path string) ([]byte, error) {
	f, err := os.Open(path)
	if err != nil {
		return nil, err
	}
	defer func() { _ = f.Close() }()
	h := sha256.New()
	if _, err := io.Copy(h, f); err != nil {
		return nil, err
	}
	return h.Sum(nil), nil
}

func mimeTypeForMediaExt(ext string) string {
	switch ext {
	case ".png":
		return "image/png"
	case ".jpg", ".jpeg":
		return "image/jpeg"
	case ".webp":
		return "image/webp"
	case ".gif":
		return "image/gif"
	case ".mp4":
		return "video/mp4"
	case ".mov":
		return "video/quicktime"
	case ".webm":
		return "video/webm"
	case ".mkv":
		return "video/x-matroska"
	case ".mp3":
		return "audio/mpeg"
	case ".m4a":
		return "audio/mp4"
	case ".wav":
		return "audio/wav"
	case ".ogg":
		return "audio/ogg"
	case ".opus":
		return "audio/opus"
	case ".aac":
		return "audio/aac"
	case ".flac":
		return "audio/flac"
	case ".apk":
		return "application/vnd.android.package-archive"
	case ".pdf":
		return "application/pdf"
	case ".txt", ".log", ".py", ".go", ".kt", ".kts", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs",
		".lua", ".sh", ".zsh", ".bash", ".rs", ".c", ".h", ".cpp", ".hpp", ".cc", ".java",
		".css", ".scss", ".sql", ".vue", ".svelte", ".proto", ".gradle", ".toml", ".ini", ".conf":
		return "text/plain"
	case ".md":
		return "text/markdown"
	case ".json":
		return "application/json"
	case ".yaml", ".yml":
		return "text/yaml"
	case ".csv":
		return "text/csv"
	case ".xml":
		return "application/xml"
	case ".html", ".htm":
		return "text/html"
	case ".svg":
		return "image/svg+xml"
	case ".zip":
		return "application/zip"
	case ".tar":
		return "application/x-tar"
	case ".gz":
		return "application/gzip"
	case ".7z":
		return "application/x-7z-compressed"
	case ".doc":
		return "application/msword"
	case ".docx":
		return "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
	case ".xls":
		return "application/vnd.ms-excel"
	case ".xlsx":
		return "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
	case ".ppt":
		return "application/vnd.ms-powerpoint"
	case ".pptx":
		return "application/vnd.openxmlformats-officedocument.presentationml.presentation"
	default:
		return "application/octet-stream"
	}
}

func kindFromMedia(kind sidekickv1.MediaKind, mimeType, filename string) sidekickv1.MediaKind {
	if kind != sidekickv1.MediaKind_MEDIA_KIND_UNSPECIFIED {
		return kind
	}
	m := strings.ToLower(mimeType)
	ext := strings.ToLower(filepath.Ext(filename))
	switch {
	case m == "image/svg+xml", ext == ".svg":
		return sidekickv1.MediaKind_MEDIA_KIND_UNSPECIFIED
	case strings.HasPrefix(m, "image/"), ext == ".png", ext == ".jpg", ext == ".jpeg", ext == ".webp", ext == ".gif":
		return sidekickv1.MediaKind_MEDIA_KIND_IMAGE
	case strings.HasPrefix(m, "video/"), ext == ".mp4", ext == ".mov", ext == ".webm", ext == ".mkv":
		return sidekickv1.MediaKind_MEDIA_KIND_VIDEO
	case strings.HasPrefix(m, "audio/"), ext == ".mp3", ext == ".m4a", ext == ".wav", ext == ".ogg", ext == ".opus", ext == ".aac", ext == ".flac":
		return sidekickv1.MediaKind_MEDIA_KIND_AUDIO
	default:
		return sidekickv1.MediaKind_MEDIA_KIND_UNSPECIFIED
	}
}

// UploadMedia resolves the session's workspace, verifies allowlist containment,
// and forwards the chunk to MediaStore.ReceiveUploadChunk.
func (s *Service) UploadMedia(ctx context.Context, deviceID string, req *sidekickv1.UploadMediaRequest) (*sidekickv1.UploadMediaResponse, error) {
	if req == nil || strings.TrimSpace(req.GetSessionId()) == "" {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "session_id is required", nil)
	}
	sid := req.GetSessionId()
	var resolvedCwd string
	if req.GetOffset() > 0 {
		if cachedCwd, ok := s.Media.UploadWorkspace(deviceID, req.GetUploadId(), sid); ok {
			resolvedCwd = cachedCwd
		}
	}
	if resolvedCwd == "" {
		cwd, err := s.resolveSessionCwd(ctx, sid)
		if err != nil {
			s.auditAction(deviceID, "upload_media", sid, len(req.GetData()), req.GetFilename(), false, err.Error())
			return nil, err
		}
		var verr error
		resolvedCwd, verr = s.validateWorkspace(cwd)
		if verr != nil {
			s.auditAction(deviceID, "upload_media", sid, len(req.GetData()), cwd, false, verr.Error())
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, "workspace is not allowlisted", verr)
		}
	}
	resp, err := s.Media.ReceiveUploadChunk(deviceID, resolvedCwd, req)
	if err != nil {
		s.auditAction(deviceID, "upload_media", sid, len(req.GetData()), req.GetFilename(), false, err.Error())
		return nil, err
	}
	if resp.GetCommitted() {
		s.auditAction(deviceID, "upload_media", sid, int(req.GetTotalSize()), resp.GetRelPath(), true, "")
	}
	return resp, nil
}

func (s *Service) resolveSessionCwd(ctx context.Context, sessionID string) (string, error) {
	if sessions, err := s.ListSessions(ctx); err == nil {
		for _, sess := range sessions {
			if sess.GetId() == sessionID && strings.TrimSpace(sess.GetCwd()) != "" {
				return sess.GetCwd(), nil
			}
		}
	}
	if s.StateDir != "" {
		if psList, err := state.List(s.StateDir); err == nil {
			for _, ps := range psList {
				if (ps.Key == sessionID || (ps.Conversation != nil && ps.Conversation.ID == sessionID)) && strings.TrimSpace(ps.Cwd) != "" {
					return ps.Cwd, nil
				}
			}
		}
	}
	if _, sess, err := s.findSessionBackend(ctx, sessionID); err == nil && sess != nil && sess.Tool != "" {
		if cwd := s.conversationCwd(ctx, sess.Tool, sessionID); cwd != "" {
			return cwd, nil
		}
	}
	if single, ok := s.singleWorkspace(); ok {
		return single, nil
	}
	return "", newErr(sidekickv1.ErrorCode_ERROR_CODE_NOT_FOUND, "session workspace not found", nil)
}
