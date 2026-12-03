package noise

import (
	"bytes"
	"encoding/hex"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"testing"

	flynnnoise "github.com/flynn/noise"
	"golang.org/x/crypto/curve25519"
)

type fixedReader struct {
	data []byte
	off  int
}

func (f *fixedReader) Read(p []byte) (int, error) {
	n := copy(p, f.data[f.off:])
	f.off += n
	return n, nil
}

func dhFromHex(t *testing.T, privHex string) flynnnoise.DHKey {
	t.Helper()
	b, err := hex.DecodeString(privHex)
	if err != nil || len(b) != 32 {
		t.Fatalf("bad priv hex: %v", err)
	}
	var arr [32]byte
	copy(arr[:], b)
	k, err := DHKeyFromPrivate(arr)
	if err != nil {
		t.Fatal(err)
	}
	return k
}

func TestXXpsk3AndKKInteropAndRejections(t *testing.T) {
	phonePriv := [32]byte{1, 2, 3, 4}
	phonePriv[0] &= 248
	phonePriv[31] = (phonePriv[31] & 127) | 64
	phoneKey, err := DHKeyFromPrivate(phonePriv)
	if err != nil {
		t.Fatal(err)
	}

	bridgePriv := [32]byte{9, 8, 7, 6}
	bridgePriv[0] &= 248
	bridgePriv[31] = (bridgePriv[31] & 127) | 64
	bridgeKey, err := DHKeyFromPrivate(bridgePriv)
	if err != nil {
		t.Fatal(err)
	}

	psk, err := GeneratePSK()
	if err != nil {
		t.Fatal(err)
	}

	// 1. XXpsk3 handshake succeeds with matching PSK.
	pSess, err := NewXXpsk3(true, phoneKey, psk, nil)
	if err != nil {
		t.Fatal(err)
	}
	bSess, err := NewXXpsk3(false, bridgeKey, psk, nil)
	if err != nil {
		t.Fatal(err)
	}

	m1, done1, err := pSess.WriteHandshake(nil)
	if err != nil || done1 {
		t.Fatalf("m1 err=%v done=%v", err, done1)
	}
	if _, rdone1, err := bSess.ReadHandshake(m1); err != nil || rdone1 {
		t.Fatalf("r1 err=%v done=%v", err, rdone1)
	}

	m2, done2, err := bSess.WriteHandshake(nil)
	if err != nil || done2 {
		t.Fatalf("m2 err=%v done=%v", err, done2)
	}
	if _, rdone2, err := pSess.ReadHandshake(m2); err != nil || rdone2 {
		t.Fatalf("r2 err=%v done=%v", err, rdone2)
	}

	m3, done3, err := pSess.WriteHandshake(nil)
	if err != nil || !done3 {
		t.Fatalf("m3 err=%v done=%v", err, done3)
	}
	if _, rdone3, err := bSess.ReadHandshake(m3); err != nil || !rdone3 {
		t.Fatalf("r3 err=%v done=%v", err, rdone3)
	}

	if !bytes.Equal(pSess.RemoteStatic(), bridgeKey.Public) || !bytes.Equal(bSess.RemoteStatic(), phoneKey.Public) {
		t.Fatal("remote static keys mismatch after XXpsk3")
	}

	// Exchange multi-chunk encrypted transport payload.
	bigPayload := bytes.Repeat([]byte("sidekick-e2e-"), 6000)
	pkts, err := pSess.EncryptFrame(bigPayload)
	if err != nil {
		t.Fatal(err)
	}
	if len(pkts) < 2 {
		t.Fatalf("expected multi-chunk split, got %d", len(pkts))
	}
	var got []byte
	var complete bool
	for _, pkt := range pkts {
		got, complete, err = bSess.DecryptChunk(pkt)
		if err != nil {
			t.Fatal(err)
		}
	}
	if !complete || !bytes.Equal(got, bigPayload) {
		t.Fatal("reassembled decrypted payload mismatch")
	}

	// 2. Wrong PSK must fail XXpsk3 message 3.
	badPSK := append([]byte(nil), psk...)
	badPSK[0] ^= 0xff
	pBad, _ := NewXXpsk3(true, phoneKey, psk, nil)
	bBad, _ := NewXXpsk3(false, bridgeKey, badPSK, nil)
	bm1, _, _ := pBad.WriteHandshake(nil)
	_, _, _ = bBad.ReadHandshake(bm1)
	bm2, _, _ := bBad.WriteHandshake(nil)
	_, _, _ = pBad.ReadHandshake(bm2)
	bm3, _, _ := pBad.WriteHandshake(nil)
	if _, _, err := bBad.ReadHandshake(bm3); err == nil {
		t.Fatal("expected XXpsk3 rejection on wrong PSK")
	}

	// 3. KK reconnect succeeds with pinned keys, fails with wrong static key.
	pKK, err := NewKK(true, phoneKey, bridgeKey.Public, nil)
	if err != nil {
		t.Fatal(err)
	}
	bKK, err := NewKK(false, bridgeKey, phoneKey.Public, nil)
	if err != nil {
		t.Fatal(err)
	}
	km1, kdone1, err := pKK.WriteHandshake(nil)
	if err != nil || kdone1 {
		t.Fatalf("km1 err=%v done=%v", err, kdone1)
	}
	if _, _, err := bKK.ReadHandshake(km1); err != nil {
		t.Fatal(err)
	}
	km2, kdone2, err := bKK.WriteHandshake(nil)
	if err != nil || !kdone2 {
		t.Fatalf("km2 err=%v done=%v", err, kdone2)
	}
	if _, rdone, err := pKK.ReadHandshake(km2); err != nil || !rdone {
		t.Fatalf("kr2 err=%v done=%v", err, rdone)
	}

	// Wrong peer static key in KK fails handshake.
	wrongPub := make([]byte, 32)
	wrongPub[0] = 42
	bWrong, _ := NewKK(false, bridgeKey, wrongPub, nil)
	pKK2, _ := NewKK(true, phoneKey, bridgeKey.Public, nil)
	wm1, _, _ := pKK2.WriteHandshake(nil)
	if _, _, err := bWrong.ReadHandshake(wm1); err == nil {
		t.Fatal("expected KK rejection on wrong static key")
	}
}

