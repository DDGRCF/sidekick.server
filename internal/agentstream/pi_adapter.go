package agentstream

import (
	"bufio"
	"context"
	"encoding/json"
	"io"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/fsnotify/fsnotify"
)

// PiAdapter translates Pi's native sideband extension stream (`sk/extensions/pi-sidekick.ts`)
// for real-time token-by-token text_delta streaming, merged with Pi's authoritative JSONL
// session transcript watcher. It never reads terminal/PTY output.
type PiAdapter struct{}

// Tool returns "pi".
func (PiAdapter) Tool() string { return "pi" }

type piSidebandEvent struct {
	Type         string `json:"type"`
	Role         string `json:"role"`
	Model        string `json:"model"`
	ContentIndex int    `json:"contentIndex"`
	Delta        string `json:"delta"`
	Content      string `json:"content"`
	ToolName     string `json:"toolName"`
	Kind         string `json:"kind"`
	Aborted      bool   `json:"aborted"`
}

// ResolvePiEventsPath computes the sideband NDJSON events path written by pi-sidekick.ts.
func ResolvePiEventsPath(req WatchRequest) string {
	if req.ControlPath != "" {
		if strings.HasSuffix(req.ControlPath, ".events.jsonl") {
			return req.ControlPath
		}
		if strings.HasSuffix(req.ControlPath, ".json") {
			return strings.TrimSuffix(req.ControlPath, ".json") + ".events.jsonl"
		}
		return req.ControlPath + ".events.jsonl"
	}
	if req.StateDir != "" && req.Handle.ConversationID != "" {
		return filepath.Join(req.StateDir, "pi", req.Handle.ConversationID+".events.jsonl")
	}
	return ""
}

// Watch merges Pi's authoritative JSONL transcript watcher with Pi's live
// sideband token-streaming event log (when available).
func (PiAdapter) Watch(ctx context.Context, req WatchRequest) (<-chan Event, error) {
	msgCh, err := req.Parser.Watch(ctx, req.Handle)
	if err != nil {
		return nil, err
	}

	out := make(chan Event, 64)
	eventsPath := ResolvePiEventsPath(req)

	var wg sync.WaitGroup
	var mu sync.Mutex
	sidebandSeen := false
	lastModel := "pi"

	emitDraft := func(active bool, text, thinking, status, model string) {
		mu.Lock()
		if model != "" {
			lastModel = model
		}
		effModel := lastModel
		mu.Unlock()
		sendEvent(ctx, out, Event{
			Draft: &sidekickv1.StreamingDraft{
				Active:   active,
				Text:     text,
				Thinking: thinking,
				Status:   status,
				Model:    effModel,
			},
		})
	}

	// Goroutine 1: Authoritative Pi JSONL session transcript watcher.
	wg.Add(1)
	go func() {
		defer wg.Done()
		for {
			select {
			case <-ctx.Done():
				return
			case ev, ok := <-msgCh:
				if !ok {
					return
				}
				if ev.Err != nil {
					sendEvent(ctx, out, Event{Err: ev.Err})
					continue
				}
				if ev.Reset {
					sendEvent(ctx, out, Event{Reset: true})
					continue
				}
				if ev.Message != nil {
					if ev.Message.GetModel() != "" {
						mu.Lock()
						lastModel = ev.Message.GetModel()
						mu.Unlock()
					}
					if !sendEvent(ctx, out, Event{Message: ev.Message}) {
						return
					}
					// If sideband extension isn't active (e.g. external Pi session),
					// still infer clean calm active/idle draft state from committed messages.
					mu.Lock()
					hasSideband := sidebandSeen
					modelNow := lastModel
					mu.Unlock()
					if !hasSideband {
						if emit, draft := inferDraftDetails(ev.Message, modelNow); emit {
							emitDraft(draft.Active, "", "", draft.Status, draft.Model)
						}
					} else if ev.Message.GetRole() == sidekickv1.Role_ROLE_ASSISTANT &&
						(messageHasInteractiveQuestion(ev.Message) || (messageHasText(ev.Message) && !messageHasNonQuestionToolCall(ev.Message))) {
						emitDraft(false, "", "", "", ev.Message.GetModel())
					}
				}
			}
		}
	}()

	// Goroutine 2: Pi native sideband token-by-token event stream (`pi-sidekick.ts`).
	if eventsPath != "" {
		// Capture initial EOF offset synchronously BEFORE Watch returns so events
		// written immediately after Subscribe are never skipped.
		var initialOffset int64
		if info, serr := os.Stat(eventsPath); serr == nil {
			initialOffset = info.Size()
		}
		wg.Add(1)
		go func() {
			defer wg.Done()
			watchPiSidebandFile(ctx, eventsPath, initialOffset, func(snap piDraftSnapshot) {
				mu.Lock()
				sidebandSeen = true
				if snap.model != "" {
					lastModel = snap.model
				}
				mu.Unlock()
				emitDraft(snap.active, snap.text, snap.thinking, snap.status, snap.model)
			})
		}()
	}

	go func() {
		wg.Wait()
		close(out)
	}()

	return out, nil
}

