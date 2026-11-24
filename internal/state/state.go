// Package state reads sidekick.nvim's persisted session metadata.
// The writer is Util.set_state in lua/sidekick/util.lua: one <key>.json file
// per key under stdpath("state")/sidekick, written atomically via a
// "<path>.tmp.<pid>.<hrtime>" rename, with "<path>.bak" backups.
package state

import (
	"encoding/json"
	"errors"
	"io/fs"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"time"

	"github.com/DDGRCF/sidekick.server/internal/sid"
)

// Record is one persisted sidekick session.
type Record struct {
	Key          string
	Tool         string
	Cwd          string
	InstanceID   string
	Title        string
	Conversation *Conversation
	ForkedFrom   *ForkInfo
	ModTime      time.Time
}

// Conversation is provider-native conversation metadata.
type Conversation struct {
	ID        string         `json:"id"`
	Provider  string         `json:"provider"`
	Resumable bool           `json:"resumable"`
	Data      map[string]any `json:"data"`
}

// ForkInfo describes the conversation a session was forked from.
type ForkInfo struct {
	Provider string `json:"provider"`
	ID       string `json:"id"`
	Title    string `json:"title"`
}

// DefaultDir returns sidekick.nvim's state directory:
// $XDG_STATE_HOME/<appname>/sidekick, else ~/.local/state/<appname>/sidekick,
// where appname is $NVIM_APPNAME or "nvim".
func DefaultDir() (string, error) {
	appname := os.Getenv("NVIM_APPNAME")
	if appname == "" {
		appname = "nvim"
	}
	base := os.Getenv("XDG_STATE_HOME")
	if base == "" {
		home, err := os.UserHomeDir()
		if err != nil {
			return "", err
		}
		base = filepath.Join(home, ".local", "state")
	}
	return filepath.Join(base, appname, "sidekick"), nil
}

// List returns all valid session records in dir, newest first by ModTime.
// Files that do not end in .json, fail to parse, or whose key does not match
// sid.SID(tool, cwd, instance_id) (or the legacy key without instance id)
// are skipped silently.
func List(dir string) ([]Record, error) {
	entries, err := os.ReadDir(dir)
	if err != nil {
		if errors.Is(err, fs.ErrNotExist) {
			return nil, nil
		}
		return nil, err
	}
	var recs []Record
	for _, e := range entries {
		if e.IsDir() || !strings.HasSuffix(e.Name(), ".json") {
			continue
		}
		rec, ok := parse(dir, e)
		if ok {
			recs = append(recs, rec)
		}
	}
	sort.SliceStable(recs, func(i, j int) bool {
		return recs[i].ModTime.After(recs[j].ModTime)
	})
	return recs, nil
}

type fileData struct {
	Tool         string          `json:"tool"`
	Cwd          string          `json:"cwd"`
	InstanceID   string          `json:"instance_id"`
	Title        string          `json:"title"`
	Conversation json.RawMessage `json:"conversation"`
	ForkedFrom   *ForkInfo       `json:"forked_from"`
}

func parse(dir string, e fs.DirEntry) (Record, bool) {
	path := filepath.Join(dir, e.Name())
	raw, err := os.ReadFile(path)
	if err != nil {
		return Record{}, false
	}
	var d fileData
	if err := json.Unmarshal(raw, &d); err != nil || d.Tool == "" || d.Cwd == "" {
		return Record{}, false
	}

	key := strings.TrimSuffix(e.Name(), ".json")
	full, err := sid.SID(d.Tool, d.Cwd, d.InstanceID)
	if err != nil {
		return Record{}, false
	}
	if key != full {
		legacy, lerr := sid.SID(d.Tool, d.Cwd, "")
		if lerr != nil || key != legacy {
			return Record{}, false
		}
	}

	rec := Record{
		Key:        key,
		Tool:       d.Tool,
		Cwd:        d.Cwd,
		InstanceID: d.InstanceID,
		Title:      d.Title,
		ForkedFrom: d.ForkedFrom,
	}
	if len(d.Conversation) > 0 {
		rec.Conversation = parseConversation(d.Conversation)
	}
	if info, err := e.Info(); err == nil {
		rec.ModTime = info.ModTime()
	}
	return rec, true
}

func parseConversation(raw json.RawMessage) *Conversation {
	var c Conversation
	if err := json.Unmarshal(raw, &c); err == nil {
		return &c
	}
	var s string
	if err := json.Unmarshal(raw, &s); err == nil {
		return &Conversation{ID: s}
	}
	return nil
}