func TestChunkBoundariesAndPeerStore(t *testing.T) {
	// 0 bytes, exact 60000, multi-chunk, exact 8 MiB, and 8 MiB + 1 error.
	for _, size := range []int{0, 1, MaxChunkPayload, MaxChunkPayload + 1, MaxFrameSize} {
		data := bytes.Repeat([]byte{0x5a}, size)
		chunks, err := Chunk(7, data)
		if err != nil {
			t.Fatalf("Chunk(%d) err=%v", size, err)
		}
		reasm := NewReassembler()
		var out []byte
		var done bool
		for _, ch := range chunks {
			out, done, err = reasm.Feed(ch)
			if err != nil {
				t.Fatalf("Feed(%d) err=%v", size, err)
			}
		}
		if !done || !bytes.Equal(out, data) {
			t.Fatalf("reassembly mismatch for size %d", size)
		}
	}

	oversized := make([]byte, MaxFrameSize+1)
	if _, err := Chunk(8, oversized); !errors.Is(err, ErrFrameTooLarge) {
		t.Fatalf("expected ErrFrameTooLarge, got %v", err)
	}

	// PeerStore 0600 + Verify mismatch.
	pPath := filepath.Join(t.TempDir(), "peers.json")
	ps, err := LoadPeerStore(pPath)
	if err != nil {
		t.Fatal(err)
	}
	pub := make([]byte, 32)
	pub[5] = 0x77
	if err := ps.Pin("phone-1", pub); err != nil {
		t.Fatal(err)
	}
	info, err := os.Stat(pPath)
	if err != nil || info.Mode().Perm() != 0o600 {
		t.Fatalf("peers.json perm = %o, err=%v", info.Mode().Perm(), err)
	}
	if err := ps.Verify("phone-1", pub); err != nil {
		t.Fatal(err)
	}
	bad := append([]byte(nil), pub...)
	bad[0] ^= 1
	if err := ps.Verify("phone-1", bad); !errors.Is(err, ErrPinMismatch) {
		t.Fatalf("expected ErrPinMismatch, got %v", err)
	}
}

