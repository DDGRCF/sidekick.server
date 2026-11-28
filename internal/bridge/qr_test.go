package bridge

import (
	"bytes"
	"image/png"
	"os"
	"path/filepath"
	"testing"
)

func TestRenderASCIIQRAndWriteQRPNG(t *testing.T) {
	payload := `{"v":1,"relay":"ws://127.0.0.1:18090","eid":"e1","pk":"pk1","psk":"psk1"}`
	ascii, err := RenderASCIIQR(payload)
	if err != nil || ascii == "" {
		t.Fatalf("RenderASCIIQR failed: err=%v len=%d", err, len(ascii))
	}
	outPath := filepath.Join(t.TempDir(), "enroll-qr.png")
	if err := WriteQRPNG(outPath, payload); err != nil {
		t.Fatalf("WriteQRPNG failed: %v", err)
	}
	data, err := os.ReadFile(outPath)
	if err != nil {
		t.Fatalf("os.ReadFile failed: %v", err)
	}
	img, err := png.Decode(bytes.NewReader(data))
	if err != nil {
		t.Fatalf("png.Decode failed: %v", err)
	}
	if img.Bounds().Dx() < 200 || img.Bounds().Dx() != img.Bounds().Dy() {
		t.Fatalf("unexpected PNG bounds: %v", img.Bounds())
	}
}
