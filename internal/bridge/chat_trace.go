package bridge

import (
	"log/slog"
	"os"
	"strings"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

// Chat cross-talk (a reply from another session or conversation rendered in the
// wrong transcript) cannot be diagnosed from the phone screen: by the time the
// user sees it, the message has crossed relay -> subscribe -> replay -> draft
// arbitration -> Android Room. Every hop that decides *which session or
// conversation* a frame belongs to logs here, so one grep reconstructs the
// routing decision for one message.
//
// Level policy:
//   - Info: routing decisions (subscribe target, input redirect, conversation
//     binding, replay window, subscription generation, reset).
//   - Debug: per-message / per-draft traffic. Set SIDEKICK_CHAT_TRACE=1 to get
//     that traffic at Info without lowering the whole daemon to debug.
const chatTraceEnv = "SIDEKICK_CHAT_TRACE"

func chatTraceVerbose() bool {
	switch strings.ToLower(strings.TrimSpace(os.Getenv(chatTraceEnv))) {
	case "1", "true", "yes", "on":
		return true
	default:
		return false
	}
}

func chatTrace(area string, attrs ...any) {
	slog.Info("[chat] "+area, attrs...)
}

func chatTraceDebug(area string, attrs ...any) {
	if chatTraceVerbose() {
		slog.Info("[chat] "+area, attrs...)
		return
	}
	slog.Debug("[chat] "+area, attrs...)
}

func chatTraceWarn(area string, attrs ...any) {
	slog.Warn("[chat] "+area, attrs...)
}

// shortID trims identifiers so log lines stay greppable without wrapping.
func shortID(id string) string {
	if len(id) <= 12 {
		return id
	}
	return id[:12]
}

// shortText previews prompt text for logs; full prompts are never logged here.
func shortText(s string, limit int) string {
	s = strings.ReplaceAll(s, "\n", " ")
	s = strings.TrimSpace(s)
	if len(s) <= limit {
		return s
	}
	return s[:limit] + "…"
}

// seqOf returns the lowest (lowest=true) or highest seq in msgs, 0 when empty.
func seqOf(msgs []*sidekickv1.Message, lowest bool) uint64 {
	var out uint64
	for i, m := range msgs {
		if m == nil {
			continue
		}
		if i == 0 || (lowest && m.Seq < out) || (!lowest && m.Seq > out) {
			out = m.Seq
		}
	}
	return out
}
