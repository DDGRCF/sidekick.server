package bridge

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/sid"
	"github.com/DDGRCF/sidekick.server/internal/state"
)

const (
	maxWorkspaceDiffBytes    = 192 * 1024
	maxUntrackedPreviewBytes = 12 * 1024
)

type nvimSnapshotPayload struct {
	Server      string   `json:"server"`
	Cwd         string   `json:"cwd"`
	File        string   `json:"file"`
	Line        uint32   `json:"line"`
	Col         uint32   `json:"col"`
	OpenBuffers []string `json:"open_buffers"`
	Diagnostics []struct {
		File     string `json:"file"`
		Line     uint32 `json:"line"`
		Col      uint32 `json:"col"`
		Severity string `json:"severity"`
		Message  string `json:"message"`
		Source   string `json:"source"`
	} `json:"diagnostics"`
}

type nvimOpenPayload struct {
	Check          bool   `json:"check,omitempty"`
	Shared         bool   `json:"shared,omitempty"`
	Tool           string `json:"tool"`
	Cwd            string `json:"cwd"`
	ConversationID string `json:"conversation_id,omitempty"`
	SID            string `json:"sid,omitempty"`
	Title          string `json:"title,omitempty"`
}

func vimSingleQuote(s string) string {
	clean := strings.Map(func(r rune) rune {
		if r < 0x20 || r == 0x7f {
			return -1
		}
		return r
	}, s)
	return "'" + strings.ReplaceAll(clean, "'", "''") + "'"
}

func parseGitPorcelainZ(out []byte) (branch string, files []*sidekickv1.ChangedFile) {
	parts := bytes.Split(out, []byte{0})
	for i := 0; i < len(parts); i++ {
		rec := string(parts[i])
		if rec == "" {
			continue
		}
		if strings.HasPrefix(rec, "## ") {
			b := strings.TrimPrefix(rec, "## ")
			if idx := strings.Index(b, "..."); idx >= 0 {
				b = b[:idx]
			}
			b = strings.TrimPrefix(b, "No commits yet on ")
			b = strings.TrimPrefix(b, "Initial commit on ")
			branch = strings.TrimSpace(b)
			continue
		}
		if len(rec) < 4 {
			continue
		}
		xy := rec[:2]
		path := rec[3:]
		status := strings.TrimSpace(xy)
		if status == "" {
			status = "M"
		}
		if len(status) > 2 {
			status = status[:2]
		}
		if strings.ContainsAny(xy, "RC") && i+1 < len(parts) && len(parts[i+1]) > 0 {
			i++
		}
		files = append(files, &sidekickv1.ChangedFile{
			Path:   path,
			Status: status,
		})
	}
	return branch, files
}

func parseGitNumstat(out []byte, stats map[string][2]int32) {
	for _, line := range strings.Split(strings.ReplaceAll(string(out), "\r\n", "\n"), "\n") {
		fields := strings.Split(line, "\t")
		if len(fields) < 3 {
			continue
		}
		add, _ := strconv.ParseInt(fields[0], 10, 32)
		del, _ := strconv.ParseInt(fields[1], 10, 32)
		p := fields[len(fields)-1]
		cur := stats[p]
		stats[p] = [2]int32{cur[0] + int32(add), cur[1] + int32(del)}
	}
}

func runGitCommand(ctx context.Context, cwd string, args ...string) ([]byte, error) {
	cctx, cancel := context.WithTimeout(ctx, 2500*time.Millisecond)
	defer cancel()
	full := append([]string{"-C", cwd}, args...)
	cmd := exec.CommandContext(cctx, "git", full...)
	return cmd.Output()
}

