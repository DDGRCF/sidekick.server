package bridge

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"image"
	"image/color"
	_ "image/gif" // Register GIF decoder for image.Decode / DecodeConfig.
	"image/jpeg"
	"image/png"
	"io"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"sync"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/config"
	"google.golang.org/protobuf/proto"
)

const (
	// MaxInlineMediaBytes caps total media payload cached/served over Noise Tier A.
	MaxInlineMediaBytes = 6 * 1024 * 1024
	// DefaultMediaChunkBytes is the default chunk size returned by GetMedia.
	DefaultMediaChunkBytes = 256 * 1024
	// MaxMediaChunkBytes caps single GetMedia chunk size below L2 transport limits.
	MaxMediaChunkBytes = 1024 * 1024
	// MaxThumbnailBytes caps thumbnail bytes inlined directly into Message parts.
	MaxThumbnailBytes = 24 * 1024
	// ThumbnailMaxDim caps thumbnail width/height in pixels.
	ThumbnailMaxDim = 320
	maxCachedMedia  = 256
	// maxCachedMediaBytes caps total in-memory payload bytes held in MediaStore.items.
	maxCachedMediaBytes = 64 * 1024 * 1024
	// maxThumbnailDecodePixels limits image decode allocations to avoid decompression bombs.
	maxThumbnailDecodePixels int64 = 36_000_000
)

type mediaEntry struct {
	kind      sidekickv1.MediaKind
	data      []byte
	filePath  string
	sizeBytes uint64
	mimeType  string
	filename  string
	sha256    []byte
	width     uint32
	height    uint32
	thumb     []byte
}

type cachedFileHash struct {
	size    uint64
	modNano int64
	sha256  []byte
}

// MediaStore resolves workspace-scoped media and serves chunked payloads over GetMedia.
type MediaStore struct {
	wsMu       sync.RWMutex
	workspaces []string

	mu          sync.RWMutex
	items       map[string]mediaEntry
	order       []string
	cachedBytes int
	statHashes  map[string]cachedFileHash
	uploads     map[string]*uploadSession
}

// NewMediaStore constructs a MediaStore bounded to allowlisted workspaces.
func NewMediaStore(workspaces []string) *MediaStore {
	return &MediaStore{
		workspaces: append([]string(nil), workspaces...),
		items:      make(map[string]mediaEntry),
		statHashes: make(map[string]cachedFileHash),
		uploads:    make(map[string]*uploadSession),
	}
}

// SetWorkspaces updates the allowlisted workspace roots used for media lookup.
func (m *MediaStore) SetWorkspaces(workspaces []string) {
	if m == nil {
		return
	}
	cp := append([]string(nil), workspaces...)
	m.wsMu.Lock()
	m.workspaces = cp
	m.wsMu.Unlock()
}

func (m *MediaStore) workspacesSnapshot() []string {
	if m == nil {
		return nil
	}
	m.wsMu.RLock()
	cp := append([]string(nil), m.workspaces...)
	m.wsMu.RUnlock()
	return cp
}

var (
	mdImageRe    = regexp.MustCompile(`!\[[^\]]*\]\(([^)\s]+)`)
	mdFileLinkRe = regexp.MustCompile(`\[[^\]]*\]\((file://[^)\s]+)\)`)
	// Bare paths in prose and tool output. `.apk` is deliberately absent: a build log, an `ls`
	// listing or a code review that merely mentions an APK path used to attach it to the phone as
	// an install card, in every conversation that touched the repo. An APK still ships when the
	// agent embeds it explicitly (`![app-release.apk](file:///path/app-release.apk)`).
	pathMediaRe = regexp.MustCompile(`(?:^|[\s"'(\x60])((?:\.{0,2}/)?[^\s"'()\x60<>]+?\.(?:png|jpe?g|webp|gif|mp4|mov|webm|mkv|mp3|m4a|wav|ogg|opus|aac|flac))(?:\b|$)`)
)

