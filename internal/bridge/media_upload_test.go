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
	"sync"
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

	chunkResp, err := store.GetChunk(entryShaID(sum[:]), 0, 0)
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

	// Cross-workspace chunk switch must be rejected even if target workspace has a symlinked attachments dir.
	wsA := t.TempDir()
	wsB := t.TempDir()
	outside := t.TempDir()
	if err := os.MkdirAll(filepath.Join(wsB, ".sidekick"), 0o750); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(outside, filepath.Join(wsB, ".sidekick", "attachments")); err != nil {
		t.Fatal(err)
	}
	ms := NewMediaStore([]string{wsA, wsB})
	part1 := []byte("hello ")
	part2 := []byte("world")
	full := append(append([]byte(nil), part1...), part2...)
	fullSum := sha256.Sum256(full)
	if _, err := ms.ReceiveUploadChunk("p1", wsA, &sidekickv1.UploadMediaRequest{
		UploadId:  "cross-ws",
		Kind:      sidekickv1.MediaKind_MEDIA_KIND_UNSPECIFIED,
		MimeType:  "text/plain",
		Filename:  "note.txt",
		TotalSize: uint64(len(full)),
		Offset:    0,
		Data:      part1,
	}); err != nil {
		t.Fatal(err)
	}
	if _, err := ms.ReceiveUploadChunk("p1", wsB, &sidekickv1.UploadMediaRequest{
		UploadId:    "cross-ws",
		Kind:        sidekickv1.MediaKind_MEDIA_KIND_UNSPECIFIED,
		MimeType:    "text/plain",
		Filename:    "note.txt",
		TotalSize:   uint64(len(full)),
		Offset:      uint64(len(part1)),
		Data:        part2,
		Eof:         true,
		Sha256Plain: fullSum[:],
	}); err == nil {
		t.Fatal("expected cross-workspace chunk swap to be rejected")
	}

	// Uploaded media must be retrievable via GetChunk using the canonical 24-char entryShaID(sum).
	okResp, err := ms.ReceiveUploadChunk("p1", wsA, &sidekickv1.UploadMediaRequest{
		UploadId:    "cache-id",
		Kind:        sidekickv1.MediaKind_MEDIA_KIND_UNSPECIFIED,
		MimeType:    "text/plain",
		Filename:    "cached.txt",
		TotalSize:   uint64(len(full)),
		Offset:      0,
		Data:        full,
		Eof:         true,
		Sha256Plain: fullSum[:],
	})
	if err != nil || !okResp.GetCommitted() {
		t.Fatalf("upload failed: %+v err=%v", okResp, err)
	}
	if _, err := ms.GetChunk(entryShaID(fullSum[:]), 0, 1024); err != nil {
		t.Fatalf("expected committed upload to be cached under 24-char entryShaID: %v", err)
	}

	// Concurrent uploads under -race must not race on uploadSession.updatedAt.
	var wg sync.WaitGroup
	for i := 0; i < 4; i++ {
		wg.Add(1)
		go func(idx int) {
			defer wg.Done()
			payload := []byte("concurrent-chunk-" + string(rune('a'+idx)))
			s := sha256.Sum256(payload)
			uid := "conc-" + string(rune('a'+idx))
			_, _ = ms.ReceiveUploadChunk("p1", wsA, &sidekickv1.UploadMediaRequest{
				UploadId:    uid,
				Kind:        sidekickv1.MediaKind_MEDIA_KIND_UNSPECIFIED,
				MimeType:    "text/plain",
				Filename:    uid + ".txt",
				TotalSize:   uint64(len(payload)),
				Offset:      0,
				Data:        payload,
				Eof:         true,
				Sha256Plain: s[:],
			})
		}(i)
	}
	wg.Wait()
}

func TestMediaStoreImageStatCacheReuse(t *testing.T) {
	ws := t.TempDir()
	imgPath := filepath.Join(ws, "cached.png")
	// Write a tiny valid 1x1 PNG.
	pngBytes := []byte{
		0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a,
		0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
		0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
		0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4, 0x89,
		0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54,
		0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01,
		0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00,
		0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
	}
	if err := os.WriteFile(imgPath, pngBytes, 0o600); err != nil {
		t.Fatal(err)
	}
	ms := NewMediaStore([]string{ws})
	msg := &sidekickv1.Message{
		Id:   "m1",
		Role: sidekickv1.Role_ROLE_ASSISTANT,
		Parts: []*sidekickv1.Part{
			{Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: "look: " + imgPath}}},
		},
	}
	out1 := ms.EnrichMessages(ws, []*sidekickv1.Message{msg})
	if len(out1) != 1 || len(out1[0].Parts) != 2 || out1[0].Parts[1].GetMedia() == nil {
		t.Fatalf("expected enriched image part, got %+v", out1)
	}
	ms.mu.RLock()
	_, statCached := ms.statHashes[imgPath]
	ms.mu.RUnlock()
	if !statCached {
		t.Fatal("expected image stat hash to be cached after first EnrichMessages")
	}

	out2 := ms.EnrichMessages(ws, []*sidekickv1.Message{msg})
	if len(out2) != 1 || len(out2[0].Parts) != 2 ||
		out2[0].Parts[1].GetMedia().GetMediaId() != out1[0].Parts[1].GetMedia().GetMediaId() {
		t.Fatalf("expected cached second EnrichMessages to match first: %+v", out2)
	}
}