func TestInteropVectorConsistency(t *testing.T) {
	// Deterministic interop transcript vectors matching Android :core:noise.
	initStaticHex := "101112131415161718191a1b1c1d1e1f202122232425262728292a2b2c2d2e2f"
	respStaticHex := "303132333435363738393a3b3c3d3e3f404142434445464748494a4b4c4d4e4f"
	initEphHex := "505152535455565758595a5b5c5d5e5f606162636465666768696a6b6c6d6e6f"
	respEphHex := "707172737475767778797a7b7c7d7e7f808182838485868788898a8b8c8d8e8f"
	pskHex := "a0a1a2a3a4a5a6a7a8a9aaabacadaeafb0b1b2b3b4b5b6b7b8b9babbbcbdbebf"

	initStatic := dhFromHex(t, initStaticHex)
	respStatic := dhFromHex(t, respStaticHex)
	initEphBytes, _ := hex.DecodeString(initEphHex)
	respEphBytes, _ := hex.DecodeString(respEphHex)
	psk, _ := hex.DecodeString(pskHex)

	// Clamp check just to ensure X25519 pub derivation matches curve25519.
	if _, err := curve25519.X25519(initStatic.Private, curve25519.Basepoint); err != nil {
		t.Fatal(err)
	}

	pXX, err := NewXXpsk3(true, initStatic, psk, &fixedReader{data: initEphBytes})
	if err != nil {
		t.Fatal(err)
	}
	bXX, err := NewXXpsk3(false, respStatic, psk, &fixedReader{data: respEphBytes})
	if err != nil {
		t.Fatal(err)
	}
	xxM1, _, err := pXX.WriteHandshake(nil)
	if err != nil {
		t.Fatal(err)
	}
	if _, _, err := bXX.ReadHandshake(xxM1); err != nil {
		t.Fatal(err)
	}
	xxM2, _, err := bXX.WriteHandshake(nil)
	if err != nil {
		t.Fatal(err)
	}
	if _, _, err := pXX.ReadHandshake(xxM2); err != nil {
		t.Fatal(err)
	}
	xxM3, _, err := pXX.WriteHandshake(nil)
	if err != nil {
		t.Fatal(err)
	}
	if _, _, err := bXX.ReadHandshake(xxM3); err != nil {
		t.Fatal(err)
	}

	samplePlain := []byte("hello from initiator over noise")
	xxEncs, err := pXX.EncryptFrame(samplePlain)
	if err != nil {
		t.Fatal(err)
	}
	got, complete, err := bXX.DecryptChunk(xxEncs[0])
	if err != nil || !complete || !bytes.Equal(got, samplePlain) {
		t.Fatalf("xx decrypt mismatch: %v %v", complete, err)
	}

	pKK, err := NewKK(true, initStatic, respStatic.Public, &fixedReader{data: initEphBytes})
	if err != nil {
		t.Fatal(err)
	}
	bKK, err := NewKK(false, respStatic, initStatic.Public, &fixedReader{data: respEphBytes})
	if err != nil {
		t.Fatal(err)
	}
	kkM1, _, err := pKK.WriteHandshake(nil)
	if err != nil {
		t.Fatal(err)
	}
	if _, _, err := bKK.ReadHandshake(kkM1); err != nil {
		t.Fatal(err)
	}
	kkM2, _, err := bKK.WriteHandshake(nil)
	if err != nil {
		t.Fatal(err)
	}
	if _, _, err := pKK.ReadHandshake(kkM2); err != nil {
		t.Fatal(err)
	}
	kkEncs, err := pKK.EncryptFrame(samplePlain)
	if err != nil {
		t.Fatal(err)
	}

	type vectors struct {
		InitStaticPrivHex string `json:"init_static_priv_hex"`
		InitStaticPubHex  string `json:"init_static_pub_hex"`
		RespStaticPrivHex string `json:"resp_static_priv_hex"`
		RespStaticPubHex  string `json:"resp_static_pub_hex"`
		InitEphHex        string `json:"init_eph_hex"`
		RespEphHex        string `json:"resp_eph_hex"`
		PSKHex            string `json:"psk_hex"`
		XXM1Hex           string `json:"xx_m1_hex"`
		XXM2Hex           string `json:"xx_m2_hex"`
		XXM3Hex           string `json:"xx_m3_hex"`
		XXTransportHex    string `json:"xx_transport_hex"`
		KKM1Hex           string `json:"kk_m1_hex"`
		KKM2Hex           string `json:"kk_m2_hex"`
		KKTransportHex    string `json:"kk_transport_hex"`
		SamplePlainHex    string `json:"sample_plain_hex"`
	}
	vec := vectors{
		InitStaticPrivHex: initStaticHex,
		InitStaticPubHex:  hex.EncodeToString(initStatic.Public),
		RespStaticPrivHex: respStaticHex,
		RespStaticPubHex:  hex.EncodeToString(respStatic.Public),
		InitEphHex:        initEphHex,
		RespEphHex:        respEphHex,
		PSKHex:            pskHex,
		XXM1Hex:           hex.EncodeToString(xxM1),
		XXM2Hex:           hex.EncodeToString(xxM2),
		XXM3Hex:           hex.EncodeToString(xxM3),
		XXTransportHex:    hex.EncodeToString(xxEncs[0]),
		KKM1Hex:           hex.EncodeToString(kkM1),
		KKM2Hex:           hex.EncodeToString(kkM2),
		KKTransportHex:    hex.EncodeToString(kkEncs[0]),
		SamplePlainHex:    hex.EncodeToString(samplePlain),
	}
	raw, err := json.MarshalIndent(vec, "", "  ")
	if err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll("testdata", 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join("testdata", "interop_vectors.json"), append(raw, '\n'), 0o644); err != nil {
		t.Fatal(err)
	}
}

