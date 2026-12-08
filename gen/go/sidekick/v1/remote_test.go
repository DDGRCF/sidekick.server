package sidekickv1_test

import (
	"testing"

	"google.golang.org/protobuf/proto"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

func TestAgentDefaultFrameRoundTrip(t *testing.T) {
	in := &sidekickv1.Frame{
		Version: sidekickv1.ProtocolVersion_PROTOCOL_VERSION_2,
		Id:      77,
		Body: &sidekickv1.Frame_SetAgentDefault{
			SetAgentDefault: &sidekickv1.SetAgentDefaultRequest{
				Tool: "pi", Model: "openai/gpt-5", ThinkingLevel: "xhigh",
			},
		},
	}
	raw, err := proto.Marshal(in)
	if err != nil {
		t.Fatal(err)
	}
	out := &sidekickv1.Frame{}
	if err := proto.Unmarshal(raw, out); err != nil {
		t.Fatal(err)
	}
	if !proto.Equal(in, out) {
		t.Fatalf("round trip mismatch: in=%v out=%v", in, out)
	}
}

func TestFrameRoundTrip(t *testing.T) {
	in := &sidekickv1.Frame{
		Version: sidekickv1.ProtocolVersion_PROTOCOL_VERSION_1,
		Id:      42,
		Body: &sidekickv1.Frame_SessionStarted{
			SessionStarted: &sidekickv1.StartSessionResponse{
				Session: &sidekickv1.Session{
					Id:         "codex 59bb842411d a947bb91",
					Tool:       "codex",
					Cwd:        "/home/r/Scripts/sidekick.nvim",
					InstanceId: "a947bb91",
					Title:      "test session",
					Conversation: &sidekickv1.Conversation{
						Id:        "01a03978-33ec-77e1-af76-0dae846c77ae",
						Provider:  "codex",
						Resumable: true,
					},
					Live: true,
				},
			},
		},
	}

	data, err := proto.Marshal(in)
	if err != nil {
		t.Fatalf("marshal: %v", err)
	}
	out := &sidekickv1.Frame{}
	if err := proto.Unmarshal(data, out); err != nil {
		t.Fatalf("unmarshal: %v", err)
	}
	if !proto.Equal(in, out) {
		t.Fatalf("round trip mismatch:\n in: %v\nout: %v", in, out)
	}
}
