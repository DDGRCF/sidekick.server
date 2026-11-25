package bridge

import (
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
	// 2-pixel quiet zone border.
	w := bounds.Dx()
	quiet := strings.Repeat(" ", w+4)
	sb.WriteString(quiet + "\n")
	for y := bounds.Min.Y; y < bounds.Max.Y; y += 2 {
		sb.WriteString("  ")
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
		sb.WriteString("  \n")
	}
	sb.WriteString(quiet + "\n")
	return sb.String(), nil
}
