package bridge

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/config"
	"github.com/DDGRCF/sidekick.server/internal/sid"
)

func TestMediaStoreVideoAudioExtractionAndDiskChunking(t *testing.T) {
	ws := t.TempDir()

	videoPayload := bytes.Repeat([]byte("MP4-CHUNK-TEST-DATA-"), 30*1024) // 600 KiB > 1 default chunk
	videoPath := filepath.Join(ws, "repro.mp4")
	if err := os.WriteFile(videoPath, videoPayload, 0o600); err != nil {
		t.Fatal(err)
	}
	audioPayload := []byte("M4A-SAMPLE-AUDIO-BYTES")
	audioPath := filepath.Join(ws, "voice.m4a")
	if err := os.WriteFile(audioPath, audioPayload, 0o600); err != nil {
		t.Fatal(err)
	}

	store := NewMediaStore([]string{ws})
	msgs := []*sidekickv1.Message{
		{
			Seq:  1,
			Role: sidekickv1.Role_ROLE_ASSISTANT,
			Parts: []*sidekickv1.Part{
				{Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{
					Text: "Attached `./repro.mp4` and `./voice.m4a` for review.",
				}}},
			},
		},
	}

	enriched := store.EnrichMessages(ws, msgs)
	var videoPart, audioPart *sidekickv1.MediaPart
	for _, p := range enriched[0].Parts {
		mp := p.GetMedia()
		if mp == nil {
			continue
		}
		switch mp.Kind {
		case sidekickv1.MediaKind_MEDIA_KIND_VIDEO:
			videoPart = mp
		case sidekickv1.MediaKind_MEDIA_KIND_AUDIO:
			audioPart = mp
		}
	}
	if videoPart == nil || videoPart.MimeType != "video/mp4" || videoPart.SizeBytes != uint64(len(videoPayload)) {
		t.Fatalf("unexpected video part: %+v", videoPart)
	}
	if audioPart == nil || audioPart.MimeType != "audio/mp4" || audioPart.SizeBytes != uint64(len(audioPayload)) {
		t.Fatalf("unexpected audio part: %+v", audioPart)
	}

	var reassembled []byte
	var offset uint64
	chunks := 0
	for {
		resp, err := store.GetChunk(videoPart.MediaId, offset, DefaultMediaChunkBytes)
		if err != nil {
			t.Fatalf("GetChunk(%d): %v", offset, err)
		}
		reassembled = append(reassembled, resp.Data...)
		chunks++
		if resp.Eof {
			break
		}
		offset = resp.NextOffset
	}
	if chunks < 2 {
		t.Fatalf("expected multi-chunk read for %d byte video, got %d chunks", len(videoPayload), chunks)
	}
	if !bytes.Equal(reassembled, videoPayload) {
		t.Fatalf("reassembled video mismatch: got %d bytes, want %d", len(reassembled), len(videoPayload))
	}
}

