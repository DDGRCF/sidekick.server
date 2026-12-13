package bridge

import (
	"bufio"
	"bytes"
	"context"
	"io/fs"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/sid"
)

const (
	defaultListFilesLimit = 50
	maxListFilesLimit     = 100
	maxIndexedFiles       = 5000
	fileIndexTTL          = 15 * time.Second
)

type cachedFileIndex struct {
	entries   []*sidekickv1.FileEntry
	truncated bool
	fetchedAt time.Time
}

type fileIndexCache struct {
	mu     sync.Mutex
	byRoot map[string]cachedFileIndex
}

func newFileIndexCache() *fileIndexCache {
	return &fileIndexCache{
		byRoot: make(map[string]cachedFileIndex),
	}
}

func (c *fileIndexCache) get(root string) (cachedFileIndex, bool) {
	c.mu.Lock()
	defer c.mu.Unlock()
	ent, ok := c.byRoot[root]
	if !ok || time.Since(ent.fetchedAt) > fileIndexTTL {
		return cachedFileIndex{}, false
	}
	return ent, true
}

func (c *fileIndexCache) put(root string, ent cachedFileIndex) {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.byRoot[root] = ent
}

func (s *Service) resolveSessionOrWorkspace(ctx context.Context, sessionID, reqCwd string) (resolvedCwd, tool string, err error) {
	cwd := strings.TrimSpace(reqCwd)
	if sessionID != "" {
		if parsed, ok := sid.Parse(sessionID); ok {
			tool = parsed.Tool
		}
		if (cwd == "" || tool == "") && s.Runtime != nil {
			if rtSess := s.Runtime.Get(sessionID); rtSess != nil {
				ps := rtSess.ProtoSession()
				if cwd == "" && ps.GetCwd() != "" {
					cwd = ps.GetCwd()
				}
				if tool == "" && ps.GetTool() != "" {
					tool = ps.GetTool()
				}
			}
		}
		if cwd == "" || tool == "" {
			if sessions, lerr := s.ListSessions(ctx); lerr == nil {
				for _, sess := range sessions {
					if sess.GetId() == sessionID {
						if sess.GetTool() != "" {
							tool = sess.GetTool()
						}
						if sess.GetCwd() != "" {
							cwd = sess.GetCwd()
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
		} else {
			return "", tool, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "cwd or active session required", nil)
		}
	}
	resolved, verr := s.validateWorkspace(cwd)
	if verr != nil {
		return "", tool, newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, verr.Error(), verr)
	}
	return resolved, tool, nil
}

// ListFiles searches workspace files safely inside allow-listed workspaces.
func (s *Service) ListFiles(ctx context.Context, sessionID, reqCwd, query string, limit uint32) (*sidekickv1.ListFilesResponse, error) {
	root, _, err := s.resolveSessionOrWorkspace(ctx, sessionID, reqCwd)
	if err != nil {
		return nil, err
	}
	if limit == 0 {
		limit = defaultListFilesLimit
	}
	if limit > maxListFilesLimit {
		limit = maxListFilesLimit
	}

	var idx cachedFileIndex
	if s.files != nil {
		if cached, ok := s.files.get(root); ok {
			idx = cached
		}
	}
	if idx.fetchedAt.IsZero() {
		entries, truncated, ierr := scanWorkspaceFiles(ctx, root, maxIndexedFiles)
		if ierr != nil {
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, "failed to scan workspace files", ierr)
		}
		idx = cachedFileIndex{
			entries:   entries,
			truncated: truncated,
			fetchedAt: time.Now(),
		}
		if s.files != nil {
			s.files.put(root, idx)
		}
	}

	matched := filterAndRankFiles(idx.entries, strings.TrimSpace(query), int(limit))
	truncated := idx.truncated || len(matched) >= int(limit) && len(idx.entries) > len(matched)
	return &sidekickv1.ListFilesResponse{
		RootCwd:   root,
		Files:     matched,
		Truncated: truncated,
	}, nil
}

// ListCommands returns lean core built-in commands (all tools include /compact)
// merged with dynamic skill, command, prompt, and plugin discoveries.
func (s *Service) ListCommands(ctx context.Context, sessionID, reqTool, reqCwd string) (*sidekickv1.ListCommandsResponse, error) {
	cwd, resolvedTool, err := s.resolveSessionOrWorkspace(ctx, sessionID, reqCwd)
	if err != nil {
		// Allow builtin command listing even when cwd is unset.
		cwd = ""
		if sessionID != "" {
			if parsed, ok := sid.Parse(sessionID); ok {
				resolvedTool = parsed.Tool
			}
		}
	}
	tool := strings.TrimSpace(reqTool)
	if tool == "" {
		tool = resolvedTool
	}
	homeDir, _ := os.UserHomeDir()
	if s.Runtime != nil && sessionID != "" {
		if live, ok := s.Runtime.Get(sessionID).(interface {
			RuntimeCommands(context.Context) []*sidekickv1.SlashCommand
		}); ok {
			return &sidekickv1.ListCommandsResponse{Commands: rpcCommands(homeDir, resolvedTool, cwd, live.RuntimeCommands(ctx))}, nil
		}
	}
	return &sidekickv1.ListCommandsResponse{Commands: DiscoverCommands(homeDir, tool, cwd)}, nil
}

// Native RPC sessions have no terminal menu. Offer only App actions,
// advertised commands and explicitly supported prompt/skill sources.
func rpcCommands(home, tool, cwd string, advertised []*sidekickv1.SlashCommand) []*sidekickv1.SlashCommand {
	seen := map[string]bool{}
	var out []*sidekickv1.SlashCommand
	add := func(commands []*sidekickv1.SlashCommand) {
		for _, c := range commands {
			key := strings.ToLower(c.GetName())
			if key != "" && !seen[key] {
				seen[key] = true
				out = append(out, c)
			}
		}
	}
	for _, c := range CoreBuiltinCommands(tool) {
		switch c.Name {
		case "compact", "btw", "model", "thinking", "settings", "approvals", "context", "diff", "status":
			add([]*sidekickv1.SlashCommand{c})
		}
	}
	for _, v := range [][2]string{{"btw", "旁白追问"}, {"model", "切换模型"}, {"context", "查看上下文用量"}, {"quota", "查看可用额度"}, {"diff", "查看工作区改动"}} {
		add([]*sidekickv1.SlashCommand{{Name: v[0], Description: v[1], Source: sidekickv1.SlashCommandSource_SLASH_COMMAND_SOURCE_BUILTIN}})
	}
	add(advertised)
	add(sidekickBuiltinPrompts())
	if tool == "codex" {
		for _, dir := range []string{cwd, home} {
			if dir == "" {
				continue
			}
			for _, folder := range []string{".agents", ".codex"} {
				add(scanSkillsDir(filepath.Join(dir, folder, "skills")))
			}
		}
	}
	return out
}

// DiscoverCommands combines core built-in CLI commands with real filesystem
// skill/prompt/command/plugin metadata.
func DiscoverCommands(homeDir, tool, cwd string) []*sidekickv1.SlashCommand {
	seen := make(map[string]bool)
	var out []*sidekickv1.SlashCommand

	add := func(cmd *sidekickv1.SlashCommand) {
		if cmd == nil {
			return
		}
		name := strings.TrimPrefix(strings.TrimSpace(cmd.Name), "/")
		if name == "" {
			return
		}
		key := strings.ToLower(name)
		if seen[key] {
			return
		}
		seen[key] = true
		out = append(out, &sidekickv1.SlashCommand{
			Name:        name,
			Description: strings.TrimSpace(cmd.Description),
			ArgsHint:    strings.TrimSpace(cmd.ArgsHint),
			Source:      cmd.Source,
		})
	}

	for _, c := range CoreBuiltinCommands(tool) {
		add(c)
	}
	for _, c := range sidekickBuiltinPrompts() {
		add(c)
	}

	// Project-local custom commands & skills first.
	if cwd != "" {
		for _, c := range scanMarkdownCommandDir(filepath.Join(cwd, ".claude", "commands"), sidekickv1.SlashCommandSource_SLASH_COMMAND_SOURCE_PROJECT) {
			add(c)
		}
		for _, c := range scanMarkdownCommandDir(filepath.Join(cwd, ".codex", "prompts"), sidekickv1.SlashCommandSource_SLASH_COMMAND_SOURCE_PROJECT) {
			add(c)
		}
		for _, skillDir := range []string{
			filepath.Join(cwd, ".agents", "skills"),
			filepath.Join(cwd, ".claude", "skills"),
			filepath.Join(cwd, ".codex", "skills"),
		} {
			for _, c := range scanSkillsDir(skillDir) {
				add(c)
			}
		}
	}

	if homeDir != "" {
		for _, c := range scanMarkdownCommandDir(filepath.Join(homeDir, ".claude", "commands"), sidekickv1.SlashCommandSource_SLASH_COMMAND_SOURCE_USER) {
			add(c)
		}
		for _, c := range scanMarkdownCommandDir(filepath.Join(homeDir, ".codex", "prompts"), sidekickv1.SlashCommandSource_SLASH_COMMAND_SOURCE_USER) {
			add(c)
		}
		for _, skillDir := range []string{
			filepath.Join(homeDir, ".agents", "skills"),
			filepath.Join(homeDir, ".claude", "skills"),
			filepath.Join(homeDir, ".codex", "skills"),
			filepath.Join(homeDir, ".pi", "agent", "skills"),
			filepath.Join(homeDir, ".omp", "agent", "skills"),
			filepath.Join(homeDir, ".grok", "skills"),
		} {
			for _, c := range scanSkillsDir(skillDir) {
				add(c)
			}
		}
		for _, pluginRoot := range []string{
			filepath.Join(homeDir, ".claude", "plugins"),
			filepath.Join(homeDir, ".pi", "agent", "extensions"),
			filepath.Join(homeDir, ".omp", "agent", "extensions"),
		} {
			for _, c := range scanPluginCommands(pluginRoot) {
				add(c)
			}
		}
	}

	return out
}

// CoreBuiltinCommands returns a lean, cross-version built-in fallback list.
// Every supported agent includes /compact.
func CoreBuiltinCommands(tool string) []*sidekickv1.SlashCommand {
	b := func(name, desc, args string) *sidekickv1.SlashCommand {
		return &sidekickv1.SlashCommand{
			Name:        name,
			Description: desc,
			ArgsHint:    args,
			Source:      sidekickv1.SlashCommandSource_SLASH_COMMAND_SOURCE_BUILTIN,
		}
	}
	switch strings.ToLower(strings.TrimSpace(tool)) {
	case "claude":
		return []*sidekickv1.SlashCommand{
			b("compact", "压缩会话上下文（可选重点说明）", "[focus]"),
			b("btw", "旁白追问（不写入主对话上下文）", "<question>"),
			b("clear", "清空当前对话上下文", ""),
			b("model", "切换当前对话模型", ""),
			b("context", "查看上下文窗口占用情况", ""),
			b("diff", "查看当前工作区变更", ""),
			b("review", "代码变更审查", "[target]"),
		}
	case "codex":
		return []*sidekickv1.SlashCommand{
			b("compact", "压缩会话上下文摘要", "[focus]"),
			b("btw", "旁白追问（不写入主对话上下文）", "<question>"),
			b("model", "切换模型或推理强度", ""),
			b("diff", "查看工作区 Git diff", ""),
			b("approvals", "调整审批与权限策略", ""),
			b("status", "显示当前会话状态", ""),
			b("review", "发起代码审查", "[target]"),
		}
	case "pi":
		return []*sidekickv1.SlashCommand{
			b("btw", "旁白追问（不写入主对话上下文）", "<question>"),
			b("model", "打开模型选择弹窗", ""),
			b("thinking", "调整思考强度", ""),
			b("settings", "打开 Pi 会话设置", ""),
			b("compact", "压缩上下文并保留关键状态", "[focus]"),
			b("clear", "开启新会话 / 清空上下文", ""),
			b("tree", "浏览对话分支树", ""),
			b("reload", "重载扩展与技能配置", ""),
		}
	case "omp":
		return []*sidekickv1.SlashCommand{
			b("btw", "旁白追问（不写入主对话上下文）", "<question>"),
			b("model", "打开模型选择弹窗", ""),
			b("thinking", "调整思考强度", ""),
			b("compact", "压缩上下文并保留关键状态", "[focus]"),
			b("clear", "开启新会话 / 清空上下文", ""),
			b("tree", "浏览对话分支树", ""),
			b("status", "查看会话状态", ""),
		}
	case "grok":
		return []*sidekickv1.SlashCommand{
			b("compact", "压缩对话历史释放上下文", "[focus]"),
			b("btw", "旁白追问（不写入主对话上下文）", "<question>"),
			b("context", "查看上下文窗口与会话统计", ""),
			b("model", "切换当前对话模型", ""),
			b("always-approve", "切换自动审批模式", "[on|off]"),
			b("session-info", "查看会话详情", ""),
			b("goal", "设置或查看自主目标", "[objective]"),
			b("help", "显示内置命令帮助", ""),
		}
	case "devin", "antigravity", "agy":
		return []*sidekickv1.SlashCommand{
			b("model", "切换当前对话模型", ""),
			b("compact", "压缩上下文摘要", "[focus]"),
			b("btw", "旁白追问（不写入主对话上下文）", "<question>"),
			b("clear", "清空当前会话上下文", ""),
			b("status", "查看会话状态", ""),
			b("help", "显示内置命令帮助", ""),
		}
	default:
		return []*sidekickv1.SlashCommand{
			b("compact", "压缩上下文摘要", "[focus]"),
			b("clear", "清空当前会话上下文", ""),
			b("status", "查看会话状态", ""),
			b("help", "显示内置命令帮助", ""),
		}
	}
}

func sidekickBuiltinPrompts() []*sidekickv1.SlashCommand {
	p := func(name, desc string) *sidekickv1.SlashCommand {
		return &sidekickv1.SlashCommand{
			Name:        name,
			Description: desc,
			Source:      sidekickv1.SlashCommandSource_SLASH_COMMAND_SOURCE_PLUGIN,
		}
	}
	return []*sidekickv1.SlashCommand{
		p("changes", "Sidekick: 审查当前工作区改动"),
		p("diagnostics", "Sidekick: 修复当前文件诊断错误"),
		p("review", "Sidekick: 代码审查当前目标"),
		p("fix", "Sidekick: 修复选中或当前位置问题"),
		p("explain", "Sidekick: 解释选中或当前代码"),
		p("tests", "Sidekick: 为当前代码编写测试"),
		p("optimize", "Sidekick: 优化选中或当前代码"),
	}
}

func scanSkillsDir(dir string) []*sidekickv1.SlashCommand {
	entries, err := os.ReadDir(dir)
	if err != nil {
		return nil
	}
	var out []*sidekickv1.SlashCommand
	for _, ent := range entries {
		name := ent.Name()
		if strings.HasPrefix(name, ".") {
			continue
		}
		skillRoot := filepath.Join(dir, name)
		info, statErr := os.Stat(skillRoot) // Follow symlinks used by ~/.claude/skills & ~/.pi/agent/skills.
		if statErr != nil || !info.IsDir() {
			continue
		}
		skillMD := filepath.Join(skillRoot, "SKILL.md")
		cmdName, desc := parseMarkdownCommandMeta(skillMD, name)
		if desc == "" {
			desc = "Skill"
		}
		out = append(out, &sidekickv1.SlashCommand{
			Name:        cmdName,
			Description: desc,
			ArgsHint:    "[args]",
			Source:      sidekickv1.SlashCommandSource_SLASH_COMMAND_SOURCE_SKILL,
		})
	}
	sort.Slice(out, func(i, j int) bool { return out[i].Name < out[j].Name })
	return out
}

func scanMarkdownCommandDir(root string, src sidekickv1.SlashCommandSource) []*sidekickv1.SlashCommand {
	info, err := os.Stat(root)
	if err != nil || !info.IsDir() {
		return nil
	}
	var out []*sidekickv1.SlashCommand
	_ = filepath.WalkDir(root, func(path string, d fs.DirEntry, werr error) error {
		if werr != nil || d.IsDir() {
			return nil
		}
		if !strings.HasSuffix(strings.ToLower(d.Name()), ".md") {
			return nil
		}
		rel, rerr := filepath.Rel(root, path)
		if rerr != nil {
			return nil
		}
		noExt := strings.TrimSuffix(filepath.ToSlash(rel), filepath.Ext(rel))
		cmdSlug := strings.ReplaceAll(noExt, "/", ":")
		cmdName, desc := parseMarkdownCommandMeta(path, cmdSlug)
		if cmdSlug != "" {
			cmdName = cmdSlug
		}
		out = append(out, &sidekickv1.SlashCommand{
			Name:        cmdName,
			Description: desc,
			ArgsHint:    "[args]",
			Source:      src,
		})
		return nil
	})
	sort.Slice(out, func(i, j int) bool { return out[i].Name < out[j].Name })
	return out
}

func scanPluginCommands(root string) []*sidekickv1.SlashCommand {
	entries, err := os.ReadDir(root)
	if err != nil {
		return nil
	}
	var out []*sidekickv1.SlashCommand
	for _, ent := range entries {
		if strings.HasPrefix(ent.Name(), ".") {
			continue
		}
		p := filepath.Join(root, ent.Name())
		info, serr := os.Stat(p)
		if serr != nil || !info.IsDir() {
			continue
		}
		out = append(out, scanMarkdownCommandDir(filepath.Join(p, "commands"), sidekickv1.SlashCommandSource_SLASH_COMMAND_SOURCE_PLUGIN)...)
		out = append(out, scanSkillsDir(filepath.Join(p, "skills"))...)
	}
	return out
}

func parseMarkdownCommandMeta(path, fallbackName string) (name, desc string) {
	name = fallbackName
	raw, err := os.ReadFile(path)
	if err != nil {
		return name, ""
	}
	scanner := bufio.NewScanner(bytes.NewReader(raw))
	inFrontmatter := false
	lineNum := 0
	for scanner.Scan() {
		line := strings.TrimSpace(scanner.Text())
		lineNum++
		if lineNum == 1 && line == "---" {
			inFrontmatter = true
			continue
		}
		if inFrontmatter {
			if line == "---" {
				inFrontmatter = false
				if desc != "" {
					break
				}
				continue
			}
			if k, v, ok := strings.Cut(line, ":"); ok {
				k = strings.ToLower(strings.TrimSpace(k))
				v = strings.Trim(strings.TrimSpace(v), `"'`)
				switch k {
				case "name":
					if v != "" {
						name = v
					}
				case "description":
					if desc == "" && v != "" {
						desc = truncateRunes(v, 96)
					}
				}
			}
			continue
		}
		if line == "" || strings.HasPrefix(line, "<!--") {
			continue
		}
		clean := strings.TrimSpace(strings.TrimLeft(line, "# "))
		if clean != "" {
			if desc == "" {
				desc = truncateRunes(clean, 96)
			}
			break
		}
	}
	return name, desc
}

func truncateRunes(s string, maxLen int) string {
	r := []rune(s)
	if len(r) <= maxLen {
		return s
	}
	return string(r[:maxLen-1]) + "…"
}

var skipWalkDirs = map[string]bool{
	".git":         true,
	"node_modules": true,
	"build":        true,
	".gradle":      true,
	".next":        true,
	"target":       true,
	"dist":         true,
	"__pycache__":  true,
}

func scanWorkspaceFiles(ctx context.Context, root string, maxEntries int) ([]*sidekickv1.FileEntry, bool, error) {
	if _, err := exec.LookPath("git"); err == nil {
		if _, gerr := os.Stat(filepath.Join(root, ".git")); gerr == nil {
			if files, truncated, ok := scanGitFiles(ctx, root, maxEntries); ok {
				return files, truncated, nil
			}
		}
	}
	var out []*sidekickv1.FileEntry
	truncated := false
	err := filepath.WalkDir(root, func(path string, d fs.DirEntry, werr error) error {
		if werr != nil {
			return nil
		}
		if d.IsDir() {
			if path != root && skipWalkDirs[d.Name()] {
				return filepath.SkipDir
			}
			return nil
		}
		if len(out) >= maxEntries {
			truncated = true
			return filepath.SkipAll
		}
		rel, rerr := filepath.Rel(root, path)
		if rerr != nil {
			return nil
		}
		var sz uint64
		if info, ierr := d.Info(); ierr == nil && info.Size() > 0 {
			sz = uint64(info.Size())
		}
		out = append(out, &sidekickv1.FileEntry{
			RelPath:   filepath.ToSlash(rel),
			SizeBytes: sz,
		})
		return nil
	})
	return out, truncated, err
}

func scanGitFiles(ctx context.Context, root string, maxEntries int) ([]*sidekickv1.FileEntry, bool, bool) {
	cctx, cancel := context.WithTimeout(ctx, 2*time.Second)
	defer cancel()
	cmd := exec.CommandContext(cctx, "git", "-C", root, "ls-files", "-co", "--exclude-standard", "-z")
	raw, err := cmd.Output()
	if err != nil {
		return nil, false, false
	}
	parts := bytes.Split(raw, []byte{0})
	out := make([]*sidekickv1.FileEntry, 0, min(len(parts), maxEntries))
	truncated := false
	for _, p := range parts {
		if len(p) == 0 {
			continue
		}
		if len(out) >= maxEntries {
			truncated = true
			break
		}
		rel := string(p)
		var sz uint64
		if st, serr := os.Stat(filepath.Join(root, rel)); serr == nil && !st.IsDir() && st.Size() > 0 {
			sz = uint64(st.Size())
		}
		out = append(out, &sidekickv1.FileEntry{
			RelPath:   rel,
			SizeBytes: sz,
		})
	}
	return out, truncated, true
}

func filterAndRankFiles(entries []*sidekickv1.FileEntry, query string, limit int) []*sidekickv1.FileEntry {
	if len(entries) == 0 || limit <= 0 {
		return nil
	}
	if query == "" {
		n := min(limit, len(entries))
		out := make([]*sidekickv1.FileEntry, n)
		copy(out, entries[:n])
		return out
	}
	q := strings.ToLower(query)
	type scored struct {
		entry *sidekickv1.FileEntry
		score int
	}
	var hits []scored
	for _, e := range entries {
		p := strings.ToLower(e.RelPath)
		base := strings.ToLower(filepath.Base(p))
		score := -1
		switch {
		case strings.HasPrefix(base, q):
			score = 0
		case strings.Contains(base, q):
			score = 1
		case strings.HasPrefix(p, q):
			score = 2
		case strings.Contains(p, q):
			score = 3
		case fuzzySubseq(p, q):
			score = 4
		}
		if score >= 0 {
			hits = append(hits, scored{entry: e, score: score})
		}
	}
	sort.SliceStable(hits, func(i, j int) bool {
		if hits[i].score != hits[j].score {
			return hits[i].score < hits[j].score
		}
		if len(hits[i].entry.RelPath) != len(hits[j].entry.RelPath) {
			return len(hits[i].entry.RelPath) < len(hits[j].entry.RelPath)
		}
		return hits[i].entry.RelPath < hits[j].entry.RelPath
	})
	n := min(limit, len(hits))
	out := make([]*sidekickv1.FileEntry, n)
	for i := 0; i < n; i++ {
		out[i] = hits[i].entry
	}
	return out
}

func fuzzySubseq(haystack, needle string) bool {
	if len(needle) > len(haystack) {
		return false
	}
	ni := 0
	for hi := 0; hi < len(haystack) && ni < len(needle); hi++ {
		if haystack[hi] == needle[ni] {
			ni++
		}
	}
	return ni == len(needle)
}
