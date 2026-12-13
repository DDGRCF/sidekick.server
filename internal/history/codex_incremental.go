package history

import (
	"encoding/json"
	"strings"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

type codexIncrementalState struct {
	res          codexParsed
	currentModel string
	seq          uint64
	dirty        bool
}

func newCodexIncrementalState() incrementalParser {
	return &codexIncrementalState{}
}

func (s *codexIncrementalState) PrepareAppend() {
	s.res.msgs = cloneMessagesForAppend(s.res.msgs)
}

func (s *codexIncrementalState) Consume(line []byte) error {
	var raw codexLine
	if err := json.Unmarshal(line, &raw); err != nil {
		return nil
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
	case "session_meta":
		var meta struct {
			ID        string `json:"id"`
			Cwd       string `json:"cwd"`
			Timestamp string `json:"timestamp"`
		}
		if json.Unmarshal(raw.Payload, &meta) == nil {
			if meta.ID != "" {
				s.res.id = meta.ID
			}
			if meta.Cwd != "" {
				s.res.cwd = meta.Cwd
			}
			if mts := ParseTimestamp(meta.Timestamp); mts > 0 {
				s.res.createdMs = mts
			}
		}
	case "turn_context":
		var tc struct {
			Model string `json:"model"`
		}
		if json.Unmarshal(raw.Payload, &tc) == nil && tc.Model != "" {
			s.currentModel = tc.Model
		}
	// Only response items are transcript messages. Notification events do not consume sequence numbers.
	case "response_item":
		msg := parseCodexResponseItem(raw.Payload, ts, s.currentModel)
		if msg == nil {
			return nil
		}
		s.seq++
		msg.Seq = s.seq
		s.res.msgs = append(s.res.msgs, msg)
		if s.res.title == "" && msg.Role == sidekickv1.Role_ROLE_USER {
			for _, p := range msg.Parts {
				if tp := p.GetText(); tp != nil && strings.TrimSpace(tp.Text) != "" {
					s.res.title = Preview(tp.Text)
					break
				}
			}
		}
	}
	s.dirty = true
	return nil
}

func (s *codexIncrementalState) Snapshot() ([]*sidekickv1.Message, []string) {
	if s.dirty {
		reconcileToolCallStatuses(s.res.msgs)
		s.dirty = false
	}
	return s.res.msgs, nil
}