type piDraftSnapshot struct {
	active   bool
	text     string
	thinking string
	status   string
	model    string
}

type piStreamAccumulator struct {
	textBlocks     map[int]*strings.Builder
	thinkingBlocks map[int]*strings.Builder
	active         bool
	status         string
	model          string
	lastEmitted    piDraftSnapshot
	hasEmitted     bool
}

func newPiStreamAccumulator() *piStreamAccumulator {
	return &piStreamAccumulator{
		textBlocks:     make(map[int]*strings.Builder),
		thinkingBlocks: make(map[int]*strings.Builder),
	}
}

func (a *piStreamAccumulator) resetBlocks() {
	clear(a.textBlocks)
	clear(a.thinkingBlocks)
}

func joinOrderedBlocks(blocks map[int]*strings.Builder) string {
	if len(blocks) == 0 {
		return ""
	}
	keys := make([]int, 0, len(blocks))
	for k := range blocks {
		keys = append(keys, k)
	}
	sort.Ints(keys)
	var parts []string
	for _, k := range keys {
		s := strings.TrimSpace(blocks[k].String())
		if s != "" {
			parts = append(parts, s)
		}
	}
	return strings.Join(parts, "\n\n")
}

func trimThinkingTail(s string, maxRunes int) string {
	runes := []rune(s)
	if len(runes) <= maxRunes {
		return s
	}
	return "…" + string(runes[len(runes)-maxRunes:])
}

func (a *piStreamAccumulator) snapshot() piDraftSnapshot {
	if !a.active {
		return piDraftSnapshot{active: false, model: a.model}
	}
	return piDraftSnapshot{
		active:   true,
		text:     joinOrderedBlocks(a.textBlocks),
		thinking: trimThinkingTail(joinOrderedBlocks(a.thinkingBlocks), 1600),
		status:   a.status,
		model:    a.model,
	}
}

func (a *piStreamAccumulator) apply(rec piSidebandEvent) (dirty bool) {
	if rec.Model != "" {
		a.model = rec.Model
	}
	switch rec.Type {
	case "agent_start":
		a.resetBlocks()
		a.active = true
		a.status = "思考中…"
		return true
	case "message_start":
		if strings.EqualFold(rec.Role, "assistant") {
			a.resetBlocks()
			a.active = true
			a.status = "思考中…"
			return true
		}
	case "thinking_start":
		if _, ok := a.thinkingBlocks[rec.ContentIndex]; !ok {
			a.thinkingBlocks[rec.ContentIndex] = &strings.Builder{}
		}
		a.active = true
		if a.status == "" {
			a.status = "思考中…"
		}
		return true
	case "thinking_delta":
		a.active = true
		a.status = "思考中…"
		if rec.Delta != "" {
			b, ok := a.thinkingBlocks[rec.ContentIndex]
			if !ok {
				b = &strings.Builder{}
				a.thinkingBlocks[rec.ContentIndex] = b
			}
			b.WriteString(rec.Delta)
			return true
		}
	case "thinking_end":
		if rec.Content != "" {
			b := &strings.Builder{}
			b.WriteString(rec.Content)
			a.thinkingBlocks[rec.ContentIndex] = b
			return true
		}
	case "text_start":
		if _, ok := a.textBlocks[rec.ContentIndex]; !ok {
			a.textBlocks[rec.ContentIndex] = &strings.Builder{}
		}
		a.active = true
		a.status = "正在生成回复…"
		return true
	case "text_delta":
		if rec.Delta == "" {
			return false
		}
		b, ok := a.textBlocks[rec.ContentIndex]
		if !ok {
			b = &strings.Builder{}
			a.textBlocks[rec.ContentIndex] = b
		}
		b.WriteString(rec.Delta)
		a.active = true
		a.status = "正在生成回复…"
		return true
	case "text_end":
		if rec.Content != "" {
			b := &strings.Builder{}
			b.WriteString(rec.Content)
			a.textBlocks[rec.ContentIndex] = b
			a.active = true
			return true
		}
	case "toolcall_start", "tool_execution_start":
		a.active = true
		if rec.ToolName != "" {
			a.status = "正在运行工具 " + rec.ToolName + "…"
		} else {
			a.status = "正在执行工具…"
		}
		return true
	case "tool_execution_end":
		if a.active {
			a.status = "思考中…"
			return true
		}
	case "ui_prompt_start", "agent_settled":
		a.resetBlocks()
		a.status = ""
		if a.active {
			a.active = false
			return true
		}
		a.active = false
	case "message_end":
		if strings.EqualFold(rec.Role, "assistant") {
			a.resetBlocks()
		}
	}
	return false
}

