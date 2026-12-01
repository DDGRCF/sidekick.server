// Package history parses provider-native conversation transcripts (codex, claude,
// pi, devin) into normalized sidekick.v1 messages and watches for live updates.
package history

import (
	"context"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"time"
	"unicode/utf8"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

const (
	// MaxPreviewRunes caps HistoryEntry.preview length.
	MaxPreviewRunes = 160
	// MaxToolOutputBytes caps ToolResultPart.output size.
	MaxToolOutputBytes = 64 * 1024
)

// ErrNotFound indicates a conversation could not be located in provider storage.
var ErrNotFound = errors.New("conversation not found")

// ToolCfg provides environment/override hints for discovering a provider's storage root.
type ToolCfg struct {
	Root string
	Env  map[string]string
}

// Handle identifies a specific conversation's backing file or DB row.
// Never expose Handle.Path outside the bridge.
type Handle struct {
	Provider       string
	ConversationID string
	Path           string
	Cwd            string
	Resumable      bool
}

// Event is emitted by Watch when new messages arrive or history is rewritten.
type Event struct {
	Message *sidekickv1.Message
	Reset   bool
	Err     error
}

// Parser reads and watches one provider's conversation storage.
type Parser interface {
	Provider() string
	Roots(cfg ToolCfg) []string
	List(ctx context.Context, root string) ([]*sidekickv1.HistoryEntry, error)
	Find(ctx context.Context, root, convID string) (Handle, error)
	Messages(ctx context.Context, h Handle, afterSeq, beforeSeq uint64, limit uint32) ([]*sidekickv1.Message, bool, error)
	Watch(ctx context.Context, h Handle) (<-chan Event, error)
}

var (
	ansiRe = regexp.MustCompile(`\x1b\[[0-9;?]*[ -/]*[@-~]`)
	mdRe   = regexp.MustCompile(`(?m)^#{1,6}\s+|[*_` + "`" + `~]+`)
)

// Preview produces a plain-text single-line preview capped at 160 runes.
func Preview(text string) string {
	s := ansiRe.ReplaceAllString(text, "")
	s = mdRe.ReplaceAllString(s, "")
	s = strings.Join(strings.Fields(s), " ")
	s = strings.TrimSpace(s)
	if utf8.RuneCountInString(s) <= MaxPreviewRunes {
		return s
	}
	runes := []rune(s)
	return string(runes[:MaxPreviewRunes])
}

// TruncateOutput truncates s to MaxToolOutputBytes on a valid UTF-8 boundary.
func TruncateOutput(s string) (string, bool) {
	if len(s) <= MaxToolOutputBytes {
		return s, false
	}
	cut := MaxToolOutputBytes
	for cut > 0 && !utf8.RuneStart(s[cut]) {
		cut--
	}
	return s[:cut], true
}

// ParseTimestamp normalizes RFC3339 strings, unix seconds, or unix milliseconds to unix ms.
func ParseTimestamp(v any) int64 {
	switch tv := v.(type) {
	case string:
		if tv == "" {
			return 0
		}
		if t, err := time.Parse(time.RFC3339Nano, tv); err == nil {
			return t.UnixMilli()
		}
		if t, err := time.Parse(time.RFC3339, tv); err == nil {
			return t.UnixMilli()
		}
	case float64:
		n := int64(tv)
		if n > 0 && n < 1_000_000_000_000 {
			return n * 1000
		}
		return n
	case int64:
		if tv > 0 && tv < 1_000_000_000_000 {
			return tv * 1000
		}
		return tv
	case json.Number:
		if n, err := tv.Int64(); err == nil {
			return ParseTimestamp(n)
		}
	}
	return 0
}

func paginateMessages(msgs []*sidekickv1.Message, afterSeq uint64, limit uint32) ([]*sidekickv1.Message, bool) {
	return paginateMessagesBefore(msgs, afterSeq, 0, limit)
}

// paginateMessagesBefore selects a window of messages by cursor.
//
// Two mutually exclusive modes:
//   - forward (beforeSeq == 0): messages with seq > afterSeq, oldest first. This is the live
//     tail a client polls for new turns.
//   - backward (beforeSeq > 0, or beforeSeq == 0 with afterSeq == 0 via paginateMessagesBeforeTail):
//     the newest messages with seq < beforeSeq, returned oldest-first so the caller can prepend
//     the page without re-sorting.
//
// Returning the tail page by default matters for first paint: a phone must be able to render the
// bottom of a long transcript without downloading the whole thing.
func paginateMessagesBefore(msgs []*sidekickv1.Message, afterSeq, beforeSeq uint64, limit uint32) ([]*sidekickv1.Message, bool) {
	if limit == 0 {
		limit = 100
	}
	if limit > 500 {
		limit = 500
	}
	if beforeSeq > 0 || (afterSeq == 0 && beforeSeq == 0) {
		return tailPage(msgs, beforeSeq, limit)
	}
	var filtered []*sidekickv1.Message
	for _, m := range msgs {
		if m.Seq > afterSeq {
			filtered = append(filtered, m)
		}
	}
	if uint32(len(filtered)) > limit {
		return filtered[:limit], true
	}
	return filtered, false
}

// tailPage returns up to limit messages with seq < beforeSeq (all of them when beforeSeq is 0),
// oldest-first. The bool reports whether older messages remain before the returned window.
func tailPage(msgs []*sidekickv1.Message, beforeSeq uint64, limit uint32) ([]*sidekickv1.Message, bool) {
	eligible := make([]*sidekickv1.Message, 0, len(msgs))
	for _, m := range msgs {
		if beforeSeq == 0 || m.Seq < beforeSeq {
			eligible = append(eligible, m)
		}
	}
	if uint32(len(eligible)) <= limit {
		return eligible, false
	}
	start := len(eligible) - int(limit)
	return eligible[start:], true
}

func lastPreview(msgs []*sidekickv1.Message) string {
	for i := len(msgs) - 1; i >= 0; i-- {
		m := msgs[i]
		if m.Role != sidekickv1.Role_ROLE_USER && m.Role != sidekickv1.Role_ROLE_ASSISTANT {
			continue
		}
		for _, p := range m.Parts {
			if tp := p.GetText(); tp != nil && strings.TrimSpace(tp.Text) != "" {
				return Preview(tp.Text)
			}
		}
	}
	return ""
}

func expandHome(p string) string {
	if p == "~" || strings.HasPrefix(p, "~/") {
		if home, err := os.UserHomeDir(); err == nil {
			return filepath.Join(home, p[1:])
		}
	}
	return p
}

func envOr(cfg ToolCfg, key string) string {
	if cfg.Env != nil {
		if v, ok := cfg.Env[key]; ok && v != "" {
			return v
		}
	}
	return os.Getenv(key)
}

func jsonString(v any) string {
	if v == nil {
		return ""
	}
	if s, ok := v.(string); ok {
		return s
	}
	b, err := json.Marshal(v)
	if err != nil {
		return ""
	}
	return string(b)
}

const maxInlineDecodedBytes = 6 * 1024 * 1024

func buildDataMediaPart(rawOrURI, mimeHint, filename string) *sidekickv1.Part {
	if rawOrURI == "" {
		return nil
	}
	mime := mimeHint
	b64 := rawOrURI
	if strings.HasPrefix(rawOrURI, "data:") {
		comma := strings.IndexByte(rawOrURI, ',')
		if comma <= 5 {
			return nil
		}
		header := rawOrURI[5:comma]
		if !strings.Contains(header, ";base64") {
			return nil
		}
		if semi := strings.IndexByte(header, ';'); semi > 0 {
			mime = header[:semi]
		}
		b64 = rawOrURI[comma+1:]
	}
	if !strings.HasPrefix(mime, "image/") {
		return nil
	}
	decoded, err := base64.StdEncoding.DecodeString(strings.TrimSpace(b64))
	if err != nil || len(decoded) == 0 || len(decoded) > maxInlineDecodedBytes {
		return nil
	}
	sum := sha256.Sum256(decoded)
	mediaID := hex.EncodeToString(sum[:12])
	if filename == "" {
		ext := strings.TrimPrefix(mime, "image/")
		if ext == "jpeg" {
			ext = "jpg"
		}
		filename = "image." + ext
	}
	return &sidekickv1.Part{
		Kind: &sidekickv1.Part_Media{Media: &sidekickv1.MediaPart{
			MediaId:     mediaID,
			Kind:        sidekickv1.MediaKind_MEDIA_KIND_IMAGE,
			MimeType:    mime,
			Filename:    filename,
			SizeBytes:   uint64(len(decoded)),
			Sha256Plain: sum[:],
			Thumbnail:   decoded,
		}},
	}
}
