package history

import (
	"bufio"
	"bytes"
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
