package runtime

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"regexp"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"time"
	"unicode/utf8"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/state"
	"google.golang.org/protobuf/proto"
)

type stdioProc struct {
	cmd     *exec.Cmd
	stdin   io.WriteCloser
	stdout  io.ReadCloser
	writeMu sync.Mutex
	once    sync.Once
	done    chan struct{}
}

func startStdioProc(ctx context.Context, spec StartSpec, bin string, args []string, extraEnv map[string]string) (*stdioProc, error) {
	var (
		cmd *exec.Cmd
		err error
	)
	if spec.CmdFactory != nil {
		cmd, err = spec.CmdFactory(ctx, spec.Tool, spec.Cwd, args, extraEnv)
		if err != nil {
			return nil, err
		}
	} else {
		if resolved, rerr := ResolveToolBinary(bin); rerr == nil {
			bin = resolved
		}
		// Use context.Background for long-lived child lifecycle; Close() terminates its process group.
		cmd = exec.Command(bin, args...)
		cmd.Dir = spec.Cwd
		if len(extraEnv) > 0 {
			env := os.Environ()
			for k, v := range extraEnv {
				env = append(env, k+"="+v)
			}
			cmd.Env = env
		}
	}
	if cmd.SysProcAttr == nil {
		cmd.SysProcAttr = &syscall.SysProcAttr{Setpgid: true}
	} else {
		cmd.SysProcAttr.Setpgid = true
	}

	stdin, err := cmd.StdinPipe()
	if err != nil {
		return nil, fmt.Errorf("stdin pipe: %w", err)
	}
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		_ = stdin.Close()
		return nil, fmt.Errorf("stdout pipe: %w", err)
	}
	// Discard stderr asynchronously via cmd.Stderr = io.Discard when unset so noisy MCP startup logs never stall stdio.
	if cmd.Stderr == nil {
		cmd.Stderr = io.Discard
	}
	if err := cmd.Start(); err != nil {
		_ = stdin.Close()
		_ = stdout.Close()
		return nil, fmt.Errorf("start %s: %w", bin, err)
	}

	p := &stdioProc{
		cmd:    cmd,
		stdin:  stdin,
		stdout: stdout,
		done:   make(chan struct{}),
	}
	go func() {
		_ = cmd.Wait()
		close(p.done)
	}()
	return p, nil
}

func (p *stdioProc) alive() bool {
	if p == nil {
		return false
	}
	if p.done != nil {
		select {
		case <-p.done:
			return false
		default:
		}
	}
	p.writeMu.Lock()
	defer p.writeMu.Unlock()
	return p.stdin != nil
}

func (p *stdioProc) writeLine(v any) error {
	if !p.alive() {
		return errors.New("agent process has exited")
	}
	raw, err := json.Marshal(v)
	if err != nil {
		return err
	}
	raw = append(raw, '\n')
	p.writeMu.Lock()
	defer p.writeMu.Unlock()
	if p.stdin == nil {
		return errors.New("stdio closed")
	}
	_, err = p.stdin.Write(raw)
	return err
}

func (p *stdioProc) readLines(ctx context.Context, onLine func([]byte)) {
	r := bufio.NewReaderSize(p.stdout, 64*1024)
	for {
		select {
		case <-ctx.Done():
			return
		default:
		}
		line, err := r.ReadBytes('\n')
		if len(line) > 0 {
			trimmed := strings.TrimRight(string(line), "\r\n")
			if strings.TrimSpace(trimmed) != "" {
				onLine([]byte(trimmed))
			}
		}
		if err != nil {
			return
		}
	}
}

func (p *stdioProc) close() error {
	p.once.Do(func() {
		if p.stdin != nil {
			_ = p.stdin.Close()
		}
		if p.cmd != nil && p.cmd.Process != nil {
			pid := p.cmd.Process.Pid
			if pgid, err := syscall.Getpgid(pid); err == nil && pgid == pid {
				_ = syscall.Kill(-pgid, syscall.SIGTERM)
			} else {
				_ = p.cmd.Process.Signal(syscall.SIGTERM)
			}
			select {
			case <-p.done:
			case <-time.After(1 * time.Second):
				if pgid, err := syscall.Getpgid(pid); err == nil && pgid == pid {
					_ = syscall.Kill(-pgid, syscall.SIGKILL)
				} else {
					_ = p.cmd.Process.Kill()
				}
				select {
				case <-p.done:
				case <-time.After(500 * time.Millisecond):
				}
			}
		}
	})
	return nil
}

// subscriber owns its delivery order. The previous design snapshotted the
// backlog under the session lock and drained it from a second goroutine while
// live events were written to the same channel directly, so a message appended
// during subscription could overtake the backlog it was supposed to follow.
// It also blocked the session mutex on a full channel, stalling history reads,
// appends and draft updates together.
//
// Now every event goes through one queue drained by one writer goroutine:
// order is snapshot-then-live, and nothing blocks while holding b.mu.
type subscriber struct {
	notifyOnly bool
	ch         chan Event
	wake       chan struct{}

	mu      sync.Mutex
	queue   []Event
	closed  bool
	dropped int
}

const subscriberQueueSoftLimit = 4096

func (s *subscriber) push(ev Event) {
	if s.notifyOnly {
		if ev.Message != nil {
			return
		}
		if d := ev.Draft; d != nil {
			ev.Draft = &sidekickv1.StreamingDraft{Active: d.Active, Status: d.Status}
		}
	}
	s.mu.Lock()
	if s.closed {
		s.mu.Unlock()
		return
	}
	// Only collapse contiguous snapshots under backpressure. A terminal
	// event must survive even when a committed message is at the tail.
	if n := len(s.queue); n >= 32 && ev.Draft != nil {
		last := s.queue[n-1].Draft
		if last != nil && last.Active && last.TurnId == ev.Draft.TurnId {
			s.queue[n-1] = ev
			s.mu.Unlock()
			return
		}
		if n >= subscriberQueueSoftLimit && ev.Draft.Active {
			s.dropped++
			s.mu.Unlock()
			return
		}
	}
	s.queue = append(s.queue, ev)
	s.mu.Unlock()
	select {
	case s.wake <- struct{}{}:
	default:
	}
}