func (a *piStreamAccumulator) takeIfChanged() (piDraftSnapshot, bool) {
	cur := a.snapshot()
	if a.hasEmitted && cur == a.lastEmitted {
		return piDraftSnapshot{}, false
	}
	a.lastEmitted = cur
	a.hasEmitted = true
	return cur, true
}

func watchPiSidebandFile(ctx context.Context, path string, initialOffset int64, onSnapshot func(piDraftSnapshot)) {
	offset := initialOffset

	watcher, _ := fsnotify.NewWatcher()
	if watcher != nil {
		defer func() { _ = watcher.Close() }()
		_ = watcher.Add(filepath.Dir(path))
		_ = watcher.Add(path)
	}

	acc := newPiStreamAccumulator()
	var partial string
	const draftMinInterval = 45 * time.Millisecond
	var lastEmitAt time.Time
	var pendingSnap *piDraftSnapshot

	emitSnap := func(snap piDraftSnapshot, force bool) {
		now := time.Now()
		if force || !snap.active || snap.status != acc.lastEmitted.status || lastEmitAt.IsZero() || now.Sub(lastEmitAt) >= draftMinInterval {
			lastEmitAt = now
			pendingSnap = nil
			onSnapshot(snap)
		} else {
			cp := snap
			pendingSnap = &cp
		}
	}

	readNew := func() {
		f, err := os.Open(path)
		if err != nil {
			return
		}
		defer func() { _ = f.Close() }()
		info, err := f.Stat()
		if err != nil {
			return
		}
		if info.Size() < offset {
			offset = 0
			partial = ""
			acc.resetBlocks()
		}
		if info.Size() == offset {
			return
		}
		if _, err := f.Seek(offset, io.SeekStart); err != nil {
			return
		}
		reader := bufio.NewReader(f)
		batchDirty := false
		for {
			line, rerr := reader.ReadString('\n')
			if len(line) > 0 {
				if strings.HasSuffix(line, "\n") {
					full := partial + strings.TrimRight(line, "\r\n")
					partial = ""
					offset += int64(len(line))
					full = strings.TrimSpace(full)
					if full != "" {
						var rec piSidebandEvent
						if json.Unmarshal([]byte(full), &rec) == nil && rec.Type != "" {
							wasActive := acc.active
							if acc.apply(rec) {
								batchDirty = true
							}
							// Flush immediately on active -> inactive boundary (ui_prompt_start / agent_settled)
							// so a turn end is never merged away by a subsequent event.
							if wasActive && !acc.active {
								if snap, ok := acc.takeIfChanged(); ok {
									emitSnap(snap, true)
								}
								batchDirty = false
							}
						}
					}
				} else {
					partial += line
					offset += int64(len(line))
				}
			}
			if rerr != nil {
				break
			}
		}
		if batchDirty {
			if snap, ok := acc.takeIfChanged(); ok {
				emitSnap(snap, false)
			}
		} else if pendingSnap != nil && time.Since(lastEmitAt) >= draftMinInterval {
			emitSnap(*pendingSnap, true)
		}
	}

	ticker := time.NewTicker(40 * time.Millisecond)
	defer ticker.Stop()

	var wEvents <-chan fsnotify.Event
	var wErrors <-chan error
	if watcher != nil {
		wEvents = watcher.Events
		wErrors = watcher.Errors
	}

	for {
		select {
		case <-ctx.Done():
			return
		case _, ok := <-wErrors:
			if !ok {
				wErrors = nil
			}
		case ev, ok := <-wEvents:
			if !ok {
				wEvents = nil
				continue
			}
			if filepath.Clean(ev.Name) == filepath.Clean(path) {
				if watcher != nil && ev.Has(fsnotify.Create) {
					_ = watcher.Add(path)
				}
				readNew()
			}
		case <-ticker.C:
			readNew()
			if pendingSnap != nil && time.Since(lastEmitAt) >= draftMinInterval {
				emitSnap(*pendingSnap, true)
			}
		}
	}
}