func synthesizeUntrackedDiff(cwd, relPath string, maxBytes int) (int32, string) {
	base := filepath.Clean(cwd)
	abs := filepath.Clean(filepath.Join(base, relPath))
	if abs == base || !strings.HasPrefix(abs, base+string(filepath.Separator)) {
		return 0, ""
	}
	info, err := os.Lstat(abs)
	if err != nil || !info.Mode().IsRegular() {
		return 0, ""
	}
	f, err := os.Open(abs)
	if err != nil {
		return 0, ""
	}
	defer func() { _ = f.Close() }()

	raw, err := io.ReadAll(io.LimitReader(f, int64(maxBytes)+1))
	if err != nil || len(raw) == 0 {
		return 0, ""
	}
	truncated := len(raw) > maxBytes
	if truncated {
		raw = raw[:maxBytes]
	}
	if bytes.IndexByte(raw, 0) >= 0 {
		return 0, ""
	}

	normalized := strings.ReplaceAll(string(raw), "\r\n", "\n")
	normalized = strings.TrimSuffix(normalized, "\n")
	if normalized == "" {
		return 0, ""
	}
	lines := strings.Split(normalized, "\n")
	added := int32(len(lines))
	slashPath := filepath.ToSlash(relPath)

	var sb strings.Builder
	fmt.Fprintf(&sb, "diff --git a/%s b/%s\nnew file mode 100644\n--- /dev/null\n+++ b/%s\n@@ -0,0 +1,%d @@\n",
		slashPath, slashPath, slashPath, len(lines))
	for _, ln := range lines {
		sb.WriteByte('+')
		sb.WriteString(ln)
		sb.WriteByte('\n')
	}
	if truncated {
		sb.WriteString("+... (truncated preview)\n")
	}
	return added, strings.TrimSuffix(sb.String(), "\n")
}

func collectGitWorkspace(ctx context.Context, cwd string, includeDiff bool) (branch string, files []*sidekickv1.ChangedFile, diffStr string) {
	var (
		statusOut  []byte
		statusErr  error
		unstagedN  []byte
		unstagedE  error
		stagedN    []byte
		stagedE    error
		unstagedD  []byte
		unstagedDE error
		stagedD    []byte
		stagedDE   error
	)
	var wg sync.WaitGroup
	wg.Add(3)
	go func() {
		defer wg.Done()
		statusOut, statusErr = runGitCommand(ctx, cwd, "status", "--porcelain=v1", "--branch", "-z")
	}()
	go func() {
		defer wg.Done()
		unstagedN, unstagedE = runGitCommand(ctx, cwd, "diff", "--numstat")
	}()
	go func() {
		defer wg.Done()
		stagedN, stagedE = runGitCommand(ctx, cwd, "diff", "--cached", "--numstat")
	}()
	if includeDiff {
		wg.Add(2)
		go func() {
			defer wg.Done()
			unstagedD, unstagedDE = runGitCommand(ctx, cwd, "diff", "--no-ext-diff")
		}()
		go func() {
			defer wg.Done()
			stagedD, stagedDE = runGitCommand(ctx, cwd, "diff", "--cached", "--no-ext-diff")
		}()
	}
	wg.Wait()

	if statusErr != nil {
		return "", nil, ""
	}
	branch, files = parseGitPorcelainZ(statusOut)
	numstat := make(map[string][2]int32)
	if unstagedE == nil {
		parseGitNumstat(unstagedN, numstat)
	}
	if stagedE == nil {
		parseGitNumstat(stagedN, numstat)
	}
	var untrackedDiffs []string
	for _, f := range files {
		if st, ok := numstat[f.Path]; ok {
			f.Added = st[0]
			f.Removed = st[1]
		} else if f.Status == "??" {
			added, block := synthesizeUntrackedDiff(cwd, f.Path, maxUntrackedPreviewBytes)
			f.Added = added
			if includeDiff && block != "" {
				untrackedDiffs = append(untrackedDiffs, block)
			}
		}
	}
	if includeDiff {
		var db strings.Builder
		if unstagedDE == nil && len(bytes.TrimSpace(unstagedD)) > 0 {
			db.Write(unstagedD)
		}
		if stagedDE == nil && len(bytes.TrimSpace(stagedD)) > 0 {
			if db.Len() > 0 {
				db.WriteString("\n")
			}
			db.Write(stagedD)
		}
		for _, ud := range untrackedDiffs {
			if db.Len() >= maxWorkspaceDiffBytes {
				break
			}
			if db.Len() > 0 {
				db.WriteString("\n")
			}
			db.WriteString(ud)
		}
		diffStr = truncateUTF8(strings.TrimSpace(db.String()), maxWorkspaceDiffBytes)
	}
	return branch, files, diffStr
}