// EnrichMessages clones msgs, downscales inline image thumbnails while caching full
// payloads, and attaches verified workspace image references as MediaPart entries.
func (m *MediaStore) EnrichMessages(convCwd string, msgs []*sidekickv1.Message) []*sidekickv1.Message {
	if m == nil || len(msgs) == 0 {
		return msgs
	}
	out := make([]*sidekickv1.Message, len(msgs))
	for i, msg := range msgs {
		out[i] = m.enrichMessage(convCwd, msg)
	}
	return out
}

func (m *MediaStore) enrichMessage(convCwd string, msg *sidekickv1.Message) *sidekickv1.Message {
	if msg == nil {
		return nil
	}
	needsWork := false
	for _, p := range msg.Parts {
		if mp := p.GetMedia(); mp != nil && len(mp.Thumbnail) > 0 {
			needsWork = true
			break
		}
		if tp := p.GetText(); tp != nil && len(extractImageCandidates(tp.Text)) > 0 {
			needsWork = true
			break
		}
		if tr := p.GetToolResult(); tr != nil && len(extractImageCandidates(tr.Output)) > 0 {
			needsWork = true
			break
		}
	}
	if !needsWork {
		return msg
	}
	cloned := proto.Clone(msg).(*sidekickv1.Message)
	seen := make(map[string]bool)

	for _, p := range cloned.Parts {
		if mp := p.GetMedia(); mp != nil {
			seen[mp.MediaId] = true
			if len(mp.Thumbnail) > 0 {
				entry := m.registerBytes(mp.Thumbnail, mp.MimeType, mp.Filename)
				mp.MediaId = entryShaID(entry.sha256)
				mp.SizeBytes = uint64(len(entry.data))
				mp.Sha256Plain = entry.sha256
				mp.Width = entry.width
				mp.Height = entry.height
				mp.Thumbnail = entry.thumb
				if mp.Filename == "" {
					mp.Filename = entry.filename
				}
			}
		}
	}

	buildMediaPart := func(cand mediaCandidate) *sidekickv1.Part {
		resolved, sizeBytes, modNano, ok := m.resolveWorkspaceMediaOpt(convCwd, cand.path, cand.deliver)
		if !ok {
			return nil
		}
		baseName := filepath.Base(resolved)
		ext := strings.ToLower(filepath.Ext(baseName))
		kind := kindFromMedia(sidekickv1.MediaKind_MEDIA_KIND_UNSPECIFIED, "", baseName)
		if kind == sidekickv1.MediaKind_MEDIA_KIND_IMAGE {
			if sizeBytes > MaxInlineMediaBytes {
				return nil
			}
			m.mu.RLock()
			if cached, ok := m.statHashes[resolved]; ok && cached.size == sizeBytes && cached.modNano == modNano && len(cached.sha256) > 0 {
				cid := entryShaID(cached.sha256)
				if entry, itemOk := m.items[cid]; itemOk {
					m.mu.RUnlock()
					if seen[cid] {
						return nil
					}
					seen[cid] = true
					return &sidekickv1.Part{
						Kind: &sidekickv1.Part_Media{Media: &sidekickv1.MediaPart{
							MediaId:     cid,
							Kind:        sidekickv1.MediaKind_MEDIA_KIND_IMAGE,
							MimeType:    entry.mimeType,
							Filename:    entry.filename,
							SizeBytes:   uint64(len(entry.data)),
							Width:       entry.width,
							Height:      entry.height,
							Sha256Plain: entry.sha256,
							Thumbnail:   entry.thumb,
							Path:        resolved,
						}},
					}
				}
			}
			m.mu.RUnlock()

			raw, err := readFileCapped(resolved, MaxInlineMediaBytes)
			if err != nil || len(raw) == 0 || len(raw) > MaxInlineMediaBytes {
				return nil
			}
			mime := detectImageMime(resolved, raw)
			entry := m.registerBytes(raw, mime, baseName)
			id := entryShaID(entry.sha256)
			m.mu.Lock()
			if len(m.statHashes) >= maxCachedMedia*4 {
				clear(m.statHashes)
			}
			m.statHashes[resolved] = cachedFileHash{
				size:    sizeBytes,
				modNano: modNano,
				sha256:  append([]byte(nil), entry.sha256...),
			}
			m.mu.Unlock()
			if seen[id] {
				return nil
			}
			seen[id] = true
			return &sidekickv1.Part{
				Kind: &sidekickv1.Part_Media{Media: &sidekickv1.MediaPart{
					MediaId:     id,
					Kind:        sidekickv1.MediaKind_MEDIA_KIND_IMAGE,
					MimeType:    entry.mimeType,
					Filename:    entry.filename,
					SizeBytes:   uint64(len(entry.data)),
					Width:       entry.width,
					Height:      entry.height,
					Sha256Plain: entry.sha256,
					Thumbnail:   entry.thumb,
					Path:        resolved,
				}},
			}
		}

		sum, err := m.hashFileSHA256Cached(resolved, sizeBytes, modNano)
		if err != nil || len(sum) == 0 {
			return nil
		}
		id := entryShaID(sum)
		if seen[id] {
			return nil
		}
		seen[id] = true
		mime := mimeTypeForMediaExt(ext)
		entry := mediaEntry{
			kind:      kind,
			filePath:  resolved,
			sizeBytes: sizeBytes,
			mimeType:  mime,
			filename:  baseName,
			sha256:    sum,
		}
		m.mu.Lock()
		m.putItemLocked(id, entry)
		m.mu.Unlock()
		return &sidekickv1.Part{
			Kind: &sidekickv1.Part_Media{Media: &sidekickv1.MediaPart{
				MediaId:     id,
				Kind:        kind,
				MimeType:    mime,
				Filename:    baseName,
				SizeBytes:   sizeBytes,
				Sha256Plain: sum,
				Path:        resolved,
			}},
		}
	}

	enrichedParts := make([]*sidekickv1.Part, 0, len(cloned.Parts)+2)
	for _, p := range cloned.Parts {
		enrichedParts = append(enrichedParts, p)
		var candidates []mediaCandidate
		if tp := p.GetText(); tp != nil {
			candidates = append(candidates, extractImageCandidates(tp.Text)...)
		}
		if tr := p.GetToolResult(); tr != nil {
			candidates = append(candidates, extractImageCandidates(tr.Output)...)
		}
		for _, cand := range candidates {
			if mp := buildMediaPart(cand); mp != nil {
				enrichedParts = append(enrichedParts, mp)
			}
		}
	}
	cloned.Parts = enrichedParts
	return cloned
}

