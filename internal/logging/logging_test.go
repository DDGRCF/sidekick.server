package logging

import (
	"bytes"
	"encoding/json"
	"log/slog"
	"strings"
	"testing"
)

func TestParseLevel(t *testing.T) {
	cases := map[string]slog.Level{
		"debug":   slog.LevelDebug,
		"DEBUG":   slog.LevelDebug,
		" warn ":  slog.LevelWarn,
		"warning": slog.LevelWarn,
		"error":   slog.LevelError,
		"info":    slog.LevelInfo,
		"bogus":   slog.LevelInfo,
		"":        slog.LevelInfo,
	}
	for in, want := range cases {
		if got := ParseLevel(in); got != want {
			t.Fatalf("ParseLevel(%q) = %v, want %v", in, got, want)
		}
	}
}

func TestSetupJSONEmitsStructuredRecords(t *testing.T) {
	var buf bytes.Buffer
	logger := Setup(Options{Level: "debug", Format: "json", Writer: &buf})

	logger.Info("http", "method", "GET", "status", 200)

	var rec map[string]any
	if err := json.Unmarshal(bytes.TrimSpace(buf.Bytes()), &rec); err != nil {
		t.Fatalf("not JSON: %v (%q)", err, buf.String())
	}
	if rec["msg"] != "http" || rec["level"] != "INFO" {
		t.Fatalf("record = %v", rec)
	}
	if rec["status"] != float64(200) {
		t.Fatalf("status = %v", rec["status"])
	}
	// Debug level must carry a source location; Info must not.
	if _, ok := rec["source"]; !ok {
		t.Fatal("debug records should include source")
	}

	buf.Reset()
	Setup(Options{Level: "info", Format: "json", Writer: &buf}).Debug("dropped")
	if buf.Len() != 0 {
		t.Fatalf("debug record leaked at info level: %q", buf.String())
	}
}

func TestSetupTextFormat(t *testing.T) {
	var buf bytes.Buffer
	Setup(Options{Level: "warn", Format: "text", Writer: &buf}).Warn("dev login used", "ip", "127.0.0.1")

	out := buf.String()
	if !strings.HasPrefix(out, "time=") || !strings.Contains(out, "level=WARN") || !strings.Contains(out, "dev login used") {
		t.Fatalf("text record = %q", out)
	}
}

func TestRedactQueryDropsCredentialParams(t *testing.T) {
	cases := []struct {
		path, query, want string
	}{
		{"/auth/github/callback", "code=secret&state=x", "/auth/github/callback"},
		{"/devices/enroll/poll", "token=secret", "/devices/enroll/poll"},
		{"/admin/ui/users/", "x=1", "/admin/ui/users/"},
		{"/devices", "kind=phone", "/devices?kind=phone"},
		{"/admin/audit", "limit=50", "/admin/audit?limit=50"},
	}
	for _, c := range cases {
		if got := RedactQuery(c.path, c.query); got != c.want {
			t.Fatalf("RedactQuery(%q,%q) = %q, want %q", c.path, c.query, got, c.want)
		}
	}
}
