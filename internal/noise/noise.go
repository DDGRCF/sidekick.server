// Package noise implements L2 Noise_XXpsk3_25519_ChaChaPoly_BLAKE2s (first pairing),
// Noise_KK_25519_ChaChaPoly_BLAKE2s (reconnects), chunk framing, and peer pinning.
package noise

import (
	"crypto/rand"
	"encoding/base64"
	"errors"
	"fmt"
	"io"
	"sync"

	flynnnoise "github.com/flynn/noise"
	"golang.org/x/crypto/curve25519"
)

const (
	// PacketXXpsk3 marks a Noise XXpsk3 handshake message.
	PacketXXpsk3 byte = 0x01
	// PacketKK marks a Noise KK handshake message.
	PacketKK byte = 0x02
	// PacketTransport marks an encrypted transport chunk.
	PacketTransport byte = 0x03
)

var (
	// ErrHandshakeIncomplete indicates transport encryption was attempted before handshake completion.
	ErrHandshakeIncomplete = errors.New("noise handshake incomplete")
	// ErrUnexpectedPacketType indicates an unexpected L2 envelope byte.
	ErrUnexpectedPacketType = errors.New("unexpected noise packet type")
)

// Suite is the Noise cipher suite shared by Go bridge and Android app.
var Suite = flynnnoise.NewCipherSuite(flynnnoise.DH25519, flynnnoise.CipherChaChaPoly, flynnnoise.HashBLAKE2s)

// DHKeyFromPrivate constructs a flynn/noise DHKey from a 32-byte X25519 private scalar.
func DHKeyFromPrivate(priv [32]byte) (flynnnoise.DHKey, error) {
	pub, err := curve25519.X25519(priv[:], curve25519.Basepoint)
	if err != nil {
		return flynnnoise.DHKey{}, err
	}
	privCopy := make([]byte, 32)
	copy(privCopy, priv[:])
	return flynnnoise.DHKey{Private: privCopy, Public: pub}, nil
}

// GeneratePSK generates a fresh 32-byte random preshared key.
func GeneratePSK() ([]byte, error) {
	psk := make([]byte, 32)
	if _, err := rand.Read(psk); err != nil {
		return nil, err
	}
	return psk, nil
}

// ZeroBytes overwrites b in memory.
func ZeroBytes(b []byte) {
	for i := range b {
		b[i] = 0
	}
}

// Session manages one Noise handshake and subsequent encrypted transport channel.
type Session struct {
	mu           sync.Mutex
	hs           *flynnnoise.HandshakeState
	packetType   byte
	initiator    bool
	sendCS       *flynnnoise.CipherState
	recvCS       *flynnnoise.CipherState
	remoteStatic []byte
	nextMsgID    uint64
	reasm        *Reassembler
	psk          []byte
}

// NewXXpsk3 initializes a Noise_XXpsk3_25519_ChaChaPoly_BLAKE2s session.
// If rnd is nil, crypto/rand.Reader is used.
func NewXXpsk3(initiator bool, staticKey flynnnoise.DHKey, psk []byte, rnd io.Reader) (*Session, error) {
	if len(psk) != 32 {
		return nil, errors.New("psk must be 32 bytes")
	}
	if rnd == nil {
		rnd = rand.Reader
	}
	pskCopy := append([]byte(nil), psk...)
	hs, err := flynnnoise.NewHandshakeState(flynnnoise.Config{
		CipherSuite:           Suite,
		Random:                rnd,
		Pattern:               flynnnoise.HandshakeXX,
		Initiator:             initiator,
		StaticKeypair:         staticKey,
		PresharedKey:          pskCopy,
		PresharedKeyPlacement: 3,
	})
	if err != nil {
		ZeroBytes(pskCopy)
		return nil, err
	}
	return &Session{
		hs:         hs,
		packetType: PacketXXpsk3,
		initiator:  initiator,
		reasm:      NewReassembler(),
		psk:        pskCopy,
	}, nil
}

// NewKK initializes a Noise_KK_25519_ChaChaPoly_BLAKE2s session against a pinned peer static key.
func NewKK(initiator bool, staticKey flynnnoise.DHKey, peerStatic []byte, rnd io.Reader) (*Session, error) {
	if len(peerStatic) != 32 {
		return nil, errors.New("peer static key must be 32 bytes")
	}
	if rnd == nil {
		rnd = rand.Reader
	}
	hs, err := flynnnoise.NewHandshakeState(flynnnoise.Config{
		CipherSuite:   Suite,
		Random:        rnd,
		Pattern:       flynnnoise.HandshakeKK,
		Initiator:     initiator,
		StaticKeypair: staticKey,
		PeerStatic:    append([]byte(nil), peerStatic...),
	})
	if err != nil {
		return nil, err
	}
	return &Session{
		hs:           hs,
		packetType:   PacketKK,
		initiator:    initiator,
		remoteStatic: append([]byte(nil), peerStatic...),
		reasm:        NewReassembler(),
	}, nil
}

