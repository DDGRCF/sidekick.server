package agentstream

import (
	"context"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

// ClaudeAdapter translates Claude Code's structured project JSONL transcript
// into normalized Message and calm Draft lifecycle events without touching PTY output.
type ClaudeAdapter struct{}

// Tool returns "claude".
func (ClaudeAdapter) Tool() string { return "claude" }

// Watch streams Claude Code's native structured JSONL messages and turn activity.
func (ClaudeAdapter) Watch(ctx context.Context, req WatchRequest) (<-chan Event, error) {
	return watchStructuredParser(ctx, "claude", req)
}

func watchStructuredParser(ctx context.Context, defaultModel string, req WatchRequest) (<-chan Event, error) {
	msgCh, err := req.Parser.Watch(ctx, req.Handle)
	if err != nil {
		return nil, err
	}
	out := make(chan Event, 64)
	go func() {
		defer close(out)
		model := defaultModel
		for {
			select {
			case <-ctx.Done():
				return
			case ev, ok := <-msgCh:
				if !ok {
					return
				}
				if ev.Err != nil {
					sendEvent(ctx, out, Event{Err: ev.Err})
					continue
				}
				if ev.Reset {
					sendEvent(ctx, out, Event{Reset: true})
					continue
				}
				if ev.Message != nil {
					if ev.Message.GetModel() != "" {
						model = ev.Message.GetModel()
					}
					if !sendEvent(ctx, out, Event{Message: ev.Message}) {
						return
					}
					if emit, active, mod := inferDraftFromMessage(ev.Message, model); emit {
						sendEvent(ctx, out, Event{
							Draft: &sidekickv1.StreamingDraft{
								Active: active,
								Text:   "",
								Model:  mod,
							},
						})
					}
				}
			}
		}
	}()
	return out, nil
}
