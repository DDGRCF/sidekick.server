package runtime

import (
	"log/slog"
	"os"
	"strings"
)

// Chat-routing trace for runtime sessions. Mirrors bridge.chatTrace so a single
// `[chat]` grep covers both hops: which session a message belongs to and how it
// was addressed.
const traceEnv = "SIDEKICK_CHAT_TRACE"

func traceVerbose() bool {
	switch strings.ToLower(strings.TrimSpace(os.Getenv(traceEnv))) {
	case "1", "true", "yes", "on":
		return true
	default:
		return false
	}
}

type traceFn func(area string, attrs ...any)

func newTrace(sid, tool string) traceFn {
	return func(area string, attrs ...any) {
		all := append([]any{"sid", sid, "tool", tool}, attrs...)
		if traceVerbose() {
			slog.Info("[chat] "+area, all...)
			return
		}
		slog.Debug("[chat] "+area, all...)
	}
}
