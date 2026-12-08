package history

import (
	"encoding/json"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

type claudeIncrementalState struct {
	res   claudeParsed
	seq   uint64
	dirty bool
}

func newClaudeIncrementalState() incrementalParser {
	return &claudeIncrementalState{}
}

func (s *claudeIncrementalState) PrepareAppend() {
	s.res.msgs = cloneMessagesForAppend(s.res.msgs)
}

func (s *claudeIncrementalState) Consume(line []byte) error {
	var raw claudeLine
	if err := json.Unmarshal(line, &raw); err != nil {
		return nil
	}
	if s.res.id == "" {
		if raw.SessionID != "" {
			s.res.id = raw.SessionID
		} else if raw.SessionID2 != "" {
			s.res.id = raw.SessionID2
		}
	}
	if s.res.cwd == "" && raw.Cwd != "" {
		s.res.cwd = raw.Cwd
	}
	ts := ParseTimestamp(raw.Timestamp)
	if ts > 0 {
		if s.res.createdMs == 0 {
			s.res.createdMs = ts
		}
		if ts > s.res.updatedMs {
			s.res.updatedMs = ts
		}
	}
	switch raw.Type {
	case "summary":
		if raw.Summary != "" {
			s.res.title = raw.Summary
		}
	case "user", "assistant":
		if raw.Message == nil || raw.IsMeta || raw.IsSidechain {
			return nil
		}
		role := sidekickv1.Role_ROLE_USER
		if raw.Type == "assistant" || raw.Message.Role == "assistant" {
			role = sidekickv1.Role_ROLE_ASSISTANT
		}
		parts := parseClaudeParts(raw.Message.Content)
		if role == sidekickv1.Role_ROLE_USER {
			hasToolResult, hasNonTool := false, false
			cleaned := make([]*sidekickv1.Part, 0, len(parts))
			for _, pt := range parts {
				if pt.GetToolResult() != nil {
					hasToolResult = true
					cleaned = append(cleaned, pt)
					continue
				}
				if tp := pt.GetText(); tp != nil {
					c := CleanUserPrompt(tp.Text)
					if c == "" {
						continue
					}
					tp.Text = c
				}
				hasNonTool = true
				cleaned = append(cleaned, pt)
			}
			parts = cleaned
			if hasToolResult && !hasNonTool {
				role = sidekickv1.Role_ROLE_TOOL
			}
		}
		if len(parts) == 0 {
			return nil
		}
		s.seq++
		s.res.msgs = append(s.res.msgs, &sidekickv1.Message{
			Seq: s.seq, Id: raw.UUID, Role: role, Parts: parts,
			CreatedUnixMs: ts, Model: raw.Message.Model,
		})
	}
	s.dirty = true
	return nil
}

func (s *claudeIncrementalState) Snapshot() ([]*sidekickv1.Message, []string) {
	if s.dirty {
		reconcileToolCallStatuses(s.res.msgs)
		s.dirty = false
	}
	return s.res.msgs, nil
}