func matchNvimServers(stateDir, cwd string) []string {
	srvs := state.ListNvimServers(stateDir)
	if len(srvs) == 0 {
		return nil
	}
	normTarget := filepath.Clean(cwd)
	type candidate struct {
		server string
		rank   int // 0=exact, 1=prefix, 2=other
		prefix int
		idx    int
	}
	var cands []candidate
	for idx, s := range srvs {
		if strings.TrimSpace(s.Server) == "" {
			continue
		}
		rank := 2
		prefixLen := 0
		if s.Cwd != "" {
			normSrv := filepath.Clean(s.Cwd)
			if normSrv == normTarget {
				rank = 0
				prefixLen = len(normSrv)
			} else if strings.HasPrefix(normTarget+"/", normSrv+"/") {
				rank = 1
				prefixLen = len(normSrv)
			}
		}
		cands = append(cands, candidate{
			server: s.Server,
			rank:   rank,
			prefix: prefixLen,
			idx:    idx,
		})
	}
	sort.SliceStable(cands, func(i, j int) bool {
		if cands[i].rank != cands[j].rank {
			return cands[i].rank < cands[j].rank
		}
		if cands[i].prefix != cands[j].prefix {
			return cands[i].prefix > cands[j].prefix
		}
		return cands[i].idx < cands[j].idx
	})
	out := make([]string, 0, len(cands))
	seen := make(map[string]bool, len(cands))
	for _, c := range cands {
		if !seen[c.server] {
			seen[c.server] = true
			out = append(out, c.server)
		}
	}
	return out
}

const nvimSnapshotLuaTemplate = `luaeval('(function(cwd) local ok, rb = pcall(require, "sidekick.cli.remote_bridge"); if ok and type(rb) == "table" and type(rb.snapshot) == "function" then return vim.json.encode(rb.snapshot(cwd)) end; local root = (type(cwd) == "string" and cwd ~= "") and vim.fs.normalize(cwd) or vim.fs.normalize(vim.fn.getcwd()); local function in_cwd(p) return root == "" or p == root or p:sub(1, #root + 1) == root .. "/" end; local function rel(p) local n = vim.fs.normalize(p); if root ~= "" and n == root then return "." end; if root ~= "" and n:sub(1, #root + 1) == root .. "/" then return n:sub(#root + 2) end; return vim.fn.fnamemodify(n, ":~") end; local target_buf = vim.api.nvim_get_current_buf(); local target_win = 0; local cur_name = vim.api.nvim_buf_is_valid(target_buf) and vim.api.nvim_buf_get_name(target_buf) or ""; if cur_name == "" or vim.bo[target_buf].buftype ~= "" then local fb_win, fb_buf = nil, nil; for _, w in ipairs(vim.api.nvim_list_wins()) do if vim.api.nvim_win_is_valid(w) then local b = vim.api.nvim_win_get_buf(w); if vim.api.nvim_buf_is_valid(b) and vim.bo[b].buftype == "" then local bn = vim.api.nvim_buf_get_name(b); if bn ~= "" then if in_cwd(vim.fs.normalize(bn)) then target_win, target_buf, cur_name = w, b, bn; break elseif not fb_win then fb_win, fb_buf = w, b end end end end end; if (cur_name == "" or vim.bo[target_buf].buftype ~= "") and fb_win then target_win, target_buf = fb_win, fb_buf; cur_name = vim.api.nvim_buf_get_name(fb_buf) end end; local cf, cl, cc = "", 0, 0; if cur_name ~= "" and vim.bo[target_buf].buftype == "" then cf = rel(cur_name); local okp, pos = pcall(vim.api.nvim_win_get_cursor, target_win); if okp and type(pos) == "table" then cl, cc = pos[1] or 0, (pos[2] or 0) + 1 end end; local bufs, seen = {}, {}; for _, b in ipairs(vim.api.nvim_list_bufs()) do if vim.api.nvim_buf_is_loaded(b) and vim.bo[b].buflisted and vim.bo[b].buftype == "" then local n = vim.api.nvim_buf_get_name(b); if n ~= "" then local norm = vim.fs.normalize(n); if in_cwd(norm) or b == target_buf then local r = rel(norm); if not seen[r] then seen[r] = true; bufs[#bufs + 1] = r; if #bufs >= 20 then break end end end end end end; local sev_names = { [1] = "error", [2] = "warn", [3] = "info", [4] = "hint" }; local diags = {}; for _, d in ipairs(vim.diagnostic.get()) do if d.bufnr and vim.api.nvim_buf_is_valid(d.bufnr) then local bn = vim.api.nvim_buf_get_name(d.bufnr); if bn ~= "" then local norm = vim.fs.normalize(bn); if in_cwd(norm) or d.bufnr == target_buf then local sv = tonumber(d.severity) or 3; diags[#diags + 1] = { file = rel(norm), line = (d.lnum or 0) + 1, col = (d.col or 0) + 1, severity = sev_names[sv] or "info", message = tostring(d.message or ""), source = tostring(d.source or "") }; if #diags >= 50 then break end end end end end; return vim.json.encode({ server = vim.v.servername or "", cwd = root, file = cf, line = cl, col = cc, open_buffers = bufs, diagnostics = diags }) end)(_A)', %s)`

