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

func TestEnrichMessagesAttachesWorkspaceApkAndCachesHash(t *testing.T) {
	ws := t.TempDir()
	outside := t.TempDir()

	apkDir := filepath.Join(ws, "app", "build")
	if err := os.MkdirAll(apkDir, 0o755); err != nil {
		t.Fatal(err)
	}
	apkPath := filepath.Join(apkDir, "app-release.apk")
	apkBytes := bytes.Repeat([]byte("PK\x03\x04sidekick-apk-"), 70000) // ~1.2 MiB to test >1 MiB chunking
	if err := os.WriteFile(apkPath, apkBytes, 0o600); err != nil {
		t.Fatal(err)
	}
	outsideApk := filepath.Join(outside, "evil.apk")
	if err := os.WriteFile(outsideApk, []byte("PK\x03\x04"), 0o600); err != nil {
		t.Fatal(err)
	}
	unsupportedBin := filepath.Join(ws, "raw.bin")
	if err := os.WriteFile(unsupportedBin, []byte{0x00, 0x01, 0x02}, 0o600); err != nil {
		t.Fatal(err)
	}

	store := NewMediaStore([]string{ws})
	msg := &sidekickv1.Message{
		Seq:  1,
		Role: sidekickv1.Role_ROLE_ASSISTANT,
		Parts: []*sidekickv1.Part{{
			Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{
				Text: "已打包 ![app-release.apk](file://" + apkPath + ")，忽略 [raw.bin](file://" + unsupportedBin + ")，越界文件 " + outsideApk,
			}},
		}},
	}

	// A plain prose link to an APK must stay a link: only `![…]` delivery creates a card.
	plain := &sidekickv1.Message{
		Seq:  2,
		Role: sidekickv1.Role_ROLE_ASSISTANT,
		Parts: []*sidekickv1.Part{{
			Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{
				Text: "安装包 [app-release.apk](file://" + apkPath + ")",
			}},
		}},
	}
	for _, p := range store.EnrichMessages(ws, []*sidekickv1.Message{plain})[0].Parts {
		if mp := p.GetMedia(); mp != nil {
			t.Fatalf("plain apk link must not produce a card, got %s", mp.Filename)
		}
	}

	enriched := store.EnrichMessages(ws, []*sidekickv1.Message{msg})
	var mediaPart *sidekickv1.MediaPart
	mediaCount := 0
	for _, p := range enriched[0].Parts {
		if mp := p.GetMedia(); mp != nil {
			mediaCount++
			mediaPart = mp
		}
	}
	if mediaCount != 1 || mediaPart == nil {
		t.Fatalf("expected 1 APK media part (ignoring .bin and outside apk), got %d", mediaCount)
	}
	if mediaPart.MimeType != "application/vnd.android.package-archive" || mediaPart.Filename != "app-release.apk" {
		t.Fatalf("unexpected APK metadata: mime=%q name=%q", mediaPart.MimeType, mediaPart.Filename)
	}

	// Verify 1 MiB chunking limit is allowed on GetChunk.
	resp, err := store.GetChunk(mediaPart.MediaId, 0, MaxMediaChunkBytes)
	if err != nil {
		t.Fatalf("GetChunk(1MiB): %v", err)
	}
	if len(resp.Data) != MaxMediaChunkBytes || resp.Eof {
		t.Fatalf("chunk 0 len=%d eof=%v, want %d/false", len(resp.Data), resp.Eof, MaxMediaChunkBytes)
	}

	// Second EnrichMessages call reuses cached stat hash.
	_ = store.EnrichMessages(ws, []*sidekickv1.Message{msg})
	store.mu.RLock()
	_, cached := store.statHashes[apkPath]
	store.mu.RUnlock()
	if !cached {
		t.Fatalf("expected statHashes to cache %s", apkPath)
	}
}

