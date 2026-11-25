// Package logging configures the process-wide slog logger.
//
// Both binaries (sidekick-relay, sidekick-bridge) log through the default
// slog logger. Without an explicit handler that means a text handler on
// stderr at Info level with no source and no format choice, which is fine for
// a terminal and useless in `docker logs` or a journal scrape. Setup installs
// a handler the operator actually chose.
package logging

import (
	"io"
	"log/slog"
	"os"
	"strings"
)

// Options describes the handler to install.
type Options struct {
	// Level is one of debug, info, warn, error. Empty means info.
	Level string
	// Format is "text" or "json". Empty means text.
	Format string
	// Writer receives records. Nil means os.Stderr.
	Writer io.Writer
}

// ParseLevel maps a config string onto a slog level. Unknown values fall back
// to Info rather than failing a daemon start over a typo.
func ParseLevel(level string) slog.Level {
	switch strings.ToLower(strings.TrimSpace(level)) {
	case "debug":
		return slog.LevelDebug
	case "warn", "warning":
		return slog.LevelWarn
	case "error":
		return slog.LevelError
	default:
		return slog.LevelInfo
	}
}

// Setup installs a slog handler on the default logger and returns it, so
// callers can log the effective configuration.
func Setup(opts Options) *slog.Logger {
	w := opts.Writer
	if w == nil {
		w = os.Stderr
	}
	level := ParseLevel(opts.Level)

	hOpts := &slog.HandlerOptions{
		Level: level,
		// Source lines are for debugging; they cost a runtime.Callers per record.
		AddSource: level == slog.LevelDebug,
	}

	var handler slog.Handler
	if strings.EqualFold(strings.TrimSpace(opts.Format), "json") {
		handler = slog.NewJSONHandler(w, hOpts)
	} else {
		handler = slog.NewTextHandler(w, hOpts)
	}

	logger := slog.New(handler)
	slog.SetDefault(logger)
	return logger
}

// RedactQuery returns the path plus query string, minus the query on routes
// whose parameters are credentials or single-use codes.
func RedactQuery(path, rawQuery string) string {
	if rawQuery == "" {
		return path
	}
	for _, prefix := range []string{"/auth/", "/devices/enroll", "/admin/ui/"} {
		if strings.HasPrefix(path, prefix) {
			return path
		}
	}
	return path + "?" + rawQuery
}