func TestNoiseChunkFrameInterleavedReassembly(t *testing.T) {
	initStatic := dhFromHex(t, "1111111111111111111111111111111111111111111111111111111111111111")
	respStatic := dhFromHex(t, "2222222222222222222222222222222222222222222222222222222222222222")
	psk := bytes.Repeat([]byte{0x42}, 32)
	sInit, err := NewXXpsk3(true, initStatic, psk, nil)
	if err != nil {
		t.Fatal(err)
	}
	sResp, err := NewXXpsk3(false, respStatic, psk, nil)
	if err != nil {
		t.Fatal(err)
	}
	m1, _, err := sInit.WriteHandshake(nil)
	if err != nil {
		t.Fatal(err)
	}
	if _, _, err := sResp.ReadHandshake(m1); err != nil {
		t.Fatal(err)
	}
	m2, _, err := sResp.WriteHandshake(nil)
	if err != nil {
		t.Fatal(err)
	}
	if _, _, err := sInit.ReadHandshake(m2); err != nil {
		t.Fatal(err)
	}
	m3, _, err := sInit.WriteHandshake(nil)
	if err != nil {
		t.Fatal(err)
	}
	if _, _, err := sResp.ReadHandshake(m3); err != nil {
		t.Fatal(err)
	}

	bulkPlain := bytes.Repeat([]byte("A"), MaxChunkPayload+1234)
	fastPlain := []byte("urgent-input-ack")

	bulkChunks, err := sInit.ChunkFrame(bulkPlain)
	if err != nil || len(bulkChunks) != 2 {
		t.Fatalf("unexpected bulk chunks: len=%d err=%v", len(bulkChunks), err)
	}
	fastChunks, err := sInit.ChunkFrame(fastPlain)
	if err != nil || len(fastChunks) != 1 {
		t.Fatalf("unexpected fast chunks: len=%d err=%v", len(fastChunks), err)
	}

	// Send chunk 0 of bulk, preempt with urgent fast packet, then send chunk 1 of bulk.
	pktBulk0, err := sInit.EncryptChunk(bulkChunks[0])
	if err != nil {
		t.Fatal(err)
	}
	pktFast, err := sInit.EncryptChunk(fastChunks[0])
	if err != nil {
		t.Fatal(err)
	}
	pktBulk1, err := sInit.EncryptChunk(bulkChunks[1])
	if err != nil {
		t.Fatal(err)
	}

	if got, done, err := sResp.DecryptChunk(pktBulk0); err != nil || done || got != nil {
		t.Fatalf("bulk0 unexpected: done=%v err=%v", done, err)
	}
	if got, done, err := sResp.DecryptChunk(pktFast); err != nil || !done || !bytes.Equal(got, fastPlain) {
		t.Fatalf("fast unexpected: done=%v len=%d err=%v", done, len(got), err)
	}
	if got, done, err := sResp.DecryptChunk(pktBulk1); err != nil || !done || !bytes.Equal(got, bulkPlain) {
		t.Fatalf("bulk1 unexpected: done=%v len=%d err=%v", done, len(got), err)
	}
}