func (s *subscriber) close() {
	s.mu.Lock()
	if s.closed {
		s.mu.Unlock()
		return
	}
	s.closed = true
	s.mu.Unlock()
	select {
	case s.wake <- struct{}{}:
	default:
	}
}

// run drains the queue in order and is the only writer on s.ch. It closes the
// channel on exit so the consumer sees a clean end after the final event.
func (s *subscriber) run(ctx context.Context) {
	defer close(s.ch)
	for {
		s.mu.Lock()
		if len(s.queue) == 0 {
			done := s.closed
			s.mu.Unlock()
			if done {
				return
			}
			select {
			case <-ctx.Done():
				return
			case <-s.wake:
			}
			continue
		}
		ev := s.queue[0]
		s.queue[0] = Event{}
		s.queue = s.queue[1:]
		if len(s.queue) == 0 {
			s.queue = nil
		}
		s.mu.Unlock()
		select {
		case s.ch <- ev:
		case <-ctx.Done():
			return
		}
	}
}

type baseHolder interface {
	basePtr() *sessionBase
}

func extractSessionBase(s Session) *sessionBase {
	if h, ok := s.(baseHolder); ok {
		return h.basePtr()
	}
	return nil
}

type sessionBase struct {
	commands        []*sidekickv1.SlashCommand
	commandsChecked time.Time
	sid             string
	tool            string
	cwd             string
	instanceID      string
	stateDir        string
	cmdFactory      CommandFactory

	mu               sync.Mutex
	onQuota          func(tool string, q *sidekickv1.QuotaInfo)
	convID           string
	title            string
	lastReplyPreview string
	lastActivityMs   int64
	activitySinceMs  int64
	turnStartedMs    int64
	closed           bool
	runtimePID       int

	cfg          *sidekickv1.SessionConfig
	draft        *sidekickv1.StreamingDraft
	messages     []*sidekickv1.Message
	requests     map[string]*sidekickv1.RuntimeRequest
	requestOrder []string
	trace        traceFn
	approvedKeys map[string]bool
	subs         map[*subscriber]struct{}

	draftFlushTimer *time.Timer
	draftDirty      bool
	reqSeq          atomic.Uint64
	stopping        atomic.Bool

	compactActive       bool
	compactSeq          uint64
	compactID           string
	compactBeforeTokens uint64
	compactInstructions string
}

var (
	previewCodeFenceRe  = regexp.MustCompile("(?m)^\\s*```[\\w+-]*\\s*$")
	previewLinkRe       = regexp.MustCompile(`!?\[([^\]]*)\]\([^)]+\)`)
	previewInlineCodeRe = regexp.MustCompile("`([^`]*)`")
	previewHeadingRe    = regexp.MustCompile(`(?m)^\s{0,3}#{1,6}\s+`)
	previewQuoteRe      = regexp.MustCompile(`(?m)^\s{0,3}>\s?`)
	previewListRe       = regexp.MustCompile(`(?m)^\s{0,3}(?:[-*+]|\d+\.)\s+`)
	previewSpaceRe      = regexp.MustCompile(`\s+`)
)

// MessageReplyPreview extracts a plain-text, single-line summary from an assistant message.
func MessageReplyPreview(m *sidekickv1.Message, maxRunes int) string {
	if m == nil || m.GetRole() != sidekickv1.Role_ROLE_ASSISTANT {
		return ""
	}
	if maxRunes <= 0 {
		maxRunes = 180
	}
	var rawParts []string
	for _, p := range m.GetParts() {
		if tp := p.GetText(); tp != nil {
			if t := strings.TrimSpace(tp.GetText()); t != "" {
				rawParts = append(rawParts, t)
			}
		}
	}
	if len(rawParts) == 0 {
		return ""
	}
	txt := strings.Join(rawParts, "\n")
	txt = previewCodeFenceRe.ReplaceAllString(txt, " ")
	txt = previewLinkRe.ReplaceAllString(txt, "$1")
	txt = previewInlineCodeRe.ReplaceAllString(txt, "$1")
	txt = previewHeadingRe.ReplaceAllString(txt, "")
	txt = previewQuoteRe.ReplaceAllString(txt, "")
	txt = previewListRe.ReplaceAllString(txt, "")
	txt = strings.NewReplacer("**", "", "__", "", "~~", "").Replace(txt)
	txt = strings.TrimSpace(previewSpaceRe.ReplaceAllString(txt, " "))
	if txt == "" {
		return ""
	}
	runes := []rune(txt)
	if len(runes) <= maxRunes {
		return txt
	}
	if maxRunes <= 1 {
		return "…"
	}
	return strings.TrimSpace(string(runes[:maxRunes-1])) + "…"
}

func (b *sessionBase) updateReplyPreviewLocked(m *sidekickv1.Message) {
	if p := MessageReplyPreview(m, 180); p != "" {
		b.lastReplyPreview = p
	}
}

