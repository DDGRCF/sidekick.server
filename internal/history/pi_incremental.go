package history

import (
	"encoding/json"
	"strings"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"google.golang.org/protobuf/proto"
)

type piIncrementalState struct {
	res              piParsed
	nodes            map[string]piNode
	lastMsgID        string
	leafBeforeAppend string
	dirty            bool
	toolStates       incrementalToolStatus
}

func newPiIncrementalState() incrementalParser {
	return &piIncrementalState{nodes: make(map[string]piNode)}
}

func cloneMessagesForAppend(msgs []*sidekickv1.Message) []*sidekickv1.Message {
	if len(msgs) == 0 {
		return nil
	}
	out := append([]*sidekickv1.Message(nil), msgs...)
	for i, msg := range msgs {
		if msg == nil {
			continue
		}
		for _, part := range msg.Parts {
			if part.GetToolCall() != nil {
				out[i] = proto.Clone(msg).(*sidekickv1.Message)
				break
			}
		}
	}
	return out
}

func (s *piIncrementalState) PrepareAppend() {
	s.leafBeforeAppend = s.lastMsgID
	s.res.msgs = append([]*sidekickv1.Message(nil), s.res.msgs...)
}

func (s *piIncrementalState) Consume(line []byte) error {
	var n piNode
	if err := json.Unmarshal(line, &n); err != nil {
		return nil
	}
	ts := ParseTimestamp(n.Timestamp)
	if ts > 0 {
		if s.res.createdMs == 0 {
			s.res.createdMs = ts
		}
		if ts > s.res.updatedMs {
			s.res.updatedMs = ts
		}
	}
	switch n.Type {
	case "session":
		if n.ID != "" {
			s.res.id = n.ID
		}
		if n.Cwd != "" {
			s.res.cwd = n.Cwd
		}
	case "title":
		if title := Preview(n.Title); title != "" {
			s.res.title = title
		}
	default:
		if n.ID != "" {
			s.nodes[n.ID] = n
			if n.Type == "message" && n.Message != nil {
				s.lastMsgID = n.ID
			}
		}
	}
	s.dirty = true
	return nil
}

func (s *piIncrementalState) Snapshot() ([]*sidekickv1.Message, []string) {
	if !s.dirty {
		return s.res.msgs, s.res.chainIDs
	}
	if s.lastMsgID != s.leafBeforeAppend {
		if added, ok := s.nodesAfterLeaf(); ok {
			s.appendNodes(added)
		} else {
			s.rebuild()
		}
	}
	s.dirty = false
	return s.res.msgs, s.res.chainIDs
}

func (s *piIncrementalState) nodesAfterLeaf() ([]piNode, bool) {
	if s.leafBeforeAppend == "" {
		return nil, false
	}
	var added []piNode
	visited := make(map[string]bool)
	for cur := s.lastMsgID; cur != "" && !visited[cur]; {
		if cur == s.leafBeforeAppend {
			for i, j := 0, len(added)-1; i < j; i, j = i+1, j-1 {
				added[i], added[j] = added[j], added[i]
			}
			return added, true
		}
		visited[cur] = true
		n, ok := s.nodes[cur]
		if !ok {
			return nil, false
		}
		if n.Type == "message" && n.Message != nil {
			added = append(added, n)
		}
		cur = n.ParentID
	}
	return nil, false
}

func (s *piIncrementalState) appendNodes(nodes []piNode) {
	start := len(s.res.msgs)
	seq := uint64(start)
	for _, n := range nodes {
		msg := convertPiNode(n)
		if msg == nil {
			continue
		}
		seq++
		msg.Seq = seq
		s.res.msgs = append(s.res.msgs, msg)
		s.res.chainIDs = append(s.res.chainIDs, n.ID)
		s.fillTitle(msg)
	}
	s.toolStates.apply(s.res.msgs, start)
}

func (s *piIncrementalState) fillTitle(msg *sidekickv1.Message) {
	if s.res.title != "" || msg.Role != sidekickv1.Role_ROLE_USER {
		return
	}
	for _, p := range msg.Parts {
		if tp := p.GetText(); tp != nil && strings.TrimSpace(tp.Text) != "" {
			s.res.title = Preview(tp.Text)
			return
		}
	}
}

func (s *piIncrementalState) rebuild() {
	var chain []piNode
	visited := make(map[string]bool)
	for cur := s.lastMsgID; cur != "" && !visited[cur]; {
		visited[cur] = true
		n, ok := s.nodes[cur]
		if !ok {
			break
		}
		if n.Type == "message" && n.Message != nil {
			chain = append(chain, n)
		}
		cur = n.ParentID
	}
	for i, j := 0, len(chain)-1; i < j; i, j = i+1, j-1 {
		chain[i], chain[j] = chain[j], chain[i]
	}
	s.res.msgs = nil
	s.res.chainIDs = nil
	var seq uint64
	for _, n := range chain {
		msg := convertPiNode(n)
		if msg == nil {
			continue
		}
		seq++
		msg.Seq = seq
		s.res.msgs = append(s.res.msgs, msg)
		s.res.chainIDs = append(s.res.chainIDs, n.ID)
		s.fillTitle(msg)
	}
	s.toolStates = incrementalToolStatus{}
	s.toolStates.apply(s.res.msgs, 0)
}
