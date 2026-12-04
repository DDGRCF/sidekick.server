package relayclient

import (
	"bytes"
	"compress/gzip"
	"errors"
	"io"
	"strings"
	"sync"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/noise"
	"google.golang.org/protobuf/proto"
)

const wireCompressThreshold = 1024

var (
	errDecompressedTooLarge = errors.New("decompressed frame exceeds max frame size")
	gzipWriterPool          = sync.Pool{
		New: func() any {
			w, _ := gzip.NewWriterLevel(io.Discard, gzip.BestSpeed)
			return w
		},
	}
	gzipReaderPool sync.Pool
)

func shouldSkipWireCompression(frame *sidekickv1.Frame) bool {
	resp := frame.GetMedia_()
	if resp == nil {
		return false
	}
	mime := strings.ToLower(strings.TrimSpace(resp.GetMimeType()))
	switch {
	case mime == "application/vnd.android.package-archive",
		mime == "application/zip",
		mime == "application/gzip",
		mime == "application/x-7z-compressed",
		strings.HasPrefix(mime, "image/"),
		strings.HasPrefix(mime, "video/"),
		strings.HasPrefix(mime, "audio/"):
		return true
	default:
		return false
	}
}

// MarshalFrameWire marshals frame to protobuf and transparently gzip-compresses
// payloads >= wireCompressThreshold when doing so shrinks the wire size.
// Gzip streams always start with magic bytes 0x1f 0x8b whereas serialized
// protobuf Frame messages never do (field 1 tag is 0x08), so receivers can
// auto-detect compressed vs raw frames with zero protocol version bump.
func MarshalFrameWire(frame *sidekickv1.Frame) ([]byte, error) {
	if frame.Version == sidekickv1.ProtocolVersion_PROTOCOL_VERSION_UNSPECIFIED {
		frame.Version = sidekickv1.ProtocolVersion_PROTOCOL_VERSION_2
	}
	raw, err := proto.Marshal(frame)
	if err != nil {
		return nil, err
	}
	if len(raw) < wireCompressThreshold || shouldSkipWireCompression(frame) {
		return raw, nil
	}

	var buf bytes.Buffer
	buf.Grow(len(raw) / 2)
	gw := gzipWriterPool.Get().(*gzip.Writer)
	gw.Reset(&buf)
	_, wErr := gw.Write(raw)
	cErr := gw.Close()
	gw.Reset(io.Discard)
	gzipWriterPool.Put(gw)
	if wErr == nil && cErr == nil && buf.Len() < len(raw) {
		return buf.Bytes(), nil
	}
	return raw, nil
}

// UnmarshalFrameWire transparently gunzips gzip-encoded L3 payloads before
// protobuf unmarshaling, while remaining 100% compatible with raw protobuf frames.
func UnmarshalFrameWire(raw []byte, out *sidekickv1.Frame) error {
	payload := raw
	if len(raw) >= 2 && raw[0] == 0x1f && raw[1] == 0x8b {
		var gr *gzip.Reader
		if pooled := gzipReaderPool.Get(); pooled != nil {
			gr = pooled.(*gzip.Reader)
			if err := gr.Reset(bytes.NewReader(raw)); err != nil {
				_ = gr.Close()
				return err
			}
		} else {
			var err error
			gr, err = gzip.NewReader(bytes.NewReader(raw))
			if err != nil {
				return err
			}
		}
		decompressed, rErr := io.ReadAll(io.LimitReader(gr, noise.MaxFrameSize+1))
		cErr := gr.Close()
		gzipReaderPool.Put(gr)
		if rErr != nil {
			return rErr
		}
		if cErr != nil {
			return cErr
		}
		if len(decompressed) > noise.MaxFrameSize {
			return errDecompressedTooLarge
		}
		payload = decompressed
	}
	return proto.Unmarshal(payload, out)
}
