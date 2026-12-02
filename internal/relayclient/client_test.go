package relayclient

import (
	"context"
	"crypto/rand"
	"fmt"
	"strings"
	"sync"
	"testing"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/bridge"
	"github.com/DDGRCF/sidekick.server/internal/noise"
	"github.com/coder/websocket"
	flynnnoise "github.com/flynn/noise"
	"google.golang.org/protobuf/proto"
)

// pairedKKSessions returns initiator/responder Noise sessions with a completed KK handshake.
func pairedKKSessions(t *testing.T) (initiator, responder *noise.Session) {
	t.Helper()
	var phonePriv, bridgePriv [32]byte
	if _, err := rand.Read(phonePriv[:]); err != nil {
		t.Fatal(err)
	}
	if _, err := rand.Read(bridgePriv[:]); err != nil {
		t.Fatal(err)
	}
	phonePriv[0] &= 248
	phonePriv[31] = (phonePriv[31] & 127) | 64
	bridgePriv[0] &= 248
	bridgePriv[31] = (bridgePriv[31] & 127) | 64
	phoneKey, err := noise.DHKeyFromPrivate(phonePriv)
	if err != nil {
		t.Fatal(err)
	}
	bridgeKey, err := noise.DHKeyFromPrivate(bridgePriv)
	if err != nil {
		t.Fatal(err)
	}

	initiator, err = noise.NewKK(true, phoneKey, bridgeKey.Public, nil)
	if err != nil {
		t.Fatal(err)
	}
	responder, err = noise.NewKK(false, bridgeKey, phoneKey.Public, nil)
	if err != nil {
		t.Fatal(err)
	}
	m1, done1, err := initiator.WriteHandshake(nil)
	if err != nil || done1 {
		t.Fatalf("m1 err=%v done=%v", err, done1)
	}
	if _, rd, err := responder.ReadHandshake(m1); err != nil || rd {
		t.Fatalf("read m1 err=%v done=%v", err, rd)
	}
	m2, done2, err := responder.WriteHandshake(nil)
	if err != nil || !done2 {
		t.Fatalf("m2 err=%v done=%v", err, done2)
	}
	if _, rd2, err := initiator.ReadHandshake(m2); err != nil || !rd2 {
		t.Fatalf("read m2 err=%v done=%v", err, rd2)
	}
	if !initiator.IsReady() || !responder.IsReady() {
		t.Fatal("handshake did not complete")
	}
	return initiator, responder
}

// TestSendFrameConcurrentNoiseOrdering proves that concurrent SendFrame callers
// cannot corrupt the ordered Noise stream: every ciphertext chunk must arrive at
// the receiver in exact nonce order, or AEAD decryption fails and the session
// desyncs. Before write serialization, interleaving two multi-chunk frames — or
// even two single-chunk frames whose writes overtook each other — permanently
// broke the stream. The receiver decrypts in wire-arrival order exactly like
// the phone does, so any ordering violation surfaces as a decrypt error.
func TestSendFrameConcurrentNoiseOrdering(t *testing.T) {
	phoneSess, bridgeSess := pairedKKSessions(t)

	peerID := "00000000-0000-0000-0000-000000000042"
	c := New("wss://example.invalid", "dev-bridge", t.TempDir(), flynnnoise.DHKey{}, nil, nil, nil, bridge.Credentials{}, nil)
	c.sessions[peerID] = bridgeSess

	// The write hook strips the 16-byte peer prefix (added by the real write
	// path after the hook) and feeds packets to the phone-side session in
	// exact wire-arrival order.
	var writeMu sync.Mutex
	var reassembledMu sync.Mutex
	reassembled := make(map[uint64]bool)
	var decryptErr error
	c.writeConnFn = func(_ context.Context, _ *websocket.Conn, _ string, payload []byte) error {
		writeMu.Lock()
		defer writeMu.Unlock()
		full, complete, err := phoneSess.DecryptChunk(payload)
		if err != nil {
			if decryptErr == nil {
				decryptErr = err
			}
			return nil
		}
		if complete {
			var f sidekickv1.Frame
			if err := UnmarshalFrameWire(full, &f); err != nil {
				t.Errorf("unmarshal reassembled frame: %v", err)
				return nil
			}
			reassembledMu.Lock()
			reassembled[f.Id] = true
			reassembledMu.Unlock()
		}
		return nil
	}

	// Half the frames exceed the 60 KiB chunk size to force multi-chunk splits,
	// maximizing the interleaving surface.
	const senders = 8
	const perSender = 12
	var wg sync.WaitGroup
	var idMu sync.Mutex
	nextID := uint64(1)
	allocID := func() uint64 {
		idMu.Lock()
		defer idMu.Unlock()
		id := nextID
		nextID++
		return id
	}
	sendErrs := make(chan error, senders*perSender)
	for s := 0; s < senders; s++ {
		wg.Add(1)
		go func(s int) {
			defer wg.Done()
			for i := 0; i < perSender; i++ {
				id := allocID()
				var text string
				if (s+i)%2 == 0 {
					text = fmt.Sprintf("large-%d", id) + string(make([]byte, 130*1024))
				} else {
					text = fmt.Sprintf("small-%d", id)
				}
				frame := &sidekickv1.Frame{
					Id:   id,
					Body: &sidekickv1.Frame_Input{Input: &sidekickv1.InputRequest{SessionId: "s", Text: text}},
				}
				if err := c.SendFrame(context.Background(), peerID, frame); err != nil {
					sendErrs <- err
				}
			}
		}(s)
	}
	wg.Wait()
	close(sendErrs)
	for err := range sendErrs {
		t.Fatalf("SendFrame: %v", err)
	}
	if decryptErr != nil {
		t.Fatalf("receiver failed to decrypt in-order stream: %v", decryptErr)
	}
	reassembledMu.Lock()
	defer reassembledMu.Unlock()
	want := senders * perSender
	if len(reassembled) != want {
		t.Fatalf("expected %d reassembled frames, got %d", want, len(reassembled))
	}
}