// GetChunk returns a chunk of the cached or disk-backed media payload for GetMediaRequest.
func (m *MediaStore) GetChunk(mediaID string, offset uint64, limit uint32) (*sidekickv1.GetMediaResponse, error) {
	if m == nil || mediaID == "" {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "media_id required", nil)
	}
	m.mu.RLock()
	entry, ok := m.items[mediaID]
	m.mu.RUnlock()
	if !ok {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_NOT_FOUND, "media not found", nil)
	}

	total := entry.sizeBytes
	if total == 0 {
		total = uint64(len(entry.data))
	}
	if offset > total {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "offset exceeds media size", nil)
	}
	chunkLen := uint64(limit)
	if chunkLen == 0 {
		chunkLen = DefaultMediaChunkBytes
	}
	if chunkLen > MaxMediaChunkBytes {
		chunkLen = MaxMediaChunkBytes
	}
	end := offset + chunkLen
	if end > total {
		end = total
	}
	chunk := make([]byte, end-offset)
	if len(entry.data) > 0 {
		copy(chunk, entry.data[offset:end])
	} else if entry.filePath != "" && len(chunk) > 0 {
		f, err := os.Open(entry.filePath)
		if err != nil {
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_NOT_FOUND, "media file unavailable", err)
		}
		n, err := f.ReadAt(chunk, int64(offset))
		_ = f.Close()
		if err != nil && !errors.Is(err, io.EOF) {
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, "read media chunk", err)
		}
		chunk = chunk[:n]
		end = offset + uint64(n)
	}
	return &sidekickv1.GetMediaResponse{
		MediaId:     mediaID,
		MimeType:    entry.mimeType,
		Data:        chunk,
		TotalSize:   total,
		NextOffset:  end,
		Eof:         end >= total,
		Sha256Plain: append([]byte(nil), entry.sha256...),
	}, nil
}