func (b *sessionBase) protoSessionLocked() *sidekickv1.Session {
	var conv *sidekickv1.Conversation
	if b.convID != "" {
		conv = &sidekickv1.Conversation{
			Id:        b.convID,
			Provider:  b.tool,
			Resumable: true,
		}
	}
	act, statusText, sinceMs := b.activityLocked()
	return &sidekickv1.Session{
		Id:                  b.sid,
		Tool:                b.tool,
		Cwd:                 b.cwd,
		InstanceId:          b.instanceID,
		Title:               b.title,
		Conversation:        conv,
		Backend:             sidekickv1.Backend_BACKEND_RPC,
		Live:                !b.closed,
		AttachedLocally:     false,
		LastActivityUnixMs:  b.lastActivityMs,
		Activity:            act,
		StatusText:          statusText,
		ActivitySinceUnixMs: sinceMs,
		LastReplyPreview:    b.lastReplyPreview,
	}
}

func newSessionBase(spec StartSpec, defaultMode sidekickv1.RuntimeMode) *sessionBase {
	now := time.Now().UnixMilli()
	if defaultMode == sidekickv1.RuntimeMode_RUNTIME_MODE_UNSPECIFIED {
		defaultMode = sidekickv1.RuntimeMode_RUNTIME_MODE_APPROVAL_REQUIRED
	}
	b := &sessionBase{
		sid:             spec.SID,
		tool:            spec.Tool,
		cwd:             spec.Cwd,
		instanceID:      spec.InstanceID,
		stateDir:        spec.StateDir,
		cmdFactory:      spec.CmdFactory,
		convID:          spec.ResumeConvID,
		title:           defaultTitle(spec.Tool, spec.Cwd),
		lastActivityMs:  now,
		activitySinceMs: now,
		requests:        make(map[string]*sidekickv1.RuntimeRequest),
		approvedKeys:    make(map[string]bool),
		subs:            make(map[*subscriber]struct{}),
		trace:           newTrace(spec.SID, spec.Tool),
		cfg: &sidekickv1.SessionConfig{
			SessionId:   spec.SID,
			RuntimeMode: defaultMode,
			SupportedRuntimeModes: []sidekickv1.RuntimeMode{
				sidekickv1.RuntimeMode_RUNTIME_MODE_APPROVAL_REQUIRED,
				sidekickv1.RuntimeMode_RUNTIME_MODE_AUTO_ACCEPT_EDITS,
				sidekickv1.RuntimeMode_RUNTIME_MODE_AUTO,
				sidekickv1.RuntimeMode_RUNTIME_MODE_FULL_ACCESS,
			},
			SupportsInterrupt: true,
		},
	}
	b.seedMessages(spec.InitialMessages)
	return b
}

func (b *sessionBase) basePtr() *sessionBase { return b }
func (b *sessionBase) ID() string            { return b.sid }
func (b *sessionBase) Tool() string          { return b.tool }
func (b *sessionBase) Cwd() string           { return b.cwd }

func (b *sessionBase) activityLocked() (sidekickv1.SessionActivity, string, int64) {
	for _, id := range b.requestOrder {
		req, ok := b.requests[id]
		if !ok || req.Resolved {
			continue
		}
		if req.Kind == sidekickv1.RuntimeRequestKind_RUNTIME_REQUEST_KIND_APPROVAL {
			txt := strings.TrimSpace(req.Title)
			if txt == "" {
				if tn := strings.TrimSpace(req.ToolName); tn != "" {
					txt = "申请执行 " + tn
				} else {
					txt = "等待审批"
				}
			}
			return sidekickv1.SessionActivity_SESSION_ACTIVITY_WAITING_APPROVAL, txt, b.activitySinceMs
		}
	}
	for _, id := range b.requestOrder {
		req, ok := b.requests[id]
		if !ok || req.Resolved {
			continue
		}
		if req.Kind == sidekickv1.RuntimeRequestKind_RUNTIME_REQUEST_KIND_USER_INPUT {
			txt := ""
			if n := len(req.Questions); n > 0 {
				txt = fmt.Sprintf("%d 个问题等待你的选择", n)
			} else if t := strings.TrimSpace(req.Title); t != "" {
				txt = t
			} else {
				txt = "等待你的选择"
			}
			return sidekickv1.SessionActivity_SESSION_ACTIVITY_WAITING_INPUT, txt, b.activitySinceMs
		}
	}
	if b.cfg != nil && b.cfg.IsRunning {
		txt := "正在处理…"
		if b.draft != nil && b.draft.Active && strings.TrimSpace(b.draft.Status) != "" {
			txt = strings.TrimSpace(b.draft.Status)
		}
		return sidekickv1.SessionActivity_SESSION_ACTIVITY_WORKING, txt, b.activitySinceMs
	}
	return sidekickv1.SessionActivity_SESSION_ACTIVITY_IDLE, "", b.lastActivityMs
}

func (b *sessionBase) ProtoSession() *sidekickv1.Session {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.protoSessionLocked()
}

func (b *sessionBase) Config() *sidekickv1.SessionConfig {
	b.mu.Lock()
	defer b.mu.Unlock()
	if b.cfg == nil {
		return nil
	}
	return proto.Clone(b.cfg).(*sidekickv1.SessionConfig)
}

func (b *sessionBase) currentModel() string {
	b.mu.Lock()
	defer b.mu.Unlock()
	if b.cfg == nil {
		return ""
	}
	return b.cfg.GetModel()
}

func (b *sessionBase) seedMessages(msgs []*sidekickv1.Message) {
	b.mu.Lock()
	defer b.mu.Unlock()
	if len(b.messages) > 0 {
		return
	}
	for _, m := range msgs {
		cp := proto.Clone(m).(*sidekickv1.Message)
		cp.Seq = uint64(len(b.messages) + 1)
		b.messages = append(b.messages, cp)
		b.updateReplyPreviewLocked(cp)
	}
}

