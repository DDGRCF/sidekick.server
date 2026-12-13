package runtime

import (
	"context"
	"database/sql"
	"os"
	"path/filepath"
	"testing"
)

func TestOpenCodeUsageOnResume(t *testing.T) {
	dir := t.TempDir()
	t.Setenv("XDG_CACHE_HOME", dir)
	if err := os.Mkdir(filepath.Join(dir, "opencode"), 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "opencode", "models.json"), []byte(`{"go":{"models":{"m":{"limit":{"context":1000}}}}}`), 0600); err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(dir, "opencode.db")
	db, err := sql.Open("sqlite", path)
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = db.Close() }()
	_, err = db.Exec(`CREATE TABLE message(id TEXT,session_id TEXT,time_created INTEGER,data TEXT);
 INSERT INTO message VALUES('1','a',1,'{"role":"assistant","providerID":"go","modelID":"m","tokens":{"input":10,"output":15,"cache":{"read":175}}}'),
 ('2','a',2,'{"role":"assistant","providerID":"go","modelID":"m","tokens":{"total":0}}'),
 ('3','b',3,'{"role":"assistant","providerID":"other","modelID":"m","tokens":{"total":600}}');`)
	if err != nil {
		t.Fatal(err)
	}
	s := &acpRPCSession{sessionBase: newSessionBase(StartSpec{Tool: "opencode", SID: "test"}, 0), sessionID: "a", usagePath: path}
	s.restoreOpenCodeUsage(context.Background())
	if u := s.Config().GetContextUsage(); u.GetUsedTokens() != 200 || u.GetPercent() != 20 || u.GetCacheReadTokens() != 175 {
		t.Fatal(u)
	}
	s.applyContextUsageUpdate(350, 1000)
	s.restoreOpenCodeUsage(context.Background())
	if s.Config().GetContextUsage().GetUsedTokens() != 350 {
		t.Fatal("stale snapshot overwrote live data")
	}
	if _, u := ReadOpenCodeContext(context.Background(), path, "b"); u.GetPercent() != -1 || u.GetUsedTokens() != 600 {
		t.Fatal(u)
	}
}
