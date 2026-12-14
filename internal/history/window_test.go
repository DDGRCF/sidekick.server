package history

import (
	"container/list"
	"strings"
	"testing"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

func BenchmarkTranscriptWindow(b *testing.B) {
	msgs := make([]*sidekickv1.Message, 10000)
	for i := range msgs {
		msgs[i] = &sidekickv1.Message{Seq: uint64(i + 1)}
	}
	b.ReportAllocs()
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		page, more := paginateMessagesBefore(msgs, 0, 8000, 100)
		if !more || len(page) != 100 || page[0].Seq != 7900 {
			b.Fatal("invalid window")
		}
	}
}

func TestTranscriptCacheBudget(t *testing.T) {
	c := &transcriptLRUCache{items: make(map[string]*list.Element), order: list.New()}
	c.put("a", 1, 1, nil, nil)
	c.put("b", 1, 1, nil, nil)
	chunk := strings.Repeat("x", 64<<10)
	ids := make([]string, transcriptCacheBudget/len(chunk))
	for i := range ids {
		ids[i] = chunk
	}
	c.put("a", 2, 2, nil, ids)
	if _, ok := c.entry("b"); ok || c.order.Len() != 1 {
		t.Fatal("old entries should be evicted")
	}
	c.put("a", 3, 3, nil, nil)
	if c.used != 1 {
		t.Fatalf("stale cost %d", c.used)
	}
}

func TestTranscriptWindowSparse(t *testing.T) {
	msgs := []*sidekickv1.Message{{Seq: 2}, {Seq: 5}, {Seq: 8}}
	for _, tc := range []struct {
		after, before, want uint64
		more                bool
	}{{0, 0, 8, true}, {0, 7, 5, true}, {0, 5, 2, false}, {2, 0, 5, true}, {6, 0, 8, false}} {
		page, more := paginateMessagesBefore(msgs, tc.after, tc.before, 1)
		if len(page) != 1 || page[0].Seq != tc.want || more != tc.more {
			t.Fatalf("%+v got %v %v", tc, page, more)
		}
	}
}
