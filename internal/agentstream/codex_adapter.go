package agentstream

import (
	"bufio"
	"context"
	"encoding/json"
	"io"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/fsnotify/fsnotify"
)

// CodexAdapter translates OpenAI Codex CLI rollout JSONL transcripts:
//   - Structured response_item messages via CodexParser.Watch
//   - Real-time turn lifecycle via native event_msg records (task_started,
//     agent_message, task_complete, turn_aborted)
//
// It never reads PTY/tmux terminal screens.
type CodexAdapter struct{}

// Tool returns "codex".
func (CodexAdapter) Tool() string { return "codex" }

type codexRolloutRecord struct {
	Type    string          `json:"type"`
	Payload json.RawMessage `json:"payload"`
}

// Watch streams Codex's structured messages and native event_msg turn lifecycle.
func (CodexAdapter) Watch(ctx context.Context, req WatchRequest) (<-chan Event, error) {
	msgCh, err := req.Parser.Watch(ctx, req.Handle)
	if err != nil {
		return nil, err
	}

	out := make(chan Event, 64)
	var wg sync.WaitGroup
	var mu sync.Mutex
	model := "codex"

	emitDraft := func(active bool, text, thinking, status, m string) {
		mu.Lock()
		if m != "" {
			model = m
		}
		eff := model
		mu.Unlock()
		sendEvent(ctx, out, Event{
			Draft: &sidekickv1.StreamingDraft{
				Active:   active,
				Text:     text,
				Thinking: thinking,
				Status:   status,
				Model:    eff,
			},
		})
	}

	// Goroutine 1: Structured Codex response_item messages.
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
						model = ev.Message.GetModel()
						mu.Unlock()
					}
					if !sendEvent(ctx, out, Event{Message: ev.Message}) {
						return
					}
					if emit, draft := inferDraftDetails(ev.Message, model); emit {
						emitDraft(draft.Active, "", "", draft.Status, draft.Model)
					}
				}
			}
		}
	}()

	// Goroutine 2: Native Codex event_msg lifecycle tailer.
	if req.Handle.Path != "" {
		// Capture initial EOF offset synchronously BEFORE Watch returns so events
		// written immediately after Subscribe are never skipped.
		var initialOffset int64
		if info, serr := os.Stat(req.Handle.Path); serr == nil {
			initialOffset = info.Size()
		}
		wg.Add(1)
		go func() {
			defer wg.Done()
			watchCodexEventMsgs(ctx, req.Handle.Path, initialOffset, func(active bool, text, thinking, status, m string) {
				emitDraft(active, text, thinking, status, m)
			})
		}()
	}

	go func() {
		wg.Wait()
		close(out)
	}()
	return out, nil
}

func watchCodexEventMsgs(ctx context.Context, path string, initialOffset int64, onLifecycle func(active bool, text, thinking, status, model string)) {
	offset := initialOffset

	watcher, _ := fsnotify.NewWatcher()
	if watcher != nil {
		defer func() { _ = watcher.Close() }()
		_ = watcher.Add(filepath.Dir(path))
		_ = watcher.Add(path)
	}

	var partial string
	var curModel string
	var curThinking strings.Builder
	const draftMinInterval = 45 * time.Millisecond
	var lastEmitAt time.Time
	var lastStatus string
	type codexDraft struct {
		active   bool
		text     string
		thinking string
		status   string
		model    string
	}
	var pendingDraft *codexDraft

	emitLifecycle := func(active bool, text, thinking, status, model string, force bool) {
		now := time.Now()
		if force || !active || status != lastStatus || lastEmitAt.IsZero() || now.Sub(lastEmitAt) >= draftMinInterval {
			lastEmitAt = now
			lastStatus = status
			pendingDraft = nil
			onLifecycle(active, text, thinking, status, model)
		} else {
			pendingDraft = &codexDraft{active: active, text: text, thinking: thinking, status: status, model: model}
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
		}
		if info.Size() == offset {
			return
		}
		if _, err := f.Seek(offset, io.SeekStart); err != nil {
			return
		}
		reader := bufio.NewReader(f)
		for {
			line, rerr := reader.ReadString('\n')
			if len(line) > 0 {
				if strings.HasSuffix(line, "\n") {
					full := strings.TrimSpace(partial + strings.TrimRight(line, "\r\n"))
					partial = ""
					offset += int64(len(line))
					if full != "" {
						var rec codexRolloutRecord
						if json.Unmarshal([]byte(full), &rec) == nil {
							switch rec.Type {
							case "turn_context":
								var tc struct {
									Model string `json:"model"`
								}
								if json.Unmarshal(rec.Payload, &tc) == nil && tc.Model != "" {
									curModel = tc.Model
								}
							case "event_msg":
								var ev struct {
									Type    string `json:"type"`
									Message string `json:"message"`
									Text    string `json:"text"`
								}
								if json.Unmarshal(rec.Payload, &ev) == nil {
									switch ev.Type {
									case "task_started", "user_message":
										curThinking.Reset()
										emitLifecycle(true, "", "", "思考中…", curModel, true)
									case "agent_reasoning":
										delta := strings.TrimSpace(ev.Text)
										if delta == "" {
											delta = strings.TrimSpace(ev.Message)
										}
										if delta != "" {
											if curThinking.Len() > 0 {
												curThinking.WriteString("\n")
											}
											curThinking.WriteString(delta)
										}
										emitLifecycle(true, "", curThinking.String(), "思考中…", curModel, false)
									case "exec_command_begin":
										emitLifecycle(true, "", curThinking.String(), "正在运行命令…", curModel, true)
									case "agent_message":
										txt := strings.TrimSpace(ev.Message)
										if txt == "" {
											txt = strings.TrimSpace(ev.Text)
										}
										if txt != "" {
											emitLifecycle(true, txt, curThinking.String(), "正在生成回复…", curModel, false)
										}
									case "task_complete", "turn_aborted":
										curThinking.Reset()
										emitLifecycle(false, "", "", "", curModel, true)
									}
								}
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
	}

	ticker := time.NewTicker(60 * time.Millisecond)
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
				readNew()
			}
		case <-ticker.C:
			readNew()
			if pendingDraft != nil && time.Since(lastEmitAt) >= draftMinInterval {
				emitLifecycle(pendingDraft.active, pendingDraft.text, pendingDraft.thinking, pendingDraft.status, pendingDraft.model, true)
			}
		}
	}
}