const nvimOpenLuaTemplate = `luaeval('(function(raw) local opts = vim.json.decode(raw) or {}; if opts.shared then return vim.json.encode(require("sidekick.cli.rpc").open_remote(opts)) end; if opts.check then return vim.json.encode(require("sidekick.cli.remote_bridge").can_resume(opts)) end; local ok_rb, rb = pcall(require, "sidekick.cli.remote_bridge"); if ok_rb and type(rb) == "table" and type(rb.open_conversation) == "function" then return vim.json.encode(rb.open_conversation(opts)) end; local ok_cli, cli = pcall(require, "sidekick.cli"); if not opts.conversation_id and ok_cli and type(cli) == "table" and type(cli.show) == "function" then local tool_name = type(opts.tool) == "string" and opts.tool or ""; if tool_name == "" then return vim.json.encode({ ok = false, error = "missing tool" }) end; local cwd = (type(opts.cwd) == "string" and opts.cwd ~= "") and opts.cwd or nil; vim.schedule(function() cli.show({ name = tool_name, cwd = cwd, focus = true }) end); return vim.json.encode({ ok = true, mode = "show" }) end; return vim.json.encode({ ok = false, error = "sidekick.nvim not loaded" }) end)(_A)', %s)`

func defaultProbeNvim(ctx context.Context, srv, cwd string) (*nvimSnapshotPayload, error) {
	// Fast socket liveness check before spawning `nvim --headless` (avoids 1.5s timeout on stale sockets).
	conn, derr := net.DialTimeout("unix", srv, 120*time.Millisecond)
	if derr != nil {
		return nil, derr
	}
	_ = conn.Close()
	cctx, cancel := context.WithTimeout(ctx, 1500*time.Millisecond)
	defer cancel()
	expr := fmt.Sprintf(nvimSnapshotLuaTemplate, vimSingleQuote(cwd))
	out, err := exec.CommandContext(cctx, "nvim", "--headless", "--server", srv, "--remote-expr", expr).Output()
	if err != nil {
		return nil, err
	}
	var payload nvimSnapshotPayload
	if err := json.Unmarshal(bytes.TrimSpace(out), &payload); err != nil {
		return nil, err
	}
	return &payload, nil
}

func defaultOpenNvim(ctx context.Context, srv string, payload nvimOpenPayload) error {
	raw, err := json.Marshal(payload)
	if err != nil {
		return err
	}
	cctx, cancel := context.WithTimeout(ctx, 2500*time.Millisecond)
	defer cancel()
	expr := fmt.Sprintf(nvimOpenLuaTemplate, vimSingleQuote(string(raw)))
	out, err := exec.CommandContext(cctx, "nvim", "--headless", "--server", srv, "--remote-expr", expr).Output()
	if err != nil {
		return err
	}
	var res struct {
		OK    bool   `json:"ok"`
		Error string `json:"error"`
	}
	if json.Unmarshal(bytes.TrimSpace(out), &res) != nil {
		return fmt.Errorf("invalid Neovim response")
	}
	if !res.OK {
		return fmt.Errorf("%s", res.Error)
	}
	return nil
}

const workspaceContextCacheTTL = 1500 * time.Millisecond

type cachedWorkspaceCtx struct {
	resp *sidekickv1.WorkspaceContext
	at   time.Time
}