// Messages are appended in seq order. Seek once while holding b.mu.
func (b *sessionBase) afterLocked(seq uint64) int {
	if seq == 0 {
		return 0
	}
	n := len(b.messages)
	if n == 0 || seq >= b.messages[n-1].Seq {
		return n
	}
	return sort.Search(n, func(i int) bool { return b.messages[i].Seq > seq })
}

func (b *sessionBase) Messages(afterSeq uint64, limit uint32) []*sidekickv1.Message {
	b.mu.Lock()
	defer b.mu.Unlock()
	if limit == 0 || limit > 500 {
		limit = 500
	}
	var out []*sidekickv1.Message
	for _, m := range b.messages[b.afterLocked(afterSeq):] {
		out = append(out, proto.Clone(m).(*sidekickv1.Message))
		if uint32(len(out)) >= limit {
			break
		}
	}
	return out
}

// MessagesPage mirrors history.Registry.GetMessagesPage semantics over in-memory
// runtime messages:
//   - afterSeq == 0 && beforeSeq == 0: newest trailing `limit` messages
//   - afterSeq > 0: messages strictly newer than afterSeq (capped at `limit`)
//   - beforeSeq > 0: newest `limit` messages strictly older than beforeSeq
//
// It always returns the true latest sequence number (`latestSeq`) so callers do
// not mistake "caught up" for empty history or trigger spurious resets.
func (b *sessionBase) MessagesPage(afterSeq, beforeSeq uint64, limit uint32) ([]*sidekickv1.Message, bool, uint64) {
	b.mu.Lock()
	defer b.mu.Unlock()
	if limit == 0 || limit > 500 {
		limit = 500
	}
	n := len(b.messages)
	if n == 0 {
		return nil, false, 0
	}
	latestSeq := b.messages[n-1].Seq

	cloneSlice := func(items []*sidekickv1.Message) []*sidekickv1.Message {
		out := make([]*sidekickv1.Message, len(items))
		for i, m := range items {
			out[i] = proto.Clone(m).(*sidekickv1.Message)
		}
		return out
	}

	if beforeSeq > 0 {
		end := b.afterLocked(beforeSeq - 1)
		startBound := b.afterLocked(afterSeq)
		if end <= startBound {
			return nil, false, latestSeq
		}
		start := startBound
		if end-startBound > int(limit) {
			start = end - int(limit)
		}
		return cloneSlice(b.messages[start:end]), start > startBound, latestSeq
	}

	if afterSeq > 0 {
		start := b.afterLocked(afterSeq)
		if start >= n {
			return nil, false, latestSeq
		}
		end := start + int(limit)
		hasMore := false
		if end < n {
			hasMore = true
		} else {
			end = n
		}
		return cloneSlice(b.messages[start:end]), hasMore, latestSeq
	}

	start := 0
	if n > int(limit) {
		start = n - int(limit)
	}
	return cloneSlice(b.messages[start:n]), start > 0, latestSeq
}

func (b *sessionBase) LatestUserSeq() uint64 {
	b.mu.Lock()
	defer b.mu.Unlock()
	for i := len(b.messages) - 1; i >= 0; i-- {
		if b.messages[i].GetRole() == sidekickv1.Role_ROLE_USER {
			return b.messages[i].GetSeq()
		}
	}
	return 0
}

func (b *sessionBase) PendingRequests() []*sidekickv1.RuntimeRequest {
	b.mu.Lock()
	defer b.mu.Unlock()
	out := make([]*sidekickv1.RuntimeRequest, 0, len(b.requests))
	for _, id := range b.requestOrder {
		if req, ok := b.requests[id]; ok && !req.Resolved {
			out = append(out, proto.Clone(req).(*sidekickv1.RuntimeRequest))
		}
	}
	return out
}

func (b *sessionBase) Subscribe(ctx context.Context, afterSeq uint64) <-chan Event {
	return b.SubscribeWindow(ctx, afterSeq, 0, false)
}

// SubscribeWindow atomically queues the requested tail before live events.
// Never truncate recovery from a known cursor.
func (b *sessionBase) SubscribeWindow(ctx context.Context, afterSeq uint64, tail uint32, notifyOnly bool) <-chan Event {
	out := make(chan Event, 128)
	sub := &subscriber{notifyOnly: notifyOnly, ch: out, wake: make(chan struct{}, 1)}

	b.mu.Lock()
	if b.closed {
		b.mu.Unlock()
		close(out)
		return out
	}
	b.subs[sub] = struct{}{}
	// Snapshot backlog + current live state synchronously under lock, then queue
	// it: live events appended from here on land behind it in the same queue.
	if b.cfg != nil {
		sub.push(Event{Config: proto.Clone(b.cfg).(*sidekickv1.SessionConfig)})
	}
	if !notifyOnly {
		start := b.afterLocked(afterSeq)
		if afterSeq == 0 && tail > 0 && uint64(tail) < uint64(len(b.messages)) {
			start = len(b.messages) - int(tail)
		}
		for _, m := range b.messages[start:] {
			sub.push(Event{Message: proto.Clone(m).(*sidekickv1.Message)})
		}
	}
	if b.draft != nil && b.draft.Active {
		sub.push(Event{Draft: proto.Clone(b.draft).(*sidekickv1.StreamingDraft)})
	}
	for _, id := range b.requestOrder {
		if req, ok := b.requests[id]; ok && !req.Resolved {
			sub.push(Event{Request: proto.Clone(req).(*sidekickv1.RuntimeRequest)})
		}
	}
	b.mu.Unlock()

	go func() {
		defer func() {
			b.mu.Lock()
			delete(b.subs, sub)
			b.mu.Unlock()
		}()
		sub.run(ctx)
	}()
	return out
}

func (b *sessionBase) emitLocked(ev Event) {
	for sub := range b.subs {
		sub.push(ev)
	}
}

