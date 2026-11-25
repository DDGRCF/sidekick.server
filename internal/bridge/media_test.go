package bridge

import (
	"bytes"
	"crypto/sha256"
	"image"
	"image/color"
	"image/png"
	"os"
	"path/filepath"
	"testing"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

func makeSamplePNG(t *testing.T, w, h int) []byte {
	t.Helper()
	img := image.NewRGBA(image.Rect(0, 0, w, h))
	for y := 0; y < h; y++ {
		for x := 0; x < w; x++ {
			img.SetRGBA(x, y, color.RGBA{R: uint8((x * 3) % 255), G: uint8((y * 5) % 255), B: 180, A: 255})
		}
	}
	var buf bytes.Buffer
	if err := png.Encode(&buf, img); err != nil {
		t.Fatalf("encode png: %v", err)
	}
	return buf.Bytes()
}

func TestMediaStoreWorkspaceExtractionAndChunking(t *testing.T) {
	ws := t.TempDir()
	outside := t.TempDir()

	wsImgDir := filepath.Join(ws, "out")
	if err := os.MkdirAll(wsImgDir, 0o755); err != nil {
		t.Fatal(err)
	}
	chartBytes := makeSamplePNG(t, 640, 480)
	chartPath := filepath.Join(wsImgDir, "chart.png")
	if err := os.WriteFile(chartPath, chartBytes, 0o644); err != nil {
		t.Fatal(err)
	}

	secretPath := filepath.Join(outside, "secret.png")
	if err := os.WriteFile(secretPath, makeSamplePNG(t, 64, 64), 0o644); err != nil {
		t.Fatal(err)
	}
	escapeLink := filepath.Join(wsImgDir, "escape.png")
	_ = os.Symlink(secretPath, escapeLink)

	store := NewMediaStore([]string{ws})
	msgs := []*sidekickv1.Message{
		{
			Seq:  1,
			Role: sidekickv1.Role_ROLE_ASSISTANT,
			Parts: []*sidekickv1.Part{
				{Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{
					Text: "Preview ready:\n![chart](out/chart.png)\nBlocked: ![secret](../" + filepath.Base(outside) + "/secret.png) and ![link](out/escape.png)",
				}}},
			},
		},
	}

	enriched := store.EnrichMessages(ws, msgs)
	if len(enriched) != 1 {
		t.Fatalf("expected 1 enriched message")
	}
	var mediaPart *sidekickv1.MediaPart
	mediaCount := 0
	for _, p := range enriched[0].Parts {
		if mp := p.GetMedia(); mp != nil {
			mediaCount++
			mediaPart = mp
		}
	}
	if mediaCount != 1 || mediaPart == nil {
		t.Fatalf("expected exactly 1 allowlisted media part, got %d", mediaCount)
	}
	if mediaPart.Width != 640 || mediaPart.Height != 480 {
		t.Fatalf("unexpected dimensions %dx%d", mediaPart.Width, mediaPart.Height)
	}
	if len(mediaPart.Thumbnail) == 0 || len(mediaPart.Thumbnail) > MaxThumbnailBytes {
		t.Fatalf("expected valid thumbnail <= %d bytes, got %d", MaxThumbnailBytes, len(mediaPart.Thumbnail))
	}

	// Verify chunked GetChunk assembly matches SHA-256 of original PNG.
	var reassembled []byte
	var offset uint64
	for {
		resp, err := store.GetChunk(mediaPart.MediaId, offset, 512)
		if err != nil {
			t.Fatalf("GetChunk failed: %v", err)
		}
		reassembled = append(reassembled, resp.Data...)
		if resp.Eof {
			break
		}
		offset = resp.NextOffset
	}
	gotSum := sha256.Sum256(reassembled)
	wantSum := sha256.Sum256(chartBytes)
	if !bytes.Equal(gotSum[:], wantSum[:]) || !bytes.Equal(reassembled, chartBytes) {
		t.Fatalf("reassembled PNG bytes mismatch")
	}
}
