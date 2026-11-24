package state

import (
	"path/filepath"
	"testing"
)

func testDir(t *testing.T) string {
	t.Helper()
	return filepath.Join("testdata", "state")
}

func TestList(t *testing.T) {
	recs, err := List(testDir(t))
	if err != nil {
		t.Fatal(err)
	}
	wantKeys := []string{
		"codex 59bb842411d b637004a",
		"antigravity 59bb8 a947bb91",
		"codex 59bb842411d 00c6f0aa",
		"antigravity 59bb8",
	}
	if len(recs) != len(wantKeys) {
		t.Fatalf("got %d records, want %d: %+v", len(recs), len(wantKeys), recs)
	}
	for i, want := range wantKeys {
		if recs[i].Key != want {
			t.Errorf("recs[%d].Key = %q, want %q", i, recs[i].Key, want)
		}
	}
}

func TestRecordFields(t *testing.T) {
	recs, err := List(testDir(t))
	if err != nil {
		t.Fatal(err)
	}
	byKey := map[string]Record{}
	for _, r := range recs {
		byKey[r.Key] = r
	}

	full := byKey["codex 59bb842411d 00c6f0aa"]
	if full.Tool != "codex" || full.Cwd != "/home/r/Scripts/sidekick.nvim" ||
		full.InstanceID != "00c6f0aa" || full.Title != "@kitty.conf :L19:C2" {
		t.Errorf("unexpected record: %+v", full)
	}
	if full.Conversation == nil || full.Conversation.ID != "01a03978-33ec-77e1-af76-0dae846c77ae" ||
		!full.Conversation.Resumable || full.Conversation.Provider != "codex" {
		t.Errorf("bad conversation: %+v", full.Conversation)
	}
	if full.Conversation.Data["path"] != "/redacted/sessions/rollout.jsonl" {
		t.Errorf("bad conversation data: %v", full.Conversation.Data)
	}

	str := byKey["codex 59bb842411d b637004a"]
	if str.Conversation == nil || str.Conversation.ID != "01a03978-33ec-77e1-af76-0dae846c77ae" {
		t.Errorf("bare string conversation not mapped to ID: %+v", str.Conversation)
	}
	if str.ForkedFrom == nil || str.ForkedFrom.Provider != "codex" ||
		str.ForkedFrom.Title != "Can you review my changes?" {
		t.Errorf("bad forked_from: %+v", str.ForkedFrom)
	}
}

func TestListMissingDir(t *testing.T) {
	recs, err := List(filepath.Join(t.TempDir(), "nonexistent"))
	if err != nil || recs != nil {
		t.Errorf("got %v, %v; want nil, nil", recs, err)
	}
}