func (b *sessionBase) isClosed() bool {
	if b == nil {
		return true
	}
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.closed
}

// commitAssistantParts preserves the provider's block order. Tool calls need
// separate messages for later status updates. Keep adjacent prose together.
func (b *sessionBase) commitAssistantParts(id, model string, parts []*sidekickv1.Part, commitTool func(*sidekickv1.ToolCallPart)) bool {
	hasTools := false
	start := 0
	for i, p := range parts {
		tc := p.GetToolCall()
		if tc == nil {
			continue
		}
		if i > start {
			b.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, id, model, parts[start:i]...)
			id = "" // Assign a unique local id to each subsequent prose block.
		}
		hasTools = true
		commitTool(tc)
		start = i + 1
	}
	if start < len(parts) {
		b.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, id, model, parts[start:]...)
	}
	return hasTools
}

func (b *sessionBase) appendMessage(role sidekickv1.Role, id, model string, parts ...*sidekickv1.Part) *sidekickv1.Message {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.appendMessageLocked(role, id, model, parts...)
}

func (b *sessionBase) appendMessageLocked(role sidekickv1.Role, id, model string, parts ...*sidekickv1.Part) *sidekickv1.Message {
	if len(parts) == 0 {
		return nil
	}
	b.lastActivityMs = time.Now().UnixMilli()
	seq := uint64(len(b.messages) + 1)
	if id == "" {
		id = fmt.Sprintf("%s-%d", b.tool, seq)
	}
	msg := &sidekickv1.Message{
		Seq:           seq,
		Id:            id,
		Role:          role,
		Model:         model,
		CreatedUnixMs: b.lastActivityMs,
		Parts:         parts,
	}
	b.messages = append(b.messages, msg)
	b.updateReplyPreviewLocked(msg)
	b.flushPendingDraftBeforeCommitLocked()
	b.emitLocked(Event{Message: proto.Clone(msg).(*sidekickv1.Message)})
	return msg
}

// updateMessage rewrites the message at seq in place.
//
// Callers address a message through a cached call id -> seq map. Providers
// reuse call ids across turns (and reset their id space on resume), so a stale
// entry points at a message that belongs to an earlier turn. Overwriting it
// rewrote history: an old bubble changed its content and the new turn lost its
// own message. When the target's id does not match the id the caller is
// updating, a new message is appended instead and returned — the caller sees a
// different Seq and re-points its map.
func (b *sessionBase) updateMessage(seq uint64, role sidekickv1.Role, id, model string, parts ...*sidekickv1.Part) *sidekickv1.Message {
	b.mu.Lock()
	defer b.mu.Unlock()
	if seq == 0 || int(seq) > len(b.messages) || len(parts) == 0 {
		return nil
	}
	cur := b.messages[seq-1]
	if id != "" && cur.Id != "" && cur.Id != id {
		appended := b.appendMessageLocked(role, id, model, parts...)
		if b.trace != nil {
			b.trace("message.update.conflict",
				"seq", seq,
				"targetId", cur.Id,
				"updateId", id,
				"appendedSeq", appended.GetSeq(),
			)
		}
		return appended
	}
	b.lastActivityMs = time.Now().UnixMilli()
	if id != "" {
		cur.Id = id
	}
	if model != "" {
		cur.Model = model
	}
	if role != sidekickv1.Role_ROLE_UNSPECIFIED {
		cur.Role = role
	}
	cur.Parts = parts
	b.updateReplyPreviewLocked(cur)
	b.flushPendingDraftBeforeCommitLocked()
	b.emitLocked(Event{Message: proto.Clone(cur).(*sidekickv1.Message)})
	return cur
}

func tailString(s string, maxBytes int) string {
	if maxBytes <= 0 || len(s) <= maxBytes {
		return s
	}
	cut := s[len(s)-maxBytes:]
	for len(cut) > 0 && !utf8.RuneStart(cut[0]) {
		cut = cut[1:]
	}
	if idx := strings.IndexByte(cut, '\n'); idx >= 0 && idx+1 < len(cut) {
		cut = cut[idx+1:]
	}
	return "…\n" + cut
}

func (b *sessionBase) emitConfigLocked() {
	if b.cfg == nil {
		return
	}
	b.emitLocked(Event{Config: proto.Clone(b.cfg).(*sidekickv1.SessionConfig)})
}

func (b *sessionBase) persistStateLocked() {
	if b.stateDir == "" || b.sid == "" || b.tool == "" || b.cwd == "" {
		return
	}
	var conv *state.Conversation
	if b.convID != "" {
		conv = &state.Conversation{
			ID:        b.convID,
			Provider:  b.tool,
			Resumable: true,
		}
	}
	_ = state.Save(b.stateDir, state.Record{
		Key:          b.sid,
		Tool:         b.tool,
		Cwd:          b.cwd,
		InstanceID:   b.instanceID,
		Title:        b.title,
		Conversation: conv,
		RuntimePID:   b.runtimePID,
	})
}

func (b *sessionBase) PersistState() {
	b.mu.Lock()
	b.persistStateLocked()
	b.mu.Unlock()
}

func (b *sessionBase) setConversationID(cid string) {
	if strings.TrimSpace(cid) == "" {
		return
	}
	b.mu.Lock()
	if b.convID == cid {
		b.mu.Unlock()
		return
	}
	b.convID = cid
	b.persistStateLocked()
	b.emitLocked(Event{Updated: b.protoSessionLocked()})
	b.mu.Unlock()
}