func TestEnrichMessagesPreservesInlineMediaOrder(t *testing.T) {
	ws := t.TempDir()
	imgPath := filepath.Join(ws, "a.png")
	if err := os.WriteFile(imgPath, makeSamplePNG(t, 120, 90), 0o644); err != nil {
		t.Fatal(err)
	}

	store := NewMediaStore([]string{ws})
	msg := &sidekickv1.Message{
		Seq:  1,
		Role: sidekickv1.Role_ROLE_ASSISTANT,
		Parts: []*sidekickv1.Part{
			{Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: "see ![a](a.png)"}}},
			{Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: "later text"}}},
		},
	}

	enriched := store.EnrichMessages(ws, []*sidekickv1.Message{msg})
	parts := enriched[0].Parts
	if len(parts) != 3 {
		t.Fatalf("expected 3 parts, got %d", len(parts))
	}
	if parts[0].GetText().GetText() != "see ![a](a.png)" {
		t.Fatalf("unexpected part[0]: %+v", parts[0])
	}
	if parts[1].GetMedia() == nil || parts[1].GetMedia().GetFilename() != "a.png" {
		t.Fatalf("expected inline media immediately after first text at part[1], got %+v", parts[1])
	}
	if parts[2].GetText().GetText() != "later text" {
		t.Fatalf("unexpected part[2]: %+v", parts[2])
	}
}

func TestEnrichLeavesWebAndDocumentLinksAsPlainLinks(t *testing.T) {
	ws := t.TempDir()
	htmlPath := filepath.Join(ws, "demo.html")
	svgPath := filepath.Join(ws, "chart.svg")
	pdfPath := filepath.Join(ws, "report.pdf")
	goPath := filepath.Join(ws, "main.go")
	_ = os.WriteFile(htmlPath, []byte("<h1>Hello</h1>"), 0o600)
	_ = os.WriteFile(svgPath, []byte("<svg><circle r='5'/></svg>"), 0o600)
	_ = os.WriteFile(pdfPath, []byte("%PDF-1.4\n"), 0o600)
	_ = os.WriteFile(goPath, []byte("package main\n"), 0o600)

	store := NewMediaStore([]string{ws})
	msg := &sidekickv1.Message{
		Seq:  1,
		Role: sidekickv1.Role_ROLE_ASSISTANT,
		Parts: []*sidekickv1.Part{{
			Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{
				Text: "网页 [demo.html](file://" + htmlPath + ")，矢量 [chart.svg](file://" + svgPath + ")，文档 [report.pdf](file://" + pdfPath + ")，忽略 [main.go](file://" + goPath + ")",
			}},
		}},
	}

	enriched := store.EnrichMessages(ws, []*sidekickv1.Message{msg})
	var got []string
	for _, p := range enriched[0].Parts {
		if mp := p.GetMedia(); mp != nil {
			got = append(got, mp.Filename+":"+mp.MimeType)
		}
	}
	if len(got) != 0 {
		t.Fatalf("web/code/document links must stay plain clickable links, got cards: %v", got)
	}

	// The same files sent with embed syntax ("deliver this to me") must become cards.
	sendMsg := &sidekickv1.Message{
		Seq:  2,
		Role: sidekickv1.Role_ROLE_ASSISTANT,
		Parts: []*sidekickv1.Part{{
			Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{
				Text: "发你两个文件：![demo.html](file://" + htmlPath + ") ![](file://" + goPath + ")",
			}},
		}},
	}
	sent := store.EnrichMessages(ws, []*sidekickv1.Message{sendMsg})
	var delivered []string
	for _, p := range sent[0].Parts {
		if mp := p.GetMedia(); mp != nil {
			delivered = append(delivered, mp.Filename)
		}
	}
	if len(delivered) != 2 || delivered[0] != "demo.html" || delivered[1] != "main.go" {
		t.Fatalf("expected embed syntax to deliver both files, got %v", delivered)
	}
}

func TestOrdinaryMediaLinksAreNotDeliveries(t *testing.T) {
	text := "[图](file:///tmp/a.png) [视频](file:///tmp/b.mp4) [录音](file:///tmp/c.wav)"
	if got := extractImageCandidates(text); len(got) != 0 {
		t.Fatalf("ordinary links generated media: %+v", got)
	}
	got := extractImageCandidates(text + " ![图](file:///tmp/a.png) /tmp/d.jpg")
	if len(got) != 2 || !got[0].deliver || got[0].path != "file:///tmp/a.png" || got[1].path != "/tmp/d.jpg" {
		t.Fatalf("expected explicit embed and bare path, got %+v", got)
	}
}
