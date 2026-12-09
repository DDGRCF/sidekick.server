// Package state reads sidekick.nvim's persisted session metadata.
// The writer is Util.set_state in lua/sidekick/util.lua: one <key>.json file
// per key under stdpath("state")/sidekick, written atomically via a
// "<path>.tmp.<pid>.<hrtime>" rename, with "<path>.bak" backups.
package state

import (
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"syscall"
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
	RuntimePID   int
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
		info, _ := e.Info()
		rec, ok := parseFile(dir, e.Name(), info)
		if ok {
			recs = append(recs, rec)
		}
	}
	sort.SliceStable(recs, func(i, j int) bool {
		return recs[i].ModTime.After(recs[j].ModTime)
	})
	return recs, nil
}

// Read loads and validates a single persisted session record by key without
// scanning the entire state directory.
func Read(dir, key string) (Record, bool) {
	if strings.TrimSpace(dir) == "" || strings.TrimSpace(key) == "" ||
		filepath.Base(key) != key || strings.Contains(key, "..") ||
		strings.ContainsAny(key, `/\`) {
		return Record{}, false
	}
	return parseFile(dir, key+".json", nil)
}

type fileData struct {
	Tool         string          `json:"tool"`
	Cwd          string          `json:"cwd"`
	InstanceID   string          `json:"instance_id"`
	Title        string          `json:"title"`
	Conversation json.RawMessage `json:"conversation"`
	ForkedFrom   *ForkInfo       `json:"forked_from"`
	RuntimePID   int             `json:"runtime_pid"`
}

func parseFile(dir, name string, info fs.FileInfo) (Record, bool) {
	path := filepath.Join(dir, name)
	raw, err := os.ReadFile(path)
	if err != nil {
		return Record{}, false
	}
	var d fileData
	if err := json.Unmarshal(raw, &d); err != nil || d.Tool == "" || d.Cwd == "" {
		return Record{}, false
	}

	key := strings.TrimSuffix(name, ".json")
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
		RuntimePID: d.RuntimePID,
	}
	if len(d.Conversation) > 0 {
		rec.Conversation = parseConversation(d.Conversation)
	}
	if info == nil {
		info, _ = os.Stat(path)
	}
	if info != nil {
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

// Save atomically persists rec to dir/<rec.Key>.json matching sidekick.nvim's Util.set_state.
func Save(dir string, rec Record) error {
	if strings.TrimSpace(dir) == "" || strings.TrimSpace(rec.Key) == "" ||
		strings.TrimSpace(rec.Tool) == "" || strings.TrimSpace(rec.Cwd) == "" {
		return errors.New("state: dir, key, tool, and cwd are required")
	}
	if err := os.MkdirAll(dir, 0o755); err != nil {
		return err
	}
	var convRaw json.RawMessage
	if rec.Conversation != nil && strings.TrimSpace(rec.Conversation.ID) != "" {
		c := *rec.Conversation
		if c.Provider == "" {
			c.Provider = rec.Tool
		}
		if b, err := json.Marshal(c); err == nil {
			convRaw = b
		}
	}
	payload := struct {
		Tool         string          `json:"tool"`
		Cwd          string          `json:"cwd"`
		InstanceID   string          `json:"instance_id,omitempty"`
		Title        string          `json:"title,omitempty"`
		Conversation json.RawMessage `json:"conversation,omitempty"`
		ForkedFrom   *ForkInfo       `json:"forked_from,omitempty"`
		RuntimePID   int             `json:"runtime_pid,omitempty"`
	}{
		Tool:         rec.Tool,
		Cwd:          rec.Cwd,
		InstanceID:   rec.InstanceID,
		Title:        rec.Title,
		Conversation: convRaw,
		ForkedFrom:   rec.ForkedFrom,
		RuntimePID:   rec.RuntimePID,
	}
	data, err := json.Marshal(payload)
	if err != nil {
		return err
	}
	target := filepath.Join(dir, rec.Key+".json")
	tmp := fmt.Sprintf("%s.tmp.%d.%d", target, os.Getpid(), time.Now().UnixNano())
	if err := os.WriteFile(tmp, data, 0o600); err != nil {
		return err
	}
	if old, err := os.ReadFile(target); err == nil {
		_ = os.WriteFile(target+".bak", old, 0o600)
	}
	if err := os.Rename(tmp, target); err != nil {
		_ = os.Remove(tmp)
		return err
	}
	return nil
}

// NvimServerRecord describes one registered or live Neovim RPC server socket.
type NvimServerRecord struct {
	Server    string `json:"server"`
	Cwd       string `json:"cwd"`
	PID       int    `json:"pid"`
	UpdatedAt int64  `json:"updated_at"`
}

func pidAlive(pid int) bool {
	if pid <= 0 {
		return true
	}
	err := syscall.Kill(pid, 0)
	return err == nil || errors.Is(err, syscall.EPERM)
}

func parseNvimSocketPID(sock string) int {
	base := filepath.Base(sock)
	rest, ok := strings.CutPrefix(base, "nvim.")
	if !ok {
		return 0
	}
	pidStr, _, ok := strings.Cut(rest, ".")
	if !ok || pidStr == "" {
		return 0
	}
	pid, err := strconv.Atoi(pidStr)
	if err != nil || pid <= 0 {
		return 0
	}
	return pid
}

func procCwd(pid int) string {
	if pid <= 0 {
		return ""
	}
	cwd, err := os.Readlink(fmt.Sprintf("/proc/%d/cwd", pid))
	if err != nil || strings.TrimSpace(cwd) == "" {
		return ""
	}
	return filepath.Clean(cwd)
}

// ListNvimServers returns live registered Neovim RPC sockets from <dir>/nvim-servers.json
// supplemented by local $XDG_RUNTIME_DIR/nvim.*.0 sockets (excluding stale dead-PID sockets).
func ListNvimServers(dir string) []NvimServerRecord {
	bySrv := make(map[string]NvimServerRecord)
	if strings.TrimSpace(dir) != "" {
		raw, err := os.ReadFile(filepath.Join(dir, "nvim-servers.json"))
		if err == nil {
			var asMap map[string]NvimServerRecord
			if json.Unmarshal(raw, &asMap) == nil {
				for k, v := range asMap {
					if v.Server == "" {
						v.Server = k
					}
					if v.Server != "" && pidAlive(v.PID) {
						if _, err := os.Stat(v.Server); err == nil {
							if v.Cwd == "" && v.PID > 0 {
								v.Cwd = procCwd(v.PID)
							}
							bySrv[v.Server] = v
						}
					}
				}
			} else {
				var asSlice []NvimServerRecord
				if json.Unmarshal(raw, &asSlice) == nil {
					for _, v := range asSlice {
						if v.Server != "" && pidAlive(v.PID) {
							if _, err := os.Stat(v.Server); err == nil {
								if v.Cwd == "" && v.PID > 0 {
									v.Cwd = procCwd(v.PID)
								}
								bySrv[v.Server] = v
							}
						}
					}
				}
			}
		}
	}

	rtDir := os.Getenv("XDG_RUNTIME_DIR")
	if rtDir == "" {
		rtDir = fmt.Sprintf("/run/user/%d", os.Getuid())
	}
	if matches, err := filepath.Glob(filepath.Join(rtDir, "nvim.*.0")); err == nil {
		for _, sock := range matches {
			if _, ok := bySrv[sock]; ok {
				continue
			}
			pid := parseNvimSocketPID(sock)
			if pid > 0 && !pidAlive(pid) {
				continue
			}
			if info, err := os.Stat(sock); err == nil && info.Mode()&os.ModeSocket != 0 {
				bySrv[sock] = NvimServerRecord{
					Server:    sock,
					Cwd:       procCwd(pid),
					PID:       pid,
					UpdatedAt: info.ModTime().Unix(),
				}
			}
		}
	}

	out := make([]NvimServerRecord, 0, len(bySrv))
	for _, r := range bySrv {
		out = append(out, r)
	}
	sort.SliceStable(out, func(i, j int) bool {
		return out[i].UpdatedAt > out[j].UpdatedAt
	})
	return out
}