func (b *sessionBase) setRunning(running bool) {
	b.mu.Lock()
	defer b.mu.Unlock()
	now := time.Now().UnixMilli()
	b.lastActivityMs = now
	if b.cfg == nil || b.cfg.IsRunning == running {
		return
	}
	b.activitySinceMs = now
	b.cfg.IsRunning = running
	if running {
		// Only a fresh turn restarts the clock: the agent re-reports running on
		// every config push, and the client renders elapsed time from here.
		if b.turnStartedMs == 0 {
			b.turnStartedMs = now
		}
	} else {
		b.turnStartedMs = 0
	}
	b.cfg.TurnStartedUnixMs = b.turnStartedMs
	if !running {
		b.emitLocked(Event{Updated: b.protoSessionLocked()})
	}
	b.emitConfigLocked()
}

// updateDraftCoalesced merges streaming draft state and flushes every 40ms (or immediately when active flips).
func (b *sessionBase) updateDraftCoalesced(draft *sidekickv1.StreamingDraft) {
	if draft.Active && b.stopping.Load() {
		return
	}
	b.mu.Lock()
	defer b.mu.Unlock()
	if b.closed {
		return
	}
	prevActive := b.draft != nil && b.draft.Active
	b.draft = proto.Clone(draft).(*sidekickv1.StreamingDraft)
	b.lastActivityMs = time.Now().UnixMilli()

	// Emit state transitions immediately (starting/clearing streaming).
	if prevActive != b.draft.Active || (b.draft.Active && b.draft.Text == "" && b.draft.Thinking == "") {
		if b.draftFlushTimer != nil {
			b.draftFlushTimer.Stop()
			b.draftFlushTimer = nil
		}
		b.draftDirty = false
		b.emitLocked(Event{Draft: proto.Clone(b.draft).(*sidekickv1.StreamingDraft)})
		return
	}

	b.draftDirty = true
	if b.draftFlushTimer == nil {
		b.draftFlushTimer = time.AfterFunc(40*time.Millisecond, func() {
			b.mu.Lock()
			defer b.mu.Unlock()
			b.draftFlushTimer = nil
			if b.closed || !b.draftDirty || b.draft == nil {
				return
			}
			b.draftDirty = false
			b.emitLocked(Event{Draft: proto.Clone(b.draft).(*sidekickv1.StreamingDraft)})
		})
	}
}

func (b *sessionBase) flushDraftNow() {
	b.mu.Lock()
	defer b.mu.Unlock()
	if b.draftFlushTimer != nil {
		b.draftFlushTimer.Stop()
		b.draftFlushTimer = nil
	}
	b.draftDirty = false
	if b.draft != nil {
		b.emitLocked(Event{Draft: proto.Clone(b.draft).(*sidekickv1.StreamingDraft)})
	}
}

// flushPendingDraftBeforeCommitLocked keeps a coalesced draft from overtaking the
// message that commits it. The 40ms flush timer fires on its own schedule, so a
// commit landing inside that window used to emit the message first and the stale
// draft afterwards — the phone then re-opened a streaming bubble under text that
// was already committed. Emitting the pending draft first restores "draft, then
// commit" for every subscriber.
func (b *sessionBase) flushPendingDraftBeforeCommitLocked() {
	if b.draftFlushTimer != nil {
		b.draftFlushTimer.Stop()
		b.draftFlushTimer = nil
	}
	if !b.draftDirty || b.draft == nil {
		return
	}
	b.draftDirty = false
	b.emitLocked(Event{Draft: proto.Clone(b.draft).(*sidekickv1.StreamingDraft)})
}

func (b *sessionBase) hasOpenRequests() bool {
	b.mu.Lock()
	defer b.mu.Unlock()
	return len(b.requests) > 0
}

func (b *sessionBase) openRequest(req *sidekickv1.RuntimeRequest) {
	if req == nil || req.RequestId == "" {
		return
	}
	b.mu.Lock()
	defer b.mu.Unlock()
	cp := proto.Clone(req).(*sidekickv1.RuntimeRequest)
	cp.Resolved = false
	if _, exists := b.requests[cp.RequestId]; !exists {
		b.requestOrder = append(b.requestOrder, cp.RequestId)
	}
	b.requests[cp.RequestId] = cp
	b.activitySinceMs = time.Now().UnixMilli()
	b.emitLocked(Event{Request: proto.Clone(cp).(*sidekickv1.RuntimeRequest)})
	if b.draft != nil && b.draft.Active {
		status := "等待输入…"
		if cp.Kind == sidekickv1.RuntimeRequestKind_RUNTIME_REQUEST_KIND_APPROVAL {
			status = "等待审批…"
		}
		if b.draft.Status != status {
			b.draft.Status = status
			b.emitLocked(Event{Draft: proto.Clone(b.draft).(*sidekickv1.StreamingDraft)})
		}
	}
}

func (b *sessionBase) resolveRequest(reqID string) {
	b.mu.Lock()
	defer b.mu.Unlock()
	req, ok := b.requests[reqID]
	if !ok {
		req = &sidekickv1.RuntimeRequest{RequestId: reqID}
	} else {
		req = proto.Clone(req).(*sidekickv1.RuntimeRequest)
	}
	req.Resolved = true
	delete(b.requests, reqID)
	b.activitySinceMs = time.Now().UnixMilli()
	b.emitLocked(Event{Request: req})
	if len(b.requests) == 0 && ((b.draft != nil && b.draft.Active) || (b.cfg != nil && b.cfg.IsRunning)) {
		if b.draft == nil {
			b.draft = &sidekickv1.StreamingDraft{Active: true, Model: b.cfg.GetModel()}
		} else if !b.draft.Active {
			b.draft.Active = true
		}
		b.draft.Status = "继续执行…"
		b.emitLocked(Event{Draft: proto.Clone(b.draft).(*sidekickv1.StreamingDraft)})
	}
}

func (b *sessionBase) approvalCacheKey(toolName string) string {
	return strings.ToLower(strings.TrimSpace(toolName))
}

