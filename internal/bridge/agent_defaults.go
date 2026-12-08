package bridge

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"sync"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

// agentDefaultStore persists one phone-selected {model, thinking level} pair per tool.
// It is deliberately a plain JSON file, not a database: the data is a handful of user preferences,
// must survive bridge restarts, and must never modify the agent's own desktop configuration.
type agentDefaultStore struct {
	path string
	mu   sync.RWMutex
	data map[string]*sidekickv1.AgentDefault
}

func newAgentDefaultStore(stateDir string) (*agentDefaultStore, error) {
	s := &agentDefaultStore{
		path: filepath.Join(stateDir, "agent-defaults.json"),
		data: make(map[string]*sidekickv1.AgentDefault),
	}
	raw, err := os.ReadFile(s.path)
	if os.IsNotExist(err) {
		return s, nil
	}
	if err != nil {
		return nil, fmt.Errorf("read agent defaults: %w", err)
	}
	if len(strings.TrimSpace(string(raw))) > 0 {
		if err := json.Unmarshal(raw, &s.data); err != nil {
			return nil, fmt.Errorf("decode agent defaults: %w", err)
		}
	}
	if s.data == nil {
		s.data = make(map[string]*sidekickv1.AgentDefault)
	}
	return s, nil
}

func (s *agentDefaultStore) get(tool string) *sidekickv1.AgentDefault {
	s.mu.RLock()
	defer s.mu.RUnlock()
	return cloneAgentDefault(s.data[tool])
}

func (s *agentDefaultStore) set(tool, model, thinking string) (*sidekickv1.AgentDefault, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	next := &sidekickv1.AgentDefault{Tool: tool, Model: strings.TrimSpace(model), ThinkingLevel: strings.TrimSpace(thinking)}
	old, existed := s.data[tool]
	s.data[tool] = next
	if err := s.saveLocked(); err != nil {
		if existed {
			s.data[tool] = old
		} else {
			delete(s.data, tool)
		}
		return nil, err
	}
	return cloneAgentDefault(next), nil
}

func (s *agentDefaultStore) clear(tool string) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	old, existed := s.data[tool]
	delete(s.data, tool)
	if err := s.saveLocked(); err != nil {
		if existed {
			s.data[tool] = old
		}
		return err
	}
	return nil
}

func (s *agentDefaultStore) saveLocked() error {
	raw, err := json.MarshalIndent(s.data, "", "  ")
	if err != nil {
		return err
	}
	raw = append(raw, '\n')
	if err := os.MkdirAll(filepath.Dir(s.path), 0o700); err != nil {
		return fmt.Errorf("create agent defaults dir: %w", err)
	}
	tmp, err := os.CreateTemp(filepath.Dir(s.path), ".agent-defaults-*.tmp")
	if err != nil {
		return fmt.Errorf("create agent defaults temp: %w", err)
	}
	tmpPath := tmp.Name()
	defer func() { _ = os.Remove(tmpPath) }()
	if err := tmp.Chmod(0o600); err != nil {
		_ = tmp.Close()
		return err
	}
	if _, err := tmp.Write(raw); err != nil {
		_ = tmp.Close()
		return fmt.Errorf("write agent defaults: %w", err)
	}
	if err := tmp.Sync(); err != nil {
		_ = tmp.Close()
		return fmt.Errorf("sync agent defaults: %w", err)
	}
	if err := tmp.Close(); err != nil {
		return err
	}
	if err := os.Rename(tmpPath, s.path); err != nil {
		return fmt.Errorf("replace agent defaults: %w", err)
	}
	return nil
}

func cloneAgentDefault(in *sidekickv1.AgentDefault) *sidekickv1.AgentDefault {
	if in == nil {
		return nil
	}
	return &sidekickv1.AgentDefault{Tool: in.GetTool(), Model: in.GetModel(), ThinkingLevel: in.GetThinkingLevel()}
}
