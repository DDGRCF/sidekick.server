package noise

import (
	"encoding/binary"
	"errors"
	"fmt"
	"sync"
)

const (
	// ChunkHeaderLen is the 9-byte L2 chunk header: u48 msg_id | u8 flags | u15 chunk_len.
	ChunkHeaderLen = 9
	// MaxChunkPayload is the maximum plaintext chunk payload per Noise transport message.
	MaxChunkPayload = 60000
	// MaxFrameSize is the 8 MiB reassembly cap for a single L3 Frame.
	MaxFrameSize = 8 * 1024 * 1024
	// FlagLast indicates the final chunk of a message.
	FlagLast byte = 0x01
)

var (
	// ErrFrameTooLarge indicates a frame exceeds the 8 MiB limit.
	ErrFrameTooLarge = errors.New("frame exceeds 8 MiB limit")
	// ErrMalformedChunk indicates an invalid L2 chunk header or length.
	ErrMalformedChunk = errors.New("malformed l2 chunk")
)

// Chunk splits data into one or more L2 chunks, each <= ChunkHeaderLen + MaxChunkPayload bytes.
func Chunk(msgID uint64, data []byte) ([][]byte, error) {
	if len(data) > MaxFrameSize {
		return nil, ErrFrameTooLarge
	}
	if len(data) == 0 {
		pkt := make([]byte, ChunkHeaderLen)
		encodeHeader(pkt, msgID, FlagLast, 0)
		return [][]byte{pkt}, nil
	}
	nChunks := (len(data) + MaxChunkPayload - 1) / MaxChunkPayload
	out := make([][]byte, 0, nChunks)
	for off := 0; off < len(data); off += MaxChunkPayload {
		end := off + MaxChunkPayload
		last := false
		if end >= len(data) {
			end = len(data)
			last = true
		}
		seg := data[off:end]
		pkt := make([]byte, ChunkHeaderLen+len(seg))
		var flags byte
		if last {
			flags = FlagLast
		}
		encodeHeader(pkt, msgID, flags, len(seg))
		copy(pkt[ChunkHeaderLen:], seg)
		out = append(out, pkt)
	}
	return out, nil
}

func encodeHeader(dst []byte, msgID uint64, flags byte, chunkLen int) {
	dst[0] = byte(msgID >> 40)
	dst[1] = byte(msgID >> 32)
	dst[2] = byte(msgID >> 24)
	dst[3] = byte(msgID >> 16)
	dst[4] = byte(msgID >> 8)
	dst[5] = byte(msgID)
	dst[6] = flags
	binary.BigEndian.PutUint16(dst[7:9], uint16(chunkLen))
}

func decodeHeader(src []byte) (msgID uint64, flags byte, chunkLen int, err error) {
	if len(src) < ChunkHeaderLen {
		return 0, 0, 0, ErrMalformedChunk
	}
	msgID = uint64(src[0])<<40 |
		uint64(src[1])<<32 |
		uint64(src[2])<<24 |
		uint64(src[3])<<16 |
		uint64(src[4])<<8 |
		uint64(src[5])
	flags = src[6]
	chunkLen = int(binary.BigEndian.Uint16(src[7:9]))
	if chunkLen > MaxChunkPayload || ChunkHeaderLen+chunkLen != len(src) {
		return 0, 0, 0, fmt.Errorf("%w: length mismatch (%d vs %d)", ErrMalformedChunk, chunkLen, len(src)-ChunkHeaderLen)
	}
	return msgID, flags, chunkLen, nil
}

type partialMsg struct {
	buf []byte
}

// Reassembler reconstructs L3 Frames from L2 chunks, enforcing MaxFrameSize.
type Reassembler struct {
	mu      sync.Mutex
	pending map[uint64]*partialMsg
}

// NewReassembler creates a Reassembler.
func NewReassembler() *Reassembler {
	return &Reassembler{
		pending: make(map[uint64]*partialMsg),
	}
}

// Feed consumes one decrypted L2 chunk. When the LAST chunk arrives, it returns
// the complete reassembled frame bytes and complete=true.
func (r *Reassembler) Feed(chunk []byte) ([]byte, bool, error) {
	msgID, flags, _, err := decodeHeader(chunk)
	if err != nil {
		return nil, false, err
	}
	payload := chunk[ChunkHeaderLen:]

	r.mu.Lock()
	defer r.mu.Unlock()

	p := r.pending[msgID]
	if p == nil {
		if len(r.pending) >= 64 {
			// Evict arbitrary oldest/excess partial state to bound memory.
			for k := range r.pending {
				delete(r.pending, k)
				break
			}
		}
		p = &partialMsg{}
		r.pending[msgID] = p
	}
	if len(p.buf)+len(payload) > MaxFrameSize {
		delete(r.pending, msgID)
		return nil, false, ErrFrameTooLarge
	}
	p.buf = append(p.buf, payload...)
	if flags&FlagLast != 0 {
		full := p.buf
		delete(r.pending, msgID)
		return full, true, nil
	}
	return nil, false, nil
}