func (m *MediaStore) registerBytes(raw []byte, mimeType, filename string) mediaEntry {
	sum := sha256.Sum256(raw)
	id := entryShaID(sum[:])

	m.mu.RLock()
	if existing, ok := m.items[id]; ok {
		m.mu.RUnlock()
		return existing
	}
	m.mu.RUnlock()

	var w, h uint32
	if cfg, _, err := image.DecodeConfig(bytes.NewReader(raw)); err == nil {
		if cfg.Width > 0 {
			w = uint32(cfg.Width)
		}
		if cfg.Height > 0 {
			h = uint32(cfg.Height)
		}
	}
	if mimeType == "" {
		mimeType = detectImageMime(filename, raw)
	}
	thumb := makeThumbnail(raw, mimeType)

	entry := mediaEntry{
		data:     append([]byte(nil), raw...),
		mimeType: mimeType,
		filename: filename,
		sha256:   sum[:],
		width:    w,
		height:   h,
		thumb:    thumb,
	}

	m.mu.Lock()
	defer m.mu.Unlock()
	if existing, ok := m.items[id]; ok {
		return existing
	}
	m.putItemLocked(id, entry)
	return entry
}

func (m *MediaStore) putItemLocked(id string, entry mediaEntry) {
	if old, existed := m.items[id]; !existed {
		m.order = append(m.order, id)
	} else {
		m.cachedBytes -= len(old.data) + len(old.thumb)
	}
	m.items[id] = entry
	m.cachedBytes += len(entry.data) + len(entry.thumb)
	for len(m.order) > maxCachedMedia || (m.cachedBytes > maxCachedMediaBytes && len(m.order) > 1) {
		evict := m.order[0]
		m.order = m.order[1:]
		if prev, ok := m.items[evict]; ok {
			m.cachedBytes -= len(prev.data) + len(prev.thumb)
			delete(m.items, evict)
		}
	}
}

func readFileCapped(path string, maxBytes int64) ([]byte, error) {
	f, err := os.Open(path)
	if err != nil {
		return nil, err
	}
	defer func() { _ = f.Close() }()
	return io.ReadAll(io.LimitReader(f, maxBytes+1))
}

func entryShaID(sum []byte) string {
	if len(sum) >= 12 {
		return hex.EncodeToString(sum[:12])
	}
	return hex.EncodeToString(sum)
}

func (m *MediaStore) hashFileSHA256Cached(resolved string, sizeBytes uint64, modNano int64) ([]byte, error) {
	m.mu.RLock()
	if cached, ok := m.statHashes[resolved]; ok && cached.size == sizeBytes && cached.modNano == modNano && len(cached.sha256) > 0 {
		out := append([]byte(nil), cached.sha256...)
		m.mu.RUnlock()
		return out, nil
	}
	m.mu.RUnlock()

	sum, err := hashFileSHA256(resolved)
	if err != nil || len(sum) == 0 {
		return sum, err
	}
	m.mu.Lock()
	if len(m.statHashes) >= maxCachedMedia*4 {
		clear(m.statHashes)
	}
	m.statHashes[resolved] = cachedFileHash{
		size:    sizeBytes,
		modNano: modNano,
		sha256:  append([]byte(nil), sum...),
	}
	m.mu.Unlock()
	return sum, nil
}

