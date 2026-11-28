package bridge

import (
	"bytes"
	"image"
	"image/color"
	"image/png"
	"os"
	"path/filepath"
	"strings"

	"github.com/boombuler/barcode/qr"
)

// RenderASCIIQR encodes payload as a terminal-printable UTF-8 half-block QR code.
func RenderASCIIQR(payload string) (string, error) {
	code, err := qr.Encode(payload, qr.M, qr.Auto)
	if err != nil {
		return "", err
	}
	bounds := code.Bounds()
	var sb strings.Builder
	// 4-module quiet zone border per QR specification.
	w := bounds.Dx()
	quiet := strings.Repeat(" ", w+8)
	sb.WriteString(quiet + "\n")
	sb.WriteString(quiet + "\n")
	for y := bounds.Min.Y; y < bounds.Max.Y; y += 2 {
		sb.WriteString("    ")
		for x := bounds.Min.X; x < bounds.Max.X; x++ {
			r1, _, _, _ := code.At(x, y).RGBA()
			top := r1 == 0
			bot := false
			if y+1 < bounds.Max.Y {
				r2, _, _, _ := code.At(x, y+1).RGBA()
				bot = r2 == 0
			}
			switch {
			case top && bot:
				sb.WriteRune('█')
			case top && !bot:
				sb.WriteRune('▀')
			case !top && bot:
				sb.WriteRune('▄')
			default:
				sb.WriteRune(' ')
			}
		}
		sb.WriteString("    \n")
	}
	sb.WriteString(quiet + "\n")
	sb.WriteString(quiet + "\n")
	return sb.String(), nil
}

// WriteQRPNG writes a crisp black-on-white PNG QR image for payload at path (mode 0600).
func WriteQRPNG(path, payload string) error {
	code, err := qr.Encode(payload, qr.M, qr.Auto)
	if err != nil {
		return err
	}
	bounds := code.Bounds()
	const scale = 10
	const border = 4
	imgW := (bounds.Dx() + border*2) * scale
	imgH := (bounds.Dy() + border*2) * scale
	img := image.NewGray(image.Rect(0, 0, imgW, imgH))
	for py := 0; py < imgH; py++ {
		for px := 0; px < imgW; px++ {
			img.SetGray(px, py, color.Gray{Y: 255})
		}
	}
	for y := bounds.Min.Y; y < bounds.Max.Y; y++ {
		for x := bounds.Min.X; x < bounds.Max.X; x++ {
			r, _, _, _ := code.At(x, y).RGBA()
			if r != 0 {
				continue
			}
			x0 := (x - bounds.Min.X + border) * scale
			y0 := (y - bounds.Min.Y + border) * scale
			for dy := 0; dy < scale; dy++ {
				for dx := 0; dx < scale; dx++ {
					img.SetGray(x0+dx, y0+dy, color.Gray{Y: 0})
				}
			}
		}
	}
	var buf bytes.Buffer
	if err := png.Encode(&buf, img); err != nil {
		return err
	}
	if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
		return err
	}
	return os.WriteFile(path, buf.Bytes(), 0o600)
}