// GetWorkspaceContext returns live Git branch/status/diff and active Neovim editor snapshot
// (active file, line, open buffers, LSP diagnostics) for the workspace associated with req.
func (s *Service) GetWorkspaceContext(ctx context.Context, req *sidekickv1.GetWorkspaceContextRequest) (*sidekickv1.WorkspaceContext, error) {
	if req == nil {
		req = &sidekickv1.GetWorkspaceContextRequest{}
	}
	resolvedCwd, _, err := s.resolveSessionOrWorkspace(ctx, req.GetSessionId(), req.GetCwd())
	if err != nil {
		return nil, err
	}
	useCache := s.probeNvimFn == nil
	cacheKey := fmt.Sprintf("%s\x00%t", resolvedCwd, req.GetIncludeDiff())
	if useCache {
		s.wsCtxMu.Lock()
		if ent, ok := s.wsCtxCache[cacheKey]; ok && time.Since(ent.at) < workspaceContextCacheTTL && ent.resp != nil {
			s.wsCtxMu.Unlock()
			return ent.resp, nil
		}
		s.wsCtxMu.Unlock()
	}

	var (
		branch   string
		files    []*sidekickv1.ChangedFile
		diff     string
		bestSnap *nvimSnapshotPayload
		bestSrv  string
	)
	var topWG sync.WaitGroup
	topWG.Add(2)
	go func() {
		defer topWG.Done()
		branch, files, diff = collectGitWorkspace(ctx, resolvedCwd, req.GetIncludeDiff())
	}()
	go func() {
		defer topWG.Done()
		probe := s.probeNvimFn
		if probe == nil {
			probe = defaultProbeNvim
		}
		candidates := matchNvimServers(s.StateDir, resolvedCwd)
		if len(candidates) == 0 {
			return
		}
		snaps := make([]*nvimSnapshotPayload, len(candidates))
		var pwg sync.WaitGroup
		for idx, srv := range candidates {
			pwg.Add(1)
			go func(i int, target string) {
				defer pwg.Done()
				if snap, perr := probe(ctx, target, resolvedCwd); perr == nil && snap != nil {
					snaps[i] = snap
				}
			}(idx, srv)
		}
		pwg.Wait()
		for i, snap := range snaps {
			if snap != nil {
				bestSnap = snap
				bestSrv = candidates[i]
				break
			}
		}
	}()
	topWG.Wait()

	resp := &sidekickv1.WorkspaceContext{
		Cwd:          resolvedCwd,
		GitBranch:    branch,
		ChangedFiles: files,
		GitDiff:      diff,
	}
	if bestSnap != nil {
		resp.NvimConnected = true
		resp.NvimServer = chooseStr(bestSnap.Server, bestSrv)
		resp.NvimFile = bestSnap.File
		resp.NvimLine = bestSnap.Line
		resp.OpenBuffers = bestSnap.OpenBuffers
		for _, d := range bestSnap.Diagnostics {
			resp.Diagnostics = append(resp.Diagnostics, &sidekickv1.DiagnosticItem{
				File:     d.File,
				Line:     d.Line,
				Col:      d.Col,
				Severity: d.Severity,
				Message:  d.Message,
				Source:   d.Source,
			})
		}
	}
	if useCache && ctx.Err() == nil {
		s.wsCtxMu.Lock()
		if s.wsCtxCache == nil {
			s.wsCtxCache = make(map[string]cachedWorkspaceCtx)
		}
		s.wsCtxCache[cacheKey] = cachedWorkspaceCtx{resp: resp, at: time.Now()}
		s.wsCtxMu.Unlock()
	}
	return resp, nil
}

// OpenInNvim opens or resumes a remote conversation natively inside a running Neovim
// Sidekick CLI panel (optionally stopping the headless RPC runner first) and always returns
// a copyable CLI resume command fallback.
func (s *Service) OpenInNvim(ctx context.Context, deviceID string, req *sidekickv1.OpenInNvimRequest) (*sidekickv1.OpenInNvimResponse, error) {
	if req == nil {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "open_in_nvim request is required", nil)
	}
	// Dedupe by the semantic identity of the open request: concurrent or retried
	// opens of the same conversation share one execution instead of racing two
	// nvim open calls (which the per-nvim-process dedupe cannot always catch
	// across multiple nvim instances). In-flight sharing only — outcomes are
	// deliberately not cached because a negative Opened=false result (no nvim
	// running) must never replay after the user opens their editor.
	key := "nvim\x00" + req.GetSessionId() + "\x00" + req.GetTool() + "\x00" + req.GetCwd() + "\x00" + req.GetConversationId() + fmt.Sprint("\x00", req.GetStopRemoteRpc())
	res, err := s.ops.do(ctx, key, 0, func(ctx context.Context) (any, error) {
		return s.openInNvimTarget(ctx, deviceID, req, "")
	})
	if err != nil {
		return nil, err
	}
	return res.(*sidekickv1.OpenInNvimResponse), nil
}