func isAttachableMediaExt(ext string) bool {
	switch ext {
	case ".png", ".jpg", ".jpeg", ".webp", ".gif",
		".mp4", ".mov", ".webm", ".mkv",
		".mp3", ".m4a", ".wav", ".ogg", ".opus", ".aac", ".flac":
		return true
	default:
		// Everything else (including .apk and .pdf) only becomes a card when the agent
		// explicitly delivers it with `![name](file:///…)`. A plain prose link stays a
		// clickable link so chat is not doubled up with a card for every mention.
		return false
	}
}

// resolveWorkspaceMediaOpt resolves a candidate path. When deliver is true the extension
// whitelist is skipped: the agent explicitly delivered the file with `![name](file:///…)`,
// so any regular file inside an allow-listed workspace may become a card.
func (m *MediaStore) resolveWorkspaceMediaOpt(convCwd, rawPath string, deliver bool) (string, uint64, int64, bool) {
	if rawPath == "" || strings.HasPrefix(rawPath, "data:") {
		return "", 0, 0, false
	}
	clean := strings.Trim(rawPath, `"'<>`)
	clean = strings.TrimPrefix(clean, "file://")
	if clean == "" || strings.Contains(clean, "://") {
		return "", 0, 0, false
	}
	expanded, err := config.ExpandHome(clean)
	if err != nil {
		return "", 0, 0, false
	}

	workspaces := m.workspacesSnapshot()
	var attempts []string
	if filepath.IsAbs(expanded) {
		attempts = append(attempts, expanded)
	} else {
		if convCwd != "" {
			attempts = append(attempts, filepath.Join(convCwd, expanded))
		}
		for _, ws := range workspaces {
			attempts = append(attempts, filepath.Join(ws, expanded))
		}
	}

	for _, cand := range attempts {
		resolved, err := filepath.EvalSymlinks(cand)
		if err != nil {
			continue
		}
		if !deliver && !isAttachableMediaExt(strings.ToLower(filepath.Ext(resolved))) {
			continue
		}
		info, err := os.Stat(resolved)
		if err != nil || !info.Mode().IsRegular() || info.Size() == 0 || info.Size() > MaxStreamMediaBytes {
			continue
		}
		if !isInsideAllowlistedWorkspace(workspaces, resolved) {
			continue
		}
		return resolved, uint64(info.Size()), info.ModTime().UnixNano(), true
	}
	return "", 0, 0, false
}

func isInsideAllowlistedWorkspace(workspaces []string, resolvedFile string) bool {
	if len(workspaces) == 0 {
		return false
	}
	dir := filepath.Dir(resolvedFile)
	for _, ws := range workspaces {
		wsExp, err := config.ExpandHome(ws)
		if err != nil {
			continue
		}
		wsRes, err := filepath.EvalSymlinks(wsExp)
		if err != nil {
			continue
		}
		rel, err := filepath.Rel(wsRes, dir)
		if err != nil {
			continue
		}
		if rel == "." || (!strings.HasPrefix(rel, ".."+string(filepath.Separator)) && rel != "..") {
			return true
		}
	}
	return false
}

// mediaCandidate is one file reference found in prose or tool output. deliver is true for
// `![name](file:///…)` embeds, which mean "send this file": those become attachment cards
// regardless of extension. Plain `[name](file:///…)` links stay ordinary clickable links
// that the phone previews or downloads on tap.
type mediaCandidate struct {
	path    string
	deliver bool
}

