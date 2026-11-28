package runtime

import (
	"bytes"
	"encoding/json"
	"os"
	"path/filepath"
	"testing"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

func TestResolveLocalDefaultRuntimeMode(t *testing.T) {
	home := t.TempDir()
	cwd := filepath.Join(home, "repo")
	if err := os.MkdirAll(cwd, 0o755); err != nil {
		t.Fatal(err)
	}

	// Pi defaults to full-access to match native local interactive execution.
	if got := resolveLocalDefaultRuntimeMode("pi", cwd, "", nil, home); got != sidekickv1.RuntimeMode_RUNTIME_MODE_FULL_ACCESS {
		t.Fatalf("pi default = %v, want FULL_ACCESS", got)
	}
	if got := resolveLocalDefaultRuntimeMode("pi", cwd, "approval-required", nil, home); got != sidekickv1.RuntimeMode_RUNTIME_MODE_APPROVAL_REQUIRED {
		t.Fatalf("pi global override = %v, want APPROVAL_REQUIRED", got)
	}
	if got := resolveLocalDefaultRuntimeMode("pi", cwd, "full-access", map[string]string{"pi": "auto-accept-edits"}, home); got != sidekickv1.RuntimeMode_RUNTIME_MODE_AUTO_ACCEPT_EDITS {
		t.Fatalf("pi per-tool override = %v, want AUTO_ACCEPT_EDITS", got)
	}

	// Codex reads ~/.codex/config.toml approval_policy.
	codexDir := filepath.Join(home, ".codex")
	if err := os.MkdirAll(codexDir, 0o755); err != nil {
		t.Fatal(err)
	}
	for pol, want := range map[string]sidekickv1.RuntimeMode{
		"never":      sidekickv1.RuntimeMode_RUNTIME_MODE_FULL_ACCESS,
		"on-request": sidekickv1.RuntimeMode_RUNTIME_MODE_AUTO,
		"untrusted":  sidekickv1.RuntimeMode_RUNTIME_MODE_APPROVAL_REQUIRED,
	} {
		if err := os.WriteFile(filepath.Join(codexDir, "config.toml"), []byte("approval_policy = \""+pol+"\"\n"), 0o600); err != nil {
			t.Fatal(err)
		}
		if got := resolveLocalDefaultRuntimeMode("codex", cwd, "", nil, home); got != want {
			t.Fatalf("codex approval_policy=%q -> %v, want %v", pol, got, want)
		}
	}

	// Claude precedence: cwd/.claude/settings.local.json > cwd/.claude/settings.json > home/.claude/settings.json.
	if err := os.MkdirAll(filepath.Join(home, ".claude"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(cwd, ".claude"), 0o755); err != nil {
		t.Fatal(err)
	}
	_ = os.WriteFile(filepath.Join(home, ".claude", "settings.json"), []byte(`{"permissions":{"defaultMode":"default"}}`), 0o600)
	if got := resolveLocalDefaultRuntimeMode("claude", cwd, "", nil, home); got != sidekickv1.RuntimeMode_RUNTIME_MODE_APPROVAL_REQUIRED {
		t.Fatalf("claude home setting = %v, want APPROVAL_REQUIRED", got)
	}
	_ = os.WriteFile(filepath.Join(cwd, ".claude", "settings.json"), []byte(`{"permissions":{"defaultMode":"acceptEdits"}}`), 0o600)
	if got := resolveLocalDefaultRuntimeMode("claude", cwd, "", nil, home); got != sidekickv1.RuntimeMode_RUNTIME_MODE_AUTO_ACCEPT_EDITS {
		t.Fatalf("claude project setting = %v, want AUTO_ACCEPT_EDITS", got)
	}
	_ = os.WriteFile(filepath.Join(cwd, ".claude", "settings.local.json"), []byte(`{"permissions":{"defaultMode":"bypassPermissions"}}`), 0o600)
	if got := resolveLocalDefaultRuntimeMode("claude", cwd, "", nil, home); got != sidekickv1.RuntimeMode_RUNTIME_MODE_FULL_ACCESS {
		t.Fatalf("claude project local setting = %v, want FULL_ACCESS", got)
	}
}

type nopWriteCloser struct {
	bytes.Buffer
}

func (nopWriteCloser) Close() error { return nil }

func TestACPAutoApprovesPermissionUnderFullAccess(t *testing.T) {
	var out nopWriteCloser
	proc := &stdioProc{stdin: &out}
	spec := StartSpec{
		SID:  "antigravity 1234",
		Tool: "antigravity",
		Cwd:  "/repo",
	}
	sess := &acpRPCSession{
		sessionBase: newSessionBase(spec, sidekickv1.RuntimeMode_RUNTIME_MODE_FULL_ACCESS),
		proc:        proc,
		pending:     make(map[string]*acpPendingCall),
		srvReqs:     make(map[string]acpServerReq),
	}
	params := json.RawMessage(`{"toolCall":{"title":"Run pwd","kind":"command","rawInput":{"cmd":"pwd"}},"options":[{"optionId":"allow-1","name":"Allow","kind":"allow_once"}]}`)
	sess.handleServerRequest(jsonRPCResponse{
		ID:     json.RawMessage(`42`),
		Method: "session/request_permission",
		Params: params,
	})
	if len(sess.PendingRequests()) != 0 {
		t.Fatalf("expected 0 pending requests under FULL_ACCESS, got %d", len(sess.PendingRequests()))
	}
	if !bytes.Contains(out.Bytes(), []byte(`"optionId":"allow-1"`)) {
		t.Fatalf("expected auto-approve write to stdin, got %q", out.String())
	}
}
