package runtime

import (
	"testing"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

func TestSubscriberQueueKeepsTerminalDraft(t *testing.T) {
	sub := &subscriber{ch: make(chan Event, 128), wake: make(chan struct{}, 1)}
	sub.queue = make([]Event, subscriberQueueSoftLimit)
	for i := range sub.queue {
		sub.queue[i] = Event{Message: &sidekickv1.Message{Seq: uint64(i + 1)}}
	}
	sub.queue[len(sub.queue)-1] = Event{Draft: &sidekickv1.StreamingDraft{Active: true, TurnId: "7", Revision: 3}}

	// The queue is full: an intermediate draft may be dropped, but the one that ends
	// the turn must replace the queued running snapshot.
	sub.push(Event{Draft: &sidekickv1.StreamingDraft{Active: false, TurnId: "7", Revision: 4}})

	last := sub.queue[len(sub.queue)-1]
	if last.Draft == nil || last.Draft.GetActive() {
		t.Fatalf("terminal draft was not kept: %+v", last.Draft)
	}
	if sub.dropped != 0 {
		t.Fatalf("terminal draft counted as dropped: %d", sub.dropped)
	}
}