func (s *Service) openInNvimTarget(ctx context.Context, deviceID string, req *sidekickv1.OpenInNvimRequest, target string) (*sidekickv1.OpenInNvimResponse, error) {
	sidStr := strings.TrimSpace(req.GetSessionId())
	tool := strings.TrimSpace(req.GetTool())
	cwd := strings.TrimSpace(req.GetCwd())
	convID := strings.TrimSpace(req.GetConversationId())

	if sidStr != "" {
		if parsed, ok := sid.Parse(sidStr); ok && tool == "" {
			tool = parsed.Tool
		}
		if s.Runtime != nil {
			if rt := s.Runtime.Get(sidStr); rt != nil {
				if ps := rt.ProtoSession(); ps != nil {
					if tool == "" {
						tool = ps.GetTool()
					}
					if cwd == "" {
						cwd = ps.GetCwd()
					}
					if convID == "" && ps.GetConversation() != nil {
						convID = ps.GetConversation().GetId()
					}
				}
			}
		}
		if tool == "" || cwd == "" || convID == "" {
			if sessions, lerr := s.ListSessions(ctx); lerr == nil {
				for _, ls := range sessions {
					if ls.GetId() == sidStr {
						if tool == "" {
							tool = ls.GetTool()
						}
						if cwd == "" {
							cwd = ls.GetCwd()
						}
						if convID == "" && ls.GetConversation() != nil {
							convID = ls.GetConversation().GetId()
						}
						break
					}
				}
			}
		}
	}
	if cwd == "" {
		if single, ok := s.singleWorkspace(); ok {
			cwd = single
		}
	}
	resolvedCwd, err := s.validateWorkspace(cwd)
	if err != nil {
		s.auditAction(deviceID, "open_in_nvim", sidStr, 0, cwd, false, err.Error())
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, err.Error(), err)
	}
	if tool == "" {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "tool is required", nil)
	}

	resumeCmd := buildResumeCommand(tool, resolvedCwd, convID)
	rt := s.Runtime.Get(sidStr)
	if rt != nil && !rt.ProtoSession().GetLive() {
		rt = nil
	}
	shared := rt != nil && !req.GetStopRemoteRpc()
	if rt != nil && (rt.Tool() != tool || rt.Cwd() != resolvedCwd || rt.ProtoSession().GetConversation().GetId() != convID) {
		return &sidekickv1.OpenInNvimResponse{Message: "会话已切换，请刷新后再试"}, nil
	}
	if rt == nil && s.StateDir != "" && sidStr != "" && convID != "" {
		var iid string
		if parsed, ok := sid.Parse(sidStr); ok {
			iid = parsed.InstanceID
		}
		_ = state.Save(s.StateDir, state.Record{
			Key:        sidStr,
			Tool:       tool,
			Cwd:        resolvedCwd,
			InstanceID: iid,
			Conversation: &state.Conversation{
				ID:        convID,
				Provider:  tool,
				Resumable: true,
			},
		})
	}

	srvs := matchNvimServers(s.StateDir, resolvedCwd)
	if target != "" {
		if rt == nil || !slices.Contains(srvs, target) {
			return nil, fmt.Errorf("RPC session or editor is no longer available")
		}
		srvs = []string{target}
	}
	openFn := s.openNvimFn
	if openFn == nil {
		// Verify unix socket liveness BEFORE stopping any active RPC session so a
		// stale dead socket never tears down the user's running phone session.
		live := make([]string, 0, len(srvs))
		for _, srv := range srvs {
			if conn, derr := net.DialTimeout("unix", srv, 120*time.Millisecond); derr == nil {
				_ = conn.Close()
				live = append(live, srv)
			}
		}
		srvs = live
		openFn = defaultOpenNvim
	}
	if len(srvs) == 0 {
		s.auditAction(deviceID, "open_in_nvim", sidStr, 0, tool+":no_nvim", true, "")
		return &sidekickv1.OpenInNvimResponse{
			Opened:        false,
			ResumeCommand: resumeCmd,
			Message:       "未检测到运行中的 Neovim，可复制命令在本地终端接续",
		}, nil
	}

	stopped := false
	if req.GetStopRemoteRpc() && rt != nil {
		if convID == "" || rt.Config().GetIsRunning() || len(rt.PendingRequests()) > 0 {
			return &sidekickv1.OpenInNvimResponse{Message: "当前任务尚未完成或无法精确恢复，请使用共享模式"}, nil
		}
		// Match a capable target before releasing the only writer. Older
		// plugins lack this method and leave the original runner untouched.
		var ready []string
		for _, srv := range srvs {
			if err := openFn(ctx, srv, nvimOpenPayload{Tool: tool, Cwd: resolvedCwd, ConversationID: convID, SID: sidStr, Check: true}); err == nil {
				ready = append(ready, srv)
			}
		}
		release, gateErr := s.reserveRPC(sidStr, true)
		if gateErr != nil {
			return nil, gateErr
		}
		defer release()
		if len(ready) == 0 || ctx.Err() != nil || rt.Config().GetIsRunning() || len(rt.PendingRequests()) != 0 || rt.ProtoSession().GetConversation().GetId() != convID {
			return &sidekickv1.OpenInNvimResponse{Message: "无法安全移交，原任务已保留。请检查插件版本和本地 CLI。"}, nil
		}
		srvs = ready
		if err := s.Runtime.StopIfCurrent(sidStr, rt); err != nil {
			return nil, err
		}
		stopped = true
	}

	var openedSrv string
	var lastErr error
	for _, srv := range srvs {
		var callErr error
		// Brief backoff retry when the just-stopped writer's flock is still releasing.
		for attempt := 0; attempt < 4; attempt++ {
			callErr = openFn(ctx, srv, nvimOpenPayload{
				Shared:         shared,
				Tool:           tool,
				Cwd:            resolvedCwd,
				ConversationID: convID,
				SID:            sidStr,
			})
			if callErr == nil {
				break
			}
			if !strings.Contains(callErr.Error(), "active_writer") || attempt == 3 {
				break
			}
			select {
			case <-ctx.Done():
				callErr = ctx.Err()
			case <-time.After(350 * time.Millisecond):
			}
		}
		if callErr != nil {
			lastErr = callErr
			continue
		}
		openedSrv = srv
		break
	}
	if openedSrv == "" {
		errMsg := ""
		if lastErr != nil {
			errMsg = lastErr.Error()
		}
		if stopped {
			rollback, cancel := context.WithTimeout(context.WithoutCancel(ctx), 15*time.Second)
			defer cancel()
			_, restoreErr := s.Runtime.Start(rollback, tool, resolvedCwd, convID, rt.ProtoSession().GetInstanceId())
			if restoreErr == nil {
				errMsg = "已重新启动原 App 对话 · " + errMsg
			} else {
				errMsg += " · App 恢复失败 " + restoreErr.Error()
			}
		}
		s.auditAction(deviceID, "open_in_nvim", sidStr, 0, srvs[0], false, errMsg)
		return &sidekickv1.OpenInNvimResponse{
			Opened:        false,
			NvimServer:    srvs[0],
			ResumeCommand: resumeCmd,
			Message:       "Neovim 调用失败，可复制命令手动接续：" + errMsg,
		}, nil
	}

	s.auditAction(deviceID, "open_in_nvim", sidStr, 0, openedSrv, true, "")
	if shared {
		return &sidekickv1.OpenInNvimResponse{Opened: true, NvimServer: openedSrv, Message: "已在 Neovim 共享查看，手机任务继续运行"}, nil
	}
	return &sidekickv1.OpenInNvimResponse{
		Opened:        true,
		NvimServer:    openedSrv,
		ResumeCommand: resumeCmd,
		Message:       "已在本地 Neovim Sidekick 面板打开",
	}, nil
}

func buildResumeCommand(tool, cwd, convID string) string {
	cdPrefix := ""
	if cwd != "" {
		cdPrefix = fmt.Sprintf("cd %q && ", cwd)
	}
	t := strings.ToLower(strings.TrimSpace(tool))
	if convID == "" {
		if t == "antigravity" {
			return cdPrefix + "agy"
		}
		return cdPrefix + t
	}
	switch t {
	case "pi":
		return fmt.Sprintf("%spi --session %q", cdPrefix, convID)
	case "codex":
		return fmt.Sprintf("%scodex resume %q", cdPrefix, convID)
	case "claude":
		return fmt.Sprintf("%sclaude --resume %q", cdPrefix, convID)
	case "antigravity", "agy":
		return fmt.Sprintf("%sagy --conversation %q", cdPrefix, convID)
	case "devin":
		return fmt.Sprintf("%sdevin --resume %q", cdPrefix, convID)
	default:
		return fmt.Sprintf("%s%s --resume %q", cdPrefix, t, convID)
	}
}

func chooseStr(a, b string) string {
	if strings.TrimSpace(a) != "" {
		return a
	}
	return b
}