func (b *sessionBase) isToolApprovedForSession(toolName string) bool {
	b.mu.Lock()
	defer b.mu.Unlock()
	if b.cfg != nil && b.cfg.RuntimeMode == sidekickv1.RuntimeMode_RUNTIME_MODE_FULL_ACCESS {
		return true
	}
	return b.approvedKeys[b.approvalCacheKey(toolName)]
}

func (b *sessionBase) markToolApprovedForSession(toolName string) {
	b.mu.Lock()
	defer b.mu.Unlock()
	b.approvedKeys[b.approvalCacheKey(toolName)] = true
}

func (b *sessionBase) markClosed(reason string) {
	b.mu.Lock()
	if b.closed {
		b.mu.Unlock()
		return
	}
	b.closed = true
	b.runtimePID = 0
	b.persistStateLocked()
	if b.draftFlushTimer != nil {
		b.draftFlushTimer.Stop()
		b.draftFlushTimer = nil
	}
	if b.compactActive {
		seq := b.compactSeq
		cid := b.compactID
		b.compactActive = false
		b.compactSeq = 0
		b.compactID = ""
		b.compactBeforeTokens = 0
		b.compactInstructions = ""
		part := &sidekickv1.Part{
			Kind: &sidekickv1.Part_SystemEvent{SystemEvent: &sidekickv1.SystemEventPart{
				Kind:    "compact_failed",
				Title:   "上下文压缩失败",
				Detail:  "会话已关闭，压缩中断",
				IsError: true,
			}},
		}
		if seq > 0 && int(seq) <= len(b.messages) {
			cur := b.messages[seq-1]
			if cid == "" || cur.Id == "" || cur.Id == cid {
				cur.Parts = []*sidekickv1.Part{part}
				b.emitLocked(Event{Message: proto.Clone(cur).(*sidekickv1.Message)})
			}
		}
	}
	if b.cfg != nil {
		b.cfg.IsRunning = false
		b.cfg.TurnStartedUnixMs = 0
		b.turnStartedMs = 0
	}
	for id, req := range b.requests {
		cp := proto.Clone(req).(*sidekickv1.RuntimeRequest)
		cp.Resolved = true
		b.emitLocked(Event{Request: cp})
		delete(b.requests, id)
	}
	b.emitLocked(Event{Closed: &sidekickv1.SessionClosed{Reason: reason}})
	for sub := range b.subs {
		// The writer owns the channel: it flushes what is already queued (including
		// the Closed event above) and then closes it.
		sub.close()
		delete(b.subs, sub)
	}
	b.mu.Unlock()
}

func (b *sessionBase) nextID(prefix string) string {
	return fmt.Sprintf("%s-%d", prefix, b.reqSeq.Add(1))
}

func formatCompactTokenCount(n uint64) string {
	switch {
	case n >= 1_000_000:
		tenths := (n * 10) / 1_000_000
		if tenths%10 == 0 {
			return fmt.Sprintf("%dM", tenths/10)
		}
		return fmt.Sprintf("%.1fM", float64(tenths)/10.0)
	case n >= 1_000:
		tenths := (n * 10) / 1_000
		if tenths%10 == 0 {
			return fmt.Sprintf("%dk", tenths/10)
		}
		return fmt.Sprintf("%.1fk", float64(tenths)/10.0)
	default:
		return fmt.Sprintf("%d", n)
	}
}

func truncateRunes(s string, maxRunes int) string {
	s = strings.TrimSpace(s)
	if maxRunes <= 0 || s == "" {
		return s
	}
	runes := []rune(s)
	if len(runes) <= maxRunes {
		return s
	}
	if maxRunes <= 1 {
		return "…"
	}
	return strings.TrimSpace(string(runes[:maxRunes-1])) + "…"
}

// ErrCompactBusy is returned when a compaction request overlaps an active
// compaction or running agent turn on the same session.
var ErrCompactBusy = errors.New("当前会话正在压缩或执行任务，请等待完成后再试")

func (b *sessionBase) beginCompact(model, instructions string) (uint64, string, error) {
	trimmedInstr := strings.TrimSpace(instructions)
	b.mu.Lock()
	if b.closed {
		b.mu.Unlock()
		return 0, "", errors.New("会话已关闭，无法压缩上下文")
	}
	if b.compactActive {
		seq, id := b.compactSeq, b.compactID
		b.mu.Unlock()
		return seq, id, ErrCompactBusy
	}
	if b.cfg != nil && b.cfg.GetIsRunning() {
		b.mu.Unlock()
		return 0, "", ErrCompactBusy
	}
	before := b.cfg.GetContextUsage().GetUsedTokens()
	cid := b.nextID("compact")
	b.compactActive = true
	b.compactID = cid
	b.compactBeforeTokens = before
	b.compactInstructions = trimmedInstr
	b.mu.Unlock()

	msg := b.appendMessage(sidekickv1.Role_ROLE_SYSTEM, cid, model, &sidekickv1.Part{
		Kind: &sidekickv1.Part_SystemEvent{SystemEvent: &sidekickv1.SystemEventPart{
			Kind:   "compact_started",
			Title:  "正在压缩上下文…",
			Detail: truncateRunes(trimmedInstr, 48),
		}},
	})
	var seq uint64
	if msg != nil {
		seq = msg.Seq
	}
	b.mu.Lock()
	if b.compactID == cid {
		b.compactSeq = seq
	}
	b.mu.Unlock()
	b.setRunning(true)
	return seq, cid, nil
}

func (b *sessionBase) isCompactActive() bool {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.compactActive
}

func (b *sessionBase) setCompactBeforeTokens(tokens uint64) {
	if tokens == 0 {
		return
	}
	b.mu.Lock()
	if b.compactActive && b.compactBeforeTokens == 0 {
		b.compactBeforeTokens = tokens
	}
	b.mu.Unlock()
}

