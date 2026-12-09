package history

import (
	"bufio"
	"bytes"
	"container/list"
	"context"
	"io"
	"io/fs"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strings"
	"sync"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

const (
	fastSummaryFullParseLimit = 256 * 1024
	fastSummaryHeadBytes      = 128 * 1024
	fastSummaryTailBytes      = 96 * 1024
	fastListMaxScanFiles      = 250
)

var (
	harnessBlockRe = regexp.MustCompile(`(?is)<(environment_context|permissions\s+instructions|collaboration_mode|skills_instructions|multi_agent_role|multi_agent_mode|user_instructions|system-reminder|ide_opened_file|ide_selection|t3_code_[a-z0-9_]+|ADDITIONAL_METADATA|USER_SETTINGS_CHANGE|INSTRUCTIONS|local-command-caveat|local-command-stdout|command-name|command-message|command-args)\b[^>]*>.*?</(?:environment_context|permissions\s+instructions|collaboration_mode|skills_instructions|multi_agent_role|multi_agent_mode|user_instructions|system-reminder|ide_opened_file|ide_selection|t3_code_[a-z0-9_]+|ADDITIONAL_METADATA|USER_SETTINGS_CHANGE|INSTRUCTIONS|local-command-caveat|local-command-stdout|command-name|command-message|command-args)>`)
	userRequestTag = regexp.MustCompile(`(?is)<USER_REQUEST>\s*(.*?)\s*</USER_REQUEST>`)
)

// CleanUserPrompt strips injected CLI/IDE harness XML envelopes from user messages.
// Returns "" if the entire message was synthetic harness metadata.
func CleanUserPrompt(raw string) string {
	s := strings.TrimSpace(raw)
	if s == "" {
		return ""
	}
	if m := userRequestTag.FindStringSubmatch(s); len(m) == 2 {
		s = strings.TrimSpace(m[1])
	}
	s = harnessBlockRe.ReplaceAllString(s, "")
	return strings.TrimSpace(s)
}

type cachedHistorySummary struct {
	size    int64
	modNano int64
	id      string
	cwd     string
	entry   *sidekickv1.HistoryEntry
}

var historySummaryCache sync.Map // key: provider+"\x00"+path -> cachedHistorySummary

var historyHandleCache sync.Map // key: provider+"\x00"+root+"\x00"+convID -> Handle

func lookupHandleCache(provider, root, convID string) (Handle, bool) {
	if convID == "" {
		return Handle{}, false
	}
	v, ok := historyHandleCache.Load(provider + "\x00" + root + "\x00" + convID)
	if !ok {
		return Handle{}, false
	}
	h := v.(Handle)
	if h.Path == "" {
		return Handle{}, false
	}
	if _, err := os.Stat(h.Path); err != nil {
		historyHandleCache.Delete(provider + "\x00" + root + "\x00" + convID)
		return Handle{}, false
	}
	return h, true
}

func storeHandleCache(provider, root, convID string, h Handle) {
	if convID == "" || h.Path == "" {
		return
	}
	historyHandleCache.Store(provider+"\x00"+root+"\x00"+convID, h)
}

const transcriptCacheCapacity = 16

type cachedParsedTranscript struct {
	key     string
	size    int64
	modNano int64
	inode   uint64
	offset  int64
	anchor  []byte
	msgs    []*sidekickv1.Message
	extra   []string
	state   incrementalParser
}

type transcriptLRUCache struct {
	mu    sync.Mutex
	items map[string]*list.Element
	order *list.List
}

var parsedTranscriptCache = &transcriptLRUCache{
	items: make(map[string]*list.Element, transcriptCacheCapacity),
	order: list.New(),
}

func (c *transcriptLRUCache) get(key string, size, modNano int64) ([]*sidekickv1.Message, []string, bool) {
	c.mu.Lock()
	defer c.mu.Unlock()
	el, ok := c.items[key]
	if !ok {
		return nil, nil, false
	}
	entry := el.Value.(*cachedParsedTranscript)
	if entry.size != size || entry.modNano != modNano {
		return nil, nil, false
	}
	c.order.MoveToFront(el)
	return entry.msgs, entry.extra, true
}

func (c *transcriptLRUCache) put(key string, size, modNano int64, msgs []*sidekickv1.Message, extra []string) {
	c.mu.Lock()
	defer c.mu.Unlock()
	if el, ok := c.items[key]; ok {
		entry := el.Value.(*cachedParsedTranscript)
		entry.size = size
		entry.modNano = modNano
		entry.msgs = msgs
		entry.extra = extra
		c.order.MoveToFront(el)
		return
	}
	if c.order.Len() >= transcriptCacheCapacity {
		oldest := c.order.Back()
		if oldest != nil {
			c.order.Remove(oldest)
			delete(c.items, oldest.Value.(*cachedParsedTranscript).key)
		}
	}
	entry := &cachedParsedTranscript{
		key:     key,
		size:    size,
		modNano: modNano,
		msgs:    msgs,
		extra:   extra,
	}
	c.items[key] = c.order.PushFront(entry)
}

func (c *transcriptLRUCache) putIncremental(key string, size, modNano int64, inode uint64, offset int64, anchor []byte, msgs []*sidekickv1.Message, extra []string, state incrementalParser) {
	c.mu.Lock()
	defer c.mu.Unlock()
	if el, ok := c.items[key]; ok {
		entry := el.Value.(*cachedParsedTranscript)
		entry.size = size
		entry.modNano = modNano
		entry.inode = inode
		entry.offset = offset
		entry.anchor = anchor
		entry.msgs = msgs
		entry.extra = extra
		entry.state = state
		c.order.MoveToFront(el)
		return
	}
	if c.order.Len() >= transcriptCacheCapacity {
		oldest := c.order.Back()
		if oldest != nil {
			c.order.Remove(oldest)
			delete(c.items, oldest.Value.(*cachedParsedTranscript).key)
		}
	}
	entry := &cachedParsedTranscript{
		key: key, size: size, modNano: modNano, inode: inode, offset: offset, anchor: anchor,
		msgs: msgs, extra: extra, state: state,
	}
	c.items[key] = c.order.PushFront(entry)
}

func (c *transcriptLRUCache) entry(key string) (cachedParsedTranscript, bool) {
	c.mu.Lock()
	defer c.mu.Unlock()
	el, ok := c.items[key]
	if !ok {
		return cachedParsedTranscript{}, false
	}
	c.order.MoveToFront(el)
	entry := el.Value.(*cachedParsedTranscript)
	return *entry, true
}

type transcriptFlight struct {
	done  chan struct{}
	msgs  []*sidekickv1.Message
	extra []string
	err   error
}

var (
	transcriptFlightMu sync.Mutex
	transcriptFlights  = make(map[string]*transcriptFlight)
)

// loadOrParseTranscript caches full parsed message slices per (provider, path) keyed
// by file size and mtime, eliminating redundant JSONL scans across GetMessages,
// Subscribe, pagination, and Watch ticks. Concurrent misses for the same file share
// a single parse pass via lightweight singleflight.
func loadOrParseTranscript(
	provider, path string,
	parseFn func() ([]*sidekickv1.Message, []string, error),
) ([]*sidekickv1.Message, []string, error) {
	key := provider + "\x00" + path
	info1, statErr := os.Stat(path)
	if statErr == nil {
		if msgs, extra, ok := parsedTranscriptCache.get(key, info1.Size(), info1.ModTime().UnixNano()); ok {
			return msgs, extra, nil
		}
	}

	transcriptFlightMu.Lock()
	if f, ok := transcriptFlights[key]; ok {
		transcriptFlightMu.Unlock()
		<-f.done
		return f.msgs, f.extra, f.err
	}
	f := &transcriptFlight{done: make(chan struct{})}
	transcriptFlights[key] = f
	transcriptFlightMu.Unlock()

	defer func() {
		transcriptFlightMu.Lock()
		if transcriptFlights[key] == f {
			delete(transcriptFlights, key)
		}
		transcriptFlightMu.Unlock()
		close(f.done)
	}()

	// Re-check cache once inside leader in case a just-finished pass populated it.
	if statErr == nil {
		if infoNow, errNow := os.Stat(path); errNow == nil {
			if msgs, extra, ok := parsedTranscriptCache.get(key, infoNow.Size(), infoNow.ModTime().UnixNano()); ok {
				f.msgs, f.extra = msgs, extra
				return msgs, extra, nil
			}
			info1 = infoNow
		}
	}

	msgs, extra, err := parseFn()
	if err != nil {
		f.err = err
		return nil, nil, err
	}
	if statErr == nil {
		if info2, err2 := os.Stat(path); err2 == nil &&
			info2.Size() == info1.Size() &&
			info2.ModTime().UnixNano() == info1.ModTime().UnixNano() {
			parsedTranscriptCache.put(key, info2.Size(), info2.ModTime().UnixNano(), msgs, extra)
		}
	}
	f.msgs, f.extra = msgs, extra
	return msgs, extra, nil
}

type jsonlFileMeta struct {
	path    string
	name    string
	size    int64
	modNano int64
}

func collectRecentJSONLFiles(ctx context.Context, root string, maxFiles int) ([]jsonlFileMeta, error) {
	if _, err := os.Stat(root); os.IsNotExist(err) {
		return nil, nil
	}
	var files []jsonlFileMeta
	err := filepath.WalkDir(root, func(path string, d fs.DirEntry, err error) error {
		if err != nil {
			return nil
		}
		if ctx.Err() != nil {
			return ctx.Err()
		}
		if d.IsDir() || !strings.HasSuffix(d.Name(), ".jsonl") {
			return nil
		}
		info, ierr := d.Info()
		if ierr != nil {
			return nil
		}
		files = append(files, jsonlFileMeta{
			path:    path,
			name:    d.Name(),
			size:    info.Size(),
			modNano: info.ModTime().UnixNano(),
		})
		return nil
	})
	if err != nil {
		return nil, err
	}
	sort.Slice(files, func(i, j int) bool {
		return files[i].modNano > files[j].modNano
	})
	if maxFiles > 0 && len(files) > maxFiles {
		files = files[:maxFiles]
	}
	return files, nil
}

func readHeadAndTailLines(path string, size, headMax, tailMax int64) (head []string, tail []string, err error) {
	f, err := os.Open(path)
	if err != nil {
		return nil, nil, err
	}
	defer func() {
		_ = f.Close()
	}()

	// Read head lines up to headMax bytes.
	lr := io.LimitReader(f, headMax)
	hScanner := bufio.NewScanner(lr)
	hScanner.Buffer(make([]byte, 8192), int(headMax)+1024)
	for hScanner.Scan() {
		ln := strings.TrimSpace(hScanner.Text())
		if ln != "" {
			head = append(head, ln)
		}
	}

	if size <= headMax {
		return head, nil, nil
	}
	offset := size - tailMax
	if offset < 0 {
		offset = 0
	}
	if _, serr := f.Seek(offset, io.SeekStart); serr != nil {
		return head, nil, nil
	}
	rawTail, rerr := io.ReadAll(io.LimitReader(f, tailMax+1024))
	if rerr != nil || len(rawTail) == 0 {
		return head, nil, nil
	}
	if offset > 0 {
		if nl := bytes.IndexByte(rawTail, '\n'); nl >= 0 {
			rawTail = rawTail[nl+1:]
		} else {
			return head, nil, nil
		}
	}
	for _, b := range bytes.Split(rawTail, []byte{'\n'}) {
		ln := strings.TrimSpace(string(b))
		if ln != "" {
			tail = append(tail, ln)
		}
	}
	return head, tail, nil
}

func readHeaderLines(path string, maxBytes int64, maxLines int) ([]string, error) {
	f, err := os.Open(path)
	if err != nil {
		return nil, err
	}
	defer func() {
		_ = f.Close()
	}()
	lr := io.LimitReader(f, maxBytes)
	sc := bufio.NewScanner(lr)
	sc.Buffer(make([]byte, 4096), int(maxBytes)+1024)
	out := make([]string, 0, maxLines)
	for sc.Scan() && len(out) < maxLines {
		ln := strings.TrimSpace(sc.Text())
		if ln != "" {
			out = append(out, ln)
		}
	}
	return out, nil
}
