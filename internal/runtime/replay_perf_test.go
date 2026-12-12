package runtime

import (
	"context"
	"testing"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

func BenchmarkReconnectCaughtUp(b *testing.B) {
	s := &sessionBase{}
	for i := 1; i <= 50000; i++ {
		s.messages = append(s.messages, &sidekickv1.Message{Seq: uint64(i)})
	}
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		s.MessagesPage(50000, 0, 40)
	}
}

func BenchmarkReplayCold(b *testing.B)   { benchmarkReplay(b, 0) }
func BenchmarkReplayWindow(b *testing.B) { benchmarkReplay(b, 40) }
func benchmarkReplay(b *testing.B, tail uint32) {
	s := &sessionBase{subs: make(map[*subscriber]struct{})}
	for i := 1; i <= 5000; i++ {
		s.messages = append(s.messages, &sidekickv1.Message{Seq: uint64(i), Parts: []*sidekickv1.Part{textPart("hello")}})
	}
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		ctx, cancel := context.WithCancel(context.Background())
		ch := s.SubscribeWindow(ctx, 0, tail, false)
		for ev := range ch {
			if ev.Message.GetSeq() == 5000 {
				cancel()
				break
			}
		}
		cancel()
	}
}

func TestReplayWindowAndRecovery(t *testing.T) {
	for _, tc := range []struct {
		after uint64
		tail  uint32
		first uint64
	}{{0, 2, 9}, {2, 2, 3}, {0, 0, 1}, {10, 2, 11}} {
		b := newTestBase(t)
		for i := 0; i < 10; i++ {
			b.appendMessage(sidekickv1.Role_ROLE_USER, "", "", textPart("history"))
		}
		ch := b.SubscribeWindow(t.Context(), tc.after, tc.tail, false)
		b.appendMessage(sidekickv1.Role_ROLE_USER, "", "", textPart("live"))
		b.markClosed("done")
		next := tc.first
		for ev := range ch {
			if ev.Message != nil {
				if ev.Message.Seq != next {
					t.Fatalf("%+v want %d got %d", tc, next, ev.Message.Seq)
				}
				next++
			}
		}
		if next != 12 {
			t.Fatalf("missing messages, next=%d", next)
		}
	}
}
func TestNotifyAndOverloadedQueue(t *testing.T) {
	s := &subscriber{notifyOnly: true}
	s.push(Event{Message: &sidekickv1.Message{Seq: 1}})
	s.push(Event{Draft: &sidekickv1.StreamingDraft{Active: true, Text: "large", Status: "busy"}})
	s.push(Event{Request: &sidekickv1.RuntimeRequest{}})
	if len(s.queue) != 2 || s.queue[0].Draft.GetText() != "" || s.queue[0].Draft.GetStatus() != "busy" || s.queue[1].Request == nil {
		t.Fatal("notify lost status or retained content")
	}
	s = &subscriber{queue: make([]Event, subscriberQueueSoftLimit)}
	s.push(Event{Message: &sidekickv1.Message{Seq: 1}})
	s.push(Event{Draft: &sidekickv1.StreamingDraft{Active: false}})
	if s.queue[len(s.queue)-1].Draft == nil {
		t.Fatal("terminal draft dropped after message")
	}
}