func TestFrameWireGzipCompressionAndCompat(t *testing.T) {
	small := &sidekickv1.Frame{
		Id:   1,
		Body: &sidekickv1.Frame_Ack{Ack: &sidekickv1.Ack{}},
	}
	smallWire, err := MarshalFrameWire(small)
	if err != nil {
		t.Fatal(err)
	}
	if len(smallWire) >= 2 && smallWire[0] == 0x1f && smallWire[1] == 0x8b {
		t.Fatalf("expected small frame to stay uncompressed, got gzip header")
	}

	msgs := make([]*sidekickv1.Message, 40)
	for i := range msgs {
		msgs[i] = &sidekickv1.Message{
			Seq:  uint64(i + 1),
			Role: sidekickv1.Role_ROLE_ASSISTANT,
			Parts: []*sidekickv1.Part{{
				Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{
					Text: strings.Repeat("Streaming message payload line for compression check. ", 8),
				}},
			}},
		}
	}
	large := &sidekickv1.Frame{
		Id:   99,
		Body: &sidekickv1.Frame_Messages_{Messages_: &sidekickv1.GetMessagesResponse{Messages: msgs}},
	}
	rawPB, err := proto.Marshal(large)
	if err != nil {
		t.Fatal(err)
	}
	gzWire, err := MarshalFrameWire(large)
	if err != nil {
		t.Fatal(err)
	}
	if len(gzWire) < 2 || gzWire[0] != 0x1f || gzWire[1] != 0x8b {
		t.Fatalf("expected large frame to use gzip compression")
	}
	if len(gzWire)*3 >= len(rawPB) {
		t.Fatalf("expected >3x compression ratio, got raw=%d gz=%d", len(rawPB), len(gzWire))
	}

	var decodedGz sidekickv1.Frame
	if err := UnmarshalFrameWire(gzWire, &decodedGz); err != nil {
		t.Fatalf("unmarshal gzip frame: %v", err)
	}
	if got := len(decodedGz.GetMessages_().GetMessages()); got != len(msgs) {
		t.Fatalf("decoded messages = %d, want %d", got, len(msgs))
	}

	// Raw uncompressed protobuf must still decode cleanly for backward compatibility.
	var decodedRaw sidekickv1.Frame
	if err := UnmarshalFrameWire(rawPB, &decodedRaw); err != nil {
		t.Fatalf("unmarshal raw frame: %v", err)
	}
	if got := len(decodedRaw.GetMessages_().GetMessages()); got != len(msgs) {
		t.Fatalf("decoded raw messages = %d, want %d", got, len(msgs))
	}

	// Pre-compressed payloads like APK media chunks skip gzip overhead while still round-tripping.
	apkFrame := &sidekickv1.Frame{
		Id: 100,
		Body: &sidekickv1.Frame_Media_{
			Media_: &sidekickv1.GetMediaResponse{
				MediaId:  "apk1",
				MimeType: "application/vnd.android.package-archive",
				Data:     []byte(strings.Repeat("A", 4096)),
			},
		},
	}
	apkWire, err := MarshalFrameWire(apkFrame)
	if err != nil {
		t.Fatalf("MarshalFrameWire apk: %v", err)
	}
	if len(apkWire) >= 2 && apkWire[0] == 0x1f && apkWire[1] == 0x8b {
		t.Fatalf("expected APK GetMediaResponse frame to bypass gzip")
	}
	var decodedApk sidekickv1.Frame
	if err := UnmarshalFrameWire(apkWire, &decodedApk); err != nil {
		t.Fatalf("UnmarshalFrameWire apk: %v", err)
	}
	if len(decodedApk.GetMedia_().GetData()) != 4096 {
		t.Fatalf("decoded APK bytes = %d, want 4096", len(decodedApk.GetMedia_().GetData()))
	}
}
