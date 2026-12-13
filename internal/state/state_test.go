package state

import (
	"encoding/json"
	"fmt"
	"net"
	"os"
	"path/filepath"
	"testing"

	"github.com/DDGRCF/sidekick.server/internal/sid"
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

}
func TestRejectOldSessionFormats(t *testing.T) {
	if _, ok := Read(testDir(t), "codex 59bb842411d b637004a"); ok {
		t.Fatal("accepted bare conversation string")
	}
	dir := t.TempDir()
	key, _ := sid.SID("codex", "/repo", "")
	if err := os.WriteFile(filepath.Join(dir, key+".json"), []byte(`{"tool":"codex","cwd":"/repo","instance_id":"abc12345"}`), 0600); err != nil {
		t.Fatal(err)
	}
	if _, ok := Read(dir, key); ok {
		t.Fatal("accepted a different instance key")
	}
	if err := Save(dir, Record{Key: key, Tool: "codex", Cwd: "/repo", InstanceID: "abc12345"}); err == nil {
		t.Fatal("saved mismatched instance")
	}
}

func TestListMissingDir(t *testing.T) {
	recs, err := List(filepath.Join(t.TempDir(), "nonexistent"))
	if err != nil || recs != nil {
		t.Errorf("got %v, %v; want nil, nil", recs, err)
	}
}

func TestSaveAndListNvimServers(t *testing.T) {
	dir := t.TempDir()
	key, err := sid.SID("codex", "/tmp/demo", "abc12345")
	if err != nil {
		t.Fatal(err)
	}
	if err := Save(dir, Record{
		Key:        key,
		Tool:       "codex",
		Cwd:        "/tmp/demo",
		InstanceID: "abc12345",
		Title:      "codex · demo",
		Conversation: &Conversation{
			ID:        "thr-1",
			Provider:  "codex",
			Resumable: true,
		},
		RuntimePID: os.Getpid(),
	}); err != nil {
		t.Fatal(err)
	}
	recs, err := List(dir)
	if err != nil {
		t.Fatal(err)
	}
	if len(recs) != 1 || recs[0].Key != key || recs[0].Conversation == nil || recs[0].Conversation.ID != "thr-1" {
		t.Fatalf("unexpected saved records: %+v", recs)
	}
	if recs[0].RuntimePID != os.Getpid() {
		t.Fatalf("runtime_pid = %d, want %d", recs[0].RuntimePID, os.Getpid())
	}

	// Register a live fake socket path + one dead PID entry in nvim-servers.json.
	liveSock := filepath.Join(t.TempDir(), "nvim.live.0")
	if err := os.WriteFile(liveSock, nil, 0o600); err != nil {
		t.Fatal(err)
	}
	rawServers, _ := json.Marshal(map[string]NvimServerRecord{
		liveSock:                 {Server: liveSock, Cwd: "/tmp/demo", PID: os.Getpid(), UpdatedAt: 200},
		"/tmp/missing-nvim.sock": {Server: "/tmp/missing-nvim.sock", Cwd: "/tmp/demo", PID: 999999, UpdatedAt: 100},
	})
	if err := os.WriteFile(filepath.Join(dir, "nvim-servers.json"), rawServers, 0o600); err != nil {
		t.Fatal(err)
	}
	srvs := ListNvimServers(dir)
	foundLive := false
	for _, s := range srvs {
		if s.Server == liveSock {
			foundLive = true
		}
		if s.Server == "/tmp/missing-nvim.sock" {
			t.Fatalf("dead server should have been filtered: %+v", s)
		}
	}
	if !foundLive {
		t.Fatalf("expected %s in ListNvimServers, got %+v", liveSock, srvs)
	}

	// Verify XDG_RUNTIME_DIR fallback discovers live nvim.<pid>.0 with /proc cwd and filters stale PIDs.
	rtDir := t.TempDir()
	t.Setenv("XDG_RUNTIME_DIR", rtDir)
	liveRtSock := filepath.Join(rtDir, fmt.Sprintf("nvim.%d.0", os.Getpid()))
	ln, err := net.Listen("unix", liveRtSock)
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = ln.Close() }()

	staleRtSock := filepath.Join(rtDir, "nvim.99999999.0")
	staleLn, err := net.Listen("unix", staleRtSock)
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = staleLn.Close() }()

	rtSrvs := ListNvimServers(t.TempDir())
	var gotLiveRT bool
	for _, s := range rtSrvs {
		if s.Server == staleRtSock {
			t.Fatalf("stale runtime socket %s should be filtered out", staleRtSock)
		}
		if s.Server == liveRtSock {
			gotLiveRT = true
			if s.PID != os.Getpid() || s.Cwd == "" {
				t.Fatalf("expected pid=%d and non-empty cwd for %+v", os.Getpid(), s)
			}
		}
	}
	if !gotLiveRT {
		t.Fatalf("expected live runtime socket %s in %+v", liveRtSock, rtSrvs)
	}
}

func TestRead(t *testing.T) {
	dir := testDir(t)
	rec, ok := Read(dir, "codex 59bb842411d 00c6f0aa")
	if !ok {
		t.Fatal("expected Read to find existing record")
	}
	if rec.Tool != "codex" || rec.Conversation == nil || rec.Conversation.ID != "01a03978-33ec-77e1-af76-0dae846c77ae" {
		t.Fatalf("unexpected record: %+v", rec)
	}
	if _, ok := Read(dir, "nonexistent"); ok {
		t.Fatal("expected Read on missing key to return false")
	}
	for _, bad := range []string{"", "../secret", "a/b", `a\b`, ".."} {
		if _, ok := Read(dir, bad); ok {
			t.Fatalf("expected Read to reject unsafe key %q", bad)
		}
	}
}
