package agentstream

import "context"

// AntigravityAdapter translates Google Antigravity CLI (`agy`) native structured
// transcript.jsonl steps (USER_INPUT, PLANNER_RESPONSE, GENERIC tool results)
// into normalized Message and calm Draft lifecycle events. Never reads PTY output.
type AntigravityAdapter struct{}

// Tool returns "antigravity".
func (AntigravityAdapter) Tool() string { return "antigravity" }

// Watch streams Antigravity's structured transcript messages and turn activity.
func (AntigravityAdapter) Watch(ctx context.Context, req WatchRequest) (<-chan Event, error) {
	return watchStructuredParser(ctx, "antigravity", req)
}