func TestMediaStoreUploadChunkedCommitsAndWritesGitignore(t *testing.T) {
	ws := t.TempDir()
	store := NewMediaStore([]string{ws})

	payload := bytes.Repeat([]byte("UPLOAD-VIDEO-STREAM-"), 18*1024) // 360 KiB -> 2 chunks
	sum := sha256.Sum256(payload)
	split := DefaultMediaChunkBytes

	resp1, err := store.ReceiveUploadChunk("phone-1", ws, &sidekickv1.UploadMediaRequest{
		UploadId:  "up-1",
		SessionId: "sess-1",
		Kind:      sidekickv1.MediaKind_MEDIA_KIND_VIDEO,
		MimeType:  "video/mp4",
		Filename:  "../../screen/bug repro.mp4",
		TotalSize: uint64(len(payload)),
		Offset:    0,
		Data:      payload[:split],
		Eof:       false,
	})
	if err != nil {
		t.Fatalf("chunk 1 failed: %v", err)
	}
	if resp1.Committed || resp1.NextOffset != uint64(split) {
		t.Fatalf("unexpected chunk 1 response: %+v", resp1)
	}

	resp2, err := store.ReceiveUploadChunk("phone-1", ws, &sidekickv1.UploadMediaRequest{
		UploadId:    "up-1",
		SessionId:   "sess-1",
		Kind:        sidekickv1.MediaKind_MEDIA_KIND_VIDEO,
		MimeType:    "video/mp4",
		Filename:    "../../screen/bug repro.mp4",
		TotalSize:   uint64(len(payload)),
		Offset:      uint64(split),
		Data:        payload[split:],
		Eof:         true,
		Sha256Plain: sum[:],
	})
	if err != nil {
		t.Fatalf("chunk 2 failed: %v", err)
	}
	if !resp2.Committed {
		t.Fatalf("expected committed response, got %+v", resp2)
	}
	sha12 := hex.EncodeToString(sum[:])[:12]
	wantRel := ".sidekick/attachments/" + sha12 + "_bug repro.mp4"
	if resp2.RelPath != wantRel {
		t.Fatalf("RelPath = %q, want %q", resp2.RelPath, wantRel)
	}

	committedBytes, err := os.ReadFile(filepath.Join(ws, filepath.FromSlash(resp2.RelPath)))
	if err != nil {
		t.Fatalf("read committed file: %v", err)
	}
	if !bytes.Equal(committedBytes, payload) {
		t.Fatalf("committed file mismatch: got %d bytes, want %d", len(committedBytes), len(payload))
	}

	gi, err := os.ReadFile(filepath.Join(ws, ".sidekick", "attachments", ".gitignore"))
	if err != nil || string(gi) != "*\n!.gitignore\n" {
		t.Fatalf("unexpected .gitignore: %q err=%v", string(gi), err)
	}

	chunkResp, err := store.GetChunk(sha12, 0, 0)
	if err != nil || len(chunkResp.Data) == 0 {
		t.Fatalf("expected uploaded file to be readable via GetChunk: err=%v", err)
	}
}

func TestMediaStoreUploadRejections(t *testing.T) {
	ws := t.TempDir()
	store := NewMediaStore([]string{ws})

	t.Run("sha256 mismatch cleans staged temp file", func(t *testing.T) {
		data := []byte("bad-hash-audio")
		badSum := make([]byte, 32)
		_, err := store.ReceiveUploadChunk("phone-1", ws, &sidekickv1.UploadMediaRequest{
			UploadId:    "up-bad-sha",
			SessionId:   "s1",
			Kind:        sidekickv1.MediaKind_MEDIA_KIND_AUDIO,
			MimeType:    "audio/ogg",
			Filename:    "voice.ogg",
			TotalSize:   uint64(len(data)),
			Offset:      0,
			Data:        data,
			Eof:         true,
			Sha256Plain: badSum,
		})
		if err == nil {
			t.Fatal("expected sha256 mismatch error")
		}
		entries, _ := os.ReadDir(filepath.Join(ws, ".sidekick", "attachments"))
		for _, e := range entries {
			if strings.HasPrefix(e.Name(), ".upload-") {
				t.Fatalf("leftover staged upload file: %s", e.Name())
			}
		}
	})

	t.Run("oversize rejected", func(t *testing.T) {
		_, err := store.ReceiveUploadChunk("phone-1", ws, &sidekickv1.UploadMediaRequest{
			UploadId:  "up-big",
			SessionId: "s1",
			Kind:      sidekickv1.MediaKind_MEDIA_KIND_VIDEO,
			MimeType:  "video/mp4",
			Filename:  "big.mp4",
			TotalSize: MaxUploadMediaBytes + 1,
			Offset:    0,
			Data:      []byte("x"),
		})
		if err == nil {
			t.Fatal("expected oversize rejection")
		}
	})

	t.Run("symlink escape rejected", func(t *testing.T) {
		escapeRoot := t.TempDir()
		outside := t.TempDir()
		if err := os.MkdirAll(filepath.Join(escapeRoot, ".sidekick"), 0o750); err != nil {
			t.Fatal(err)
		}
		if err := os.Symlink(outside, filepath.Join(escapeRoot, ".sidekick", "attachments")); err != nil {
			t.Fatal(err)
		}
		_, err := store.ReceiveUploadChunk("phone-1", escapeRoot, &sidekickv1.UploadMediaRequest{
			UploadId:  "up-sym",
			SessionId: "s1",
			Kind:      sidekickv1.MediaKind_MEDIA_KIND_AUDIO,
			MimeType:  "audio/wav",
			Filename:  "a.wav",
			TotalSize: 4,
			Offset:    0,
			Data:      []byte("RIFF"),
		})
		if err == nil {
			t.Fatal("expected symlink escape rejection")
		}
	})
}