func (b *sessionBase) finishCompact(model, errMsg string, afterTokens uint64) {
	b.mu.Lock()
	if !b.compactActive {
		b.mu.Unlock()
		return
	}
	seq := b.compactSeq
	cid := b.compactID
	before := b.compactBeforeTokens
	instr := b.compactInstructions
	b.compactActive = false
	b.compactSeq = 0
	b.compactID = ""
	b.compactBeforeTokens = 0
	b.compactInstructions = ""
	b.mu.Unlock()

	var ev *sidekickv1.SystemEventPart
	if strings.TrimSpace(errMsg) != "" {
		ev = &sidekickv1.SystemEventPart{
			Kind:    "compact_failed",
			Title:   "上下文压缩失败",
			Detail:  strings.TrimSpace(errMsg),
			IsError: true,
		}
	} else {
		detail := ""
		switch {
		case before > 0 && afterTokens > 0 && afterTokens != before:
			detail = fmt.Sprintf("%s → %s", formatCompactTokenCount(before), formatCompactTokenCount(afterTokens))
		case instr != "":
			detail = fmt.Sprintf("已按要求压缩（%s）", truncateRunes(instr, 48))
		}
		ev = &sidekickv1.SystemEventPart{
			Kind:   "compact_completed",
			Title:  "上下文已压缩",
			Detail: detail,
		}
	}
	part := &sidekickv1.Part{
		Kind: &sidekickv1.Part_SystemEvent{SystemEvent: ev},
	}
	if seq > 0 {
		b.updateMessage(seq, sidekickv1.Role_ROLE_SYSTEM, cid, model, part)
	} else {
		b.appendMessage(sidekickv1.Role_ROLE_SYSTEM, cid, model, part)
	}
	b.updateDraftCoalesced(&sidekickv1.StreamingDraft{Active: false, Model: model})
	b.flushDraftNow()
	b.setRunning(false)
}

func shouldAutoApproveForMode(mode sidekickv1.RuntimeMode, toolName string) bool {
	if mode == sidekickv1.RuntimeMode_RUNTIME_MODE_FULL_ACCESS {
		return true
	}
	n := strings.ToLower(strings.TrimSpace(toolName))
	switch n {
	case "read", "read_file", "grep", "grep_search", "find", "find_by_name", "glob", "ls", "list_dir", "tool_search":
		return true
	case "edit", "edit_file", "write", "write_to_file", "write_file", "patch", "apply_patch", "multiedit":
		return mode == sidekickv1.RuntimeMode_RUNTIME_MODE_AUTO_ACCEPT_EDITS ||
			mode == sidekickv1.RuntimeMode_RUNTIME_MODE_AUTO
	default:
		return false
	}
}

func defaultThinkingLevels() []string {
	return []string{"off", "minimal", "low", "medium", "high", "xhigh", "max"}
}

func thinkingLevelRank(level string) int {
	switch strings.ToLower(strings.TrimSpace(level)) {
	case "", "off", "none":
		return 0
	case "minimal":
		return 1
	case "low":
		return 2
	case "medium":
		return 3
	case "high":
		return 4
	case "xhigh":
		return 5
	case "max":
		return 6
	default:
		return -1
	}
}

func clampThinkingLevel(current string, allowed []string) string {
	if len(allowed) == 0 {
		return current
	}
	trimmed := strings.TrimSpace(current)
	for _, lvl := range allowed {
		if strings.EqualFold(lvl, trimmed) {
			return lvl
		}
	}
	wantRank := thinkingLevelRank(trimmed)
	if wantRank < 0 {
		return allowed[0]
	}
	upBest := ""
	upRank := 1 << 30
	downBest := ""
	downRank := -1
	for _, lvl := range allowed {
		r := thinkingLevelRank(lvl)
		if r < 0 {
			continue
		}
		if r >= wantRank && r < upRank {
			upBest = lvl
			upRank = r
		}
		if r <= wantRank && r > downRank {
			downBest = lvl
			downRank = r
		}
	}
	if upBest != "" {
		return upBest
	}
	if downBest != "" {
		return downBest
	}
	return allowed[0]
}

func runtimeModeToString(m sidekickv1.RuntimeMode) string {
	switch m {
	case sidekickv1.RuntimeMode_RUNTIME_MODE_AUTO_ACCEPT_EDITS:
		return "auto-accept-edits"
	case sidekickv1.RuntimeMode_RUNTIME_MODE_AUTO:
		return "auto"
	case sidekickv1.RuntimeMode_RUNTIME_MODE_FULL_ACCESS:
		return "full-access"
	default:
		return "approval-required"
	}
}

func mapClaudePermissionMode(m sidekickv1.RuntimeMode) string {
	switch m {
	case sidekickv1.RuntimeMode_RUNTIME_MODE_AUTO_ACCEPT_EDITS:
		return "acceptEdits"
	case sidekickv1.RuntimeMode_RUNTIME_MODE_AUTO:
		return "auto"
	case sidekickv1.RuntimeMode_RUNTIME_MODE_FULL_ACCESS:
		return "bypassPermissions"
	default:
		return "default"
	}
}

func mapCodexApprovalPolicy(m sidekickv1.RuntimeMode) string {
	switch m {
	case sidekickv1.RuntimeMode_RUNTIME_MODE_FULL_ACCESS:
		return "never"
	case sidekickv1.RuntimeMode_RUNTIME_MODE_AUTO, sidekickv1.RuntimeMode_RUNTIME_MODE_AUTO_ACCEPT_EDITS:
		return "on-request"
	default:
		return "untrusted"
	}
}