// PacketType returns PacketXXpsk3 or PacketKK.
func (s *Session) PacketType() byte {
	return s.packetType
}

// IsReady returns true once the Noise handshake has completed.
func (s *Session) IsReady() bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.sendCS != nil && s.recvCS != nil
}

// RemoteStatic returns a copy of the remote peer's static X25519 public key.
func (s *Session) RemoteStatic() []byte {
	s.mu.Lock()
	defer s.mu.Unlock()
	return append([]byte(nil), s.remoteStatic...)
}

// RemoteStaticBase64 returns the base64-encoded remote static key.
func (s *Session) RemoteStaticBase64() string {
	return base64.StdEncoding.EncodeToString(s.RemoteStatic())
}

// WriteHandshake produces the next L2 handshake packet (prefixed with PacketXXpsk3 or PacketKK).
func (s *Session) WriteHandshake(payload []byte) ([]byte, bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.hs == nil {
		return nil, false, errors.New("handshake already finished")
	}
	msg, cs1, cs2, err := s.hs.WriteMessage([]byte{s.packetType}, payload)
	if err != nil {
		return nil, false, err
	}
	done := cs1 != nil && cs2 != nil
	if done {
		s.finishHandshake(cs1, cs2)
	}
	return msg, done, nil
}

// ReadHandshake consumes an L2 handshake packet and returns any embedded payload and completion status.
func (s *Session) ReadHandshake(packet []byte) ([]byte, bool, error) {
	if len(packet) < 1 {
		return nil, false, ErrUnexpectedPacketType
	}
	if packet[0] != s.packetType {
		return nil, false, fmt.Errorf("%w: got 0x%02x want 0x%02x", ErrUnexpectedPacketType, packet[0], s.packetType)
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.hs == nil {
		return nil, false, errors.New("handshake already finished")
	}
	payload, cs1, cs2, err := s.hs.ReadMessage(nil, packet[1:])
	if err != nil {
		return nil, false, err
	}
	done := cs1 != nil && cs2 != nil
	if done {
		s.finishHandshake(cs1, cs2)
	}
	return payload, done, nil
}

func (s *Session) finishHandshake(cs1, cs2 *flynnnoise.CipherState) {
	if s.initiator {
		s.sendCS = cs1
		s.recvCS = cs2
	} else {
		s.sendCS = cs2
		s.recvCS = cs1
	}
	if ps := s.hs.PeerStatic(); len(ps) > 0 {
		s.remoteStatic = append([]byte(nil), ps...)
	}
	ZeroBytes(s.psk)
	s.psk = nil
	s.hs = nil
}

// ChunkFrame allocates a transport msgID and splits frameBytes into plaintext L2 chunks
// without acquiring sendCS encryption yet, allowing callers to interleave per-chunk encryption
// and socket writes across frames of different priorities.
func (s *Session) ChunkFrame(frameBytes []byte) ([][]byte, error) {
	s.mu.Lock()
	if s.sendCS == nil {
		s.mu.Unlock()
		return nil, ErrHandshakeIncomplete
	}
	s.nextMsgID++
	msgID := s.nextMsgID
	s.mu.Unlock()
	return Chunk(msgID, frameBytes)
}

// EncryptChunk encrypts a single plaintext L2 chunk produced by ChunkFrame.
func (s *Session) EncryptChunk(plainChunk []byte) ([]byte, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.sendCS == nil {
		return nil, ErrHandshakeIncomplete
	}
	return s.sendCS.Encrypt([]byte{PacketTransport}, nil, plainChunk)
}

// EncryptFrame chunks and encrypts frameBytes into L2 transport packets (prefixed with PacketTransport).
func (s *Session) EncryptFrame(frameBytes []byte) ([][]byte, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.sendCS == nil {
		return nil, ErrHandshakeIncomplete
	}
	s.nextMsgID++
	chunks, err := Chunk(s.nextMsgID, frameBytes)
	if err != nil {
		return nil, err
	}
	packets := make([][]byte, 0, len(chunks))
	for _, ch := range chunks {
		pkt, err := s.sendCS.Encrypt([]byte{PacketTransport}, nil, ch)
		if err != nil {
			return nil, err
		}
		packets = append(packets, pkt)
	}
	return packets, nil
}

// DecryptChunk decrypts one L2 transport packet and feeds it to the reassembler.
// Returns (fullFrameBytes, true, nil) when the LAST chunk completes a frame.
func (s *Session) DecryptChunk(packet []byte) ([]byte, bool, error) {
	if len(packet) < 1 || packet[0] != PacketTransport {
		return nil, false, ErrUnexpectedPacketType
	}
	s.mu.Lock()
	recvCS := s.recvCS
	s.mu.Unlock()
	if recvCS == nil {
		return nil, false, ErrHandshakeIncomplete
	}
	plain, err := recvCS.Decrypt(nil, nil, packet[1:])
	if err != nil {
		return nil, false, err
	}
	return s.reasm.Feed(plain)
}