func writeTestStateJSON(t *testing.T, stateDir, tool, cwd string) string {
	t.Helper()
	key, err := sid.SID(tool, cwd, "")
	if err != nil {
		t.Fatal(err)
	}
	raw, err := json.Marshal(map[string]string{
		"tool": tool,
		"cwd":  cwd,
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(stateDir, key+".json"), raw, 0o600); err != nil {
		t.Fatal(err)
	}
	return key
}

func TestServiceUploadMediaAllowlist(t *testing.T) {
	wsAllowed := t.TempDir()
	wsDenied := t.TempDir()
	stateDir := t.TempDir()

	cfg := config.BridgeConfig{
		Workspaces: []string{wsAllowed},
		StateDir:   stateDir,
		AuditLog:   filepath.Join(t.TempDir(), "audit.jsonl"),
	}
	svc, err := NewService(cfg)
	if err != nil {
		t.Fatal(err)
	}

	deniedSID := writeTestStateJSON(t, stateDir, "codex", wsDenied)

	data := []byte("audio-bytes")
	sum := sha256.Sum256(data)
	_, err = svc.UploadMedia(context.Background(), "phone-1", &sidekickv1.UploadMediaRequest{
		UploadId:    "up-denied",
		SessionId:   deniedSID,
		Kind:        sidekickv1.MediaKind_MEDIA_KIND_AUDIO,
		MimeType:    "audio/wav",
		Filename:    "a.wav",
		TotalSize:   uint64(len(data)),
		Offset:      0,
		Data:        data,
		Eof:         true,
		Sha256Plain: sum[:],
	})
	if err == nil {
		t.Fatal("expected non-allowlisted workspace to be denied")
	}

	allowedSID := writeTestStateJSON(t, stateDir, "codex", wsAllowed)
	resp, err := svc.UploadMedia(context.Background(), "phone-1", &sidekickv1.UploadMediaRequest{
		UploadId:    "up-ok",
		SessionId:   allowedSID,
		Kind:        sidekickv1.MediaKind_MEDIA_KIND_AUDIO,
		MimeType:    "audio/wav",
		Filename:    "note.wav",
		TotalSize:   uint64(len(data)),
		Offset:      0,
		Data:        data,
		Eof:         true,
		Sha256Plain: sum[:],
	})
	if err != nil || !resp.GetCommitted() {
		t.Fatalf("expected allowlisted upload to succeed, got resp=%+v err=%v", resp, err)
	}

	pdfData := []byte("%PDF-1.4\nhello world")
	pdfSum := sha256.Sum256(pdfData)
	pdfResp, err := svc.UploadMedia(context.Background(), "phone-1", &sidekickv1.UploadMediaRequest{
		UploadId:    "up-pdf",
		SessionId:   allowedSID,
		Kind:        sidekickv1.MediaKind_MEDIA_KIND_UNSPECIFIED,
		MimeType:    "application/pdf",
		Filename:    "需求文档.pdf",
		TotalSize:   uint64(len(pdfData)),
		Offset:      0,
		Data:        pdfData,
		Eof:         true,
		Sha256Plain: pdfSum[:],
	})
	if err != nil || !pdfResp.GetCommitted() || !strings.HasSuffix(pdfResp.GetRelPath(), "_需求文档.pdf") {
		t.Fatalf("expected regular PDF upload to commit, got resp=%+v err=%v", pdfResp, err)
	}
}