func extractImageCandidates(text string) []mediaCandidate {
	if text == "" {
		return nil
	}
	var out []mediaCandidate
	for _, sub := range mdImageRe.FindAllStringSubmatch(text, -1) {
		if len(sub) > 1 {
			out = append(out, mediaCandidate{path: sub[1], deliver: true})
		}
	}
	// Exclude both the label and destination of ordinary links from bare-path detection.
	// Explicit embeds have already been collected above.
	if strings.Contains(text, "](file://") {
		text = mdFileLinkRe.ReplaceAllString(text, " ")
	}
	for _, sub := range pathMediaRe.FindAllStringSubmatch(text, -1) {
		if len(sub) > 1 {
			out = append(out, mediaCandidate{path: sub[1]})
		}
	}
	return out
}

func detectImageMime(filename string, raw []byte) string {
	switch strings.ToLower(filepath.Ext(filename)) {
	case ".png":
		return "image/png"
	case ".jpg", ".jpeg":
		return "image/jpeg"
	case ".webp":
		return "image/webp"
	case ".gif":
		return "image/gif"
	}
	if len(raw) >= 8 && string(raw[:8]) == "\x89PNG\r\n\x1a\n" {
		return "image/png"
	}
	if len(raw) >= 3 && raw[0] == 0xFF && raw[1] == 0xD8 && raw[2] == 0xFF {
		return "image/jpeg"
	}
	if len(raw) >= 12 && string(raw[:4]) == "RIFF" && string(raw[8:12]) == "WEBP" {
		return "image/webp"
	}
	return "application/octet-stream"
}

func makeThumbnail(raw []byte, mimeType string) []byte {
	if cfg, _, err := image.DecodeConfig(bytes.NewReader(raw)); err == nil {
		if cfg.Width <= 0 || cfg.Height <= 0 || int64(cfg.Width)*int64(cfg.Height) > maxThumbnailDecodePixels {
			return nil
		}
	}
	src, _, err := image.Decode(bytes.NewReader(raw))
	if err != nil {
		// Fallback for formats not decoded by stdlib (e.g. WebP) when already tiny.
		if len(raw) <= MaxThumbnailBytes {
			return append([]byte(nil), raw...)
		}
		return nil
	}
	b := src.Bounds()
	srcW, srcH := b.Dx(), b.Dy()
	if srcW <= 0 || srcH <= 0 {
		return nil
	}
	if len(raw) <= MaxThumbnailBytes && srcW <= ThumbnailMaxDim && srcH <= ThumbnailMaxDim {
		return append([]byte(nil), raw...)
	}

	dstW, dstH := fitBounds(srcW, srcH, ThumbnailMaxDim)
	dst := scaleNearest(src, dstW, dstH)

	var buf bytes.Buffer
	if mimeType == "image/png" {
		if err := png.Encode(&buf, dst); err == nil && buf.Len() <= MaxThumbnailBytes {
			return buf.Bytes()
		}
		buf.Reset()
	}
	if err := jpeg.Encode(&buf, dst, &jpeg.Options{Quality: 78}); err == nil && buf.Len() <= MaxThumbnailBytes {
		return buf.Bytes()
	}
	return nil
}

func fitBounds(w, h, maxDim int) (int, int) {
	if w <= maxDim && h <= maxDim {
		return w, h
	}
	if w >= h {
		nh := h * maxDim / w
		if nh < 1 {
			nh = 1
		}
		return maxDim, nh
	}
	nw := w * maxDim / h
	if nw < 1 {
		nw = 1
	}
	return nw, maxDim
}

func scaleNearest(src image.Image, dstW, dstH int) *image.RGBA {
	sb := src.Bounds()
	srcW, srcH := sb.Dx(), sb.Dy()
	dst := image.NewRGBA(image.Rect(0, 0, dstW, dstH))
	for y := 0; y < dstH; y++ {
		sy := sb.Min.Y + y*srcH/dstH
		for x := 0; x < dstW; x++ {
			sx := sb.Min.X + x*srcW/dstW
			c := color.RGBAModel.Convert(src.At(sx, sy)).(color.RGBA)
			dst.SetRGBA(x, y, c)
		}
	}
	return dst
}
