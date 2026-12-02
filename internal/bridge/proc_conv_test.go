package bridge

import "testing"

func TestExtractConvIDFromFDPath(t *testing.T) {
	cases := []struct {
		name   string
		tool   string
		target string
		want   string
	}{
		{
			name:   "antigravity sqlite db",
			tool:   "antigravity",
			target: "/home/r/.gemini/antigravity-cli/conversations/5724d05e-9c2e-4e8f-a159-ca0f6e5931b6.db",
			want:   "5724d05e-9c2e-4e8f-a159-ca0f6e5931b6",
		},
		{
			name:   "antigravity wal",
			tool:   "agy",
			target: "/home/r/.gemini/antigravity-cli/conversations/5724d05e-9c2e-4e8f-a159-ca0f6e5931b6.db-wal",
			want:   "5724d05e-9c2e-4e8f-a159-ca0f6e5931b6",
		},
		{
			name:   "antigravity presence lock",
			tool:   "antigravity",
			target: "/home/r/.gemini/antigravity-cli/presence/5724d05e-9c2e-4e8f-a159-ca0f6e5931b6.lock",
			want:   "5724d05e-9c2e-4e8f-a159-ca0f6e5931b6",
		},
		{
			name:   "antigravity unrelated cache db",
			tool:   "antigravity",
			target: "/home/r/.gemini/antigravity-cli/conversation_summaries.db",
			want:   "",
		},
		{
			name:   "pi session jsonl",
			tool:   "pi",
			target: "/home/r/.pi/agent/sessions/--home-r-Scripts--/2026-11-30T15-56-03-893Z_01a22d2b-a1b2-7542-96c8-1b68e27534f6.jsonl",
			want:   "01a22d2b-a1b2-7542-96c8-1b68e27534f6",
		},
		{
			name:   "claude project jsonl",
			tool:   "claude",
			target: "/home/r/.claude/projects/-home-r-Scripts/claude-conv-1.jsonl",
			want:   "claude-conv-1",
		},
		{
			name:   "codex rollout jsonl",
			tool:   "codex",
			target: "/home/r/.codex/sessions/2026/12/02/rollout-2026-12-02T10-00-00-019b1234-5678-7000-8000-123456789abc.jsonl",
			want:   "019b1234-5678-7000-8000-123456789abc",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if got := extractConvIDFromFDPath(tc.tool, tc.target); got != tc.want {
				t.Fatalf("extractConvIDFromFDPath(%q, %q) = %q, want %q", tc.tool, tc.target, got, tc.want)
			}
		})
	}
}
