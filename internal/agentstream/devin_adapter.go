package agentstream

import "context"

// DevinAdapter translates Devin CLI's native SQLite sessions.db message_nodes
// main chain into normalized Message and calm Draft lifecycle events. Never reads PTY output.
type DevinAdapter struct{}

// Tool returns "devin".
func (DevinAdapter) Tool() string { return "devin" }

// Watch streams Devin's structured SQLite messages and turn activity.
func (DevinAdapter) Watch(ctx context.Context, req WatchRequest) (<-chan Event, error) {
	return watchStructuredParser(ctx, "devin", req)
}
