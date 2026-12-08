package bridge

import (
	"os"
	"path/filepath"
	"sync"
	"testing"
)

func TestAgentDefaultStorePersistsPairsPerTool(t *testing.T) {
	dir := t.TempDir()
	s, err := newAgentDefaultStore(dir)
	if err != nil {
		t.Fatal(err)
	}
	if got := s.get("pi"); got != nil {
		t.Fatalf("fresh store = %+v, want nil", got)
	}
	if _, err := s.set("pi", "model-a", "xhigh"); err != nil {
		t.Fatal(err)
	}
	if _, err := s.set("claude", "model-b", "low"); err != nil {
		t.Fatal(err)
	}

	reloaded, err := newAgentDefaultStore(dir)
	if err != nil {
		t.Fatal(err)
	}
	if got := reloaded.get("pi"); got.GetModel() != "model-a" || got.GetThinkingLevel() != "xhigh" {
		t.Fatalf("pi default = %+v", got)
	}
	if got := reloaded.get("claude"); got.GetModel() != "model-b" || got.GetThinkingLevel() != "low" {
		t.Fatalf("claude default = %+v", got)
	}
	st, err := os.Stat(filepath.Join(dir, "agent-defaults.json"))
	if err != nil {
		t.Fatal(err)
	}
	if st.Mode().Perm() != 0o600 {
		t.Fatalf("mode = %o, want 600", st.Mode().Perm())
	}
}

func TestAgentDefaultStoreClearAndOverwrite(t *testing.T) {
	s, err := newAgentDefaultStore(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	if _, err := s.set("pi", "old", "high"); err != nil {
		t.Fatal(err)
	}
	if _, err := s.set("pi", "new", "max"); err != nil {
		t.Fatal(err)
	}
	if got := s.get("pi"); got.GetModel() != "new" || got.GetThinkingLevel() != "max" {
		t.Fatalf("overwrite = %+v", got)
	}
	if err := s.clear("pi"); err != nil {
		t.Fatal(err)
	}
	if got := s.get("pi"); got != nil {
		t.Fatalf("clear = %+v, want nil", got)
	}
	// Clearing an absent default is idempotent.
	if err := s.clear("pi"); err != nil {
		t.Fatal(err)
	}
	// The deletion is durable, not just an in-memory toggle.
	reloaded, err := newAgentDefaultStore(filepath.Dir(s.path))
	if err != nil {
		t.Fatal(err)
	}
	if got := reloaded.get("pi"); got != nil {
		t.Fatalf("clear did not persist: %+v", got)
	}
}

func TestAgentDefaultStoreRejectsCorruptFile(t *testing.T) {
	dir := t.TempDir()
	if err := os.WriteFile(filepath.Join(dir, "agent-defaults.json"), []byte("{broken"), 0o600); err != nil {
		t.Fatal(err)
	}
	if _, err := newAgentDefaultStore(dir); err == nil {
		t.Fatal("corrupt defaults must fail loudly, not silently forget user choices")
	}
}

func TestAgentDefaultStoreConcurrentAccess(t *testing.T) {
	s, err := newAgentDefaultStore(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	var wg sync.WaitGroup
	for i := 0; i < 20; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			_, _ = s.set("pi", "m", "high")
			_ = s.get("pi")
			_ = s.clear("claude")
		}()
	}
	wg.Wait()
	if got := s.get("pi"); got.GetModel() != "m" {
		t.Fatalf("final = %+v", got)
	}
}
