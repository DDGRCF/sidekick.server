package bridge

import (
	"regexp"
	"strings"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

var (
	dialogAnsiRe     = regexp.MustCompile(`\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[@-Z\\-_]`)
	dialogScrollRe   = regexp.MustCompile(`^\((\d+/\d+)\)$`)
	dialogNumberedRe = regexp.MustCompile(`^(\d+)[.)]\s+(.+)$`)
)

// DetectInteractiveDialog inspects a terminal screen snapshot exclusively for
// active secondary TUI popups/selectors (such as /model, /thinking, /settings,
// permission confirmations, or option pickers) across pi, codex, claude,
// antigravity (agy), and devin.
//
// It returns nil (or Open=false) during normal chat/idle states and NEVER
// feeds raw terminal text into Chat Message or StreamingDraft streams.
func DetectInteractiveDialog(tool string, rawANSI []byte) *sidekickv1.InteractiveDialog {
	if len(rawANSI) == 0 {
		return nil
	}
	lines := stripDialogANSI(rawANSI)
	if len(lines) == 0 {
		return nil
	}

	toolNorm := strings.ToLower(strings.TrimSpace(tool))
	if toolNorm == "agy" {
		toolNorm = "antigravity"
	}

	// Check bottom window (popups always dock at the lower portion of the pane).
	window := lines
	if len(window) > 40 {
		window = window[len(window)-40:]
	}

	// 1. Pi-specific bordered dialogs (/model, /thinking, /settings, /theme, /resume, etc.).
	if toolNorm == "pi" || hasPiDialogSignature(window) {
		if d := parsePiBorderedDialog(window); d != nil {
			return d
		}
	}

	// 2. Claude / Codex / Devin / Antigravity / generic permission & selector menus.
	if d := parseGenericInteractiveDialog(toolNorm, window); d != nil {
		return d
	}
	return nil
}

func stripDialogANSI(rawANSI []byte) []string {
	clean := dialogAnsiRe.ReplaceAllString(string(rawANSI), "")
	clean = strings.ReplaceAll(clean, "\r\n", "\n")
	rawLines := strings.Split(clean, "\n")
	out := make([]string, 0, len(rawLines))
	for _, ln := range rawLines {
		if idx := strings.LastIndexByte(ln, '\r'); idx >= 0 {
			ln = ln[idx+1:]
		}
		out = append(out, strings.TrimRight(ln, " \t"))
	}
	for len(out) > 0 && strings.TrimSpace(out[len(out)-1]) == "" {
		out = out[:len(out)-1]
	}
	return out
}

func isDialogRuleLine(t string) bool {
	if t == "" {
		return false
	}
	rules := 0
	for _, r := range t {
		if strings.ContainsRune("─━═-_╭╮╰╯┌┐└┘", r) {
			rules++
		} else if r != ' ' && r != '\t' {
			return false
		}
	}
	return rules >= 6
}

func hasPiDialogSignature(lines []string) bool {
	for _, ln := range lines {
		low := strings.ToLower(strings.TrimSpace(ln))
		if strings.Contains(low, "only showing models from configured providers") ||
			strings.Contains(low, "cycles thinking levels in-session") ||
			strings.Contains(low, "enter/space to change") ||
			(strings.Contains(low, "to select") && strings.Contains(low, "to cancel")) ||
			(strings.Contains(low, "scope:") && strings.Contains(low, "all") && strings.Contains(low, "scoped")) ||
			(strings.Contains(low, "tab scope") && strings.Contains(low, "scoped")) {
			return true
		}
	}
	return false
}

func isPiFooterStatusLine(t string) bool {
	low := strings.ToLower(strings.TrimSpace(t))
	if low == "" {
		return false
	}
	// Pi bottom status bar: "deepseek/deepseek-v4.1-flash ◕ high · ░░░░░░ 0%/1.0M"
	if strings.Contains(low, "%/") && strings.Contains(low, "·") {
		return true
	}
	if strings.Contains(low, "· ●") || strings.Contains(low, "adhd on") || strings.Contains(low, "adhd off") {
		return true
	}
	return false
}

func parsePiBorderedDialog(lines []string) *sidekickv1.InteractiveDialog {
	// Find bottom-most confirm/cancel hint line that proves a Pi selector dialog is open.
	hintIdx := -1
	hintText := ""
	for i := len(lines) - 1; i >= 0; i-- {
		t := strings.TrimSpace(lines[i])
		low := strings.ToLower(t)
		if (strings.Contains(low, "to select") && strings.Contains(low, "to cancel")) ||
			(strings.Contains(low, "enter") && strings.Contains(low, "esc") && (strings.Contains(low, "select") || strings.Contains(low, "confirm") || strings.Contains(low, "cancel") || strings.Contains(low, "change"))) ||
			strings.Contains(low, "enter/space to change") ||
			strings.Contains(low, "↑↓ navigate") ||
			strings.Contains(low, "esc to abandon") {
			hintIdx = i
			hintText = t
			break
		}
	}

	// On short terminals (e.g. 80x24), Pi's bottom hint line can clip off the bottom of
	// the viewport while the model/thinking/settings header + options are still active.
	// Allow strong Pi dialog header anchors as a fallback when hintIdx < 0.
	endIdx := hintIdx
	if endIdx < 0 {
		anchorIdx := -1
		for i := len(lines) - 1; i >= 0; i-- {
			low := strings.ToLower(strings.TrimSpace(lines[i]))
			if strings.Contains(low, "only showing models from configured providers") ||
				(strings.Contains(low, "scope:") && strings.Contains(low, "scoped")) ||
				(strings.Contains(low, "tab scope") && strings.Contains(low, "scoped")) ||
				strings.Contains(low, "cycles thinking levels") ||
				low == "thinking level" {
				anchorIdx = i
				break
			}
		}
		if anchorIdx < 0 {
			return nil
		}
		endIdx = len(lines)
		for i := len(lines) - 1; i > anchorIdx; i-- {
			t := strings.TrimSpace(lines[i])
			if isDialogRuleLine(t) || isPiFooterStatusLine(t) {
				endIdx = i
			} else if endIdx < len(lines) {
				break
			}
		}
		hintText = "Enter 选择 · Esc 取消"
	}

	// Find the top border of this dialog block above endIdx.
	startIdx := 0
	for i := endIdx - 1; i >= 0; i-- {
		if isDialogRuleLine(strings.TrimSpace(lines[i])) {
			startIdx = i + 1
			break
		}
	}
	block := lines[startIdx:endIdx]
	if len(block) == 0 {
		return nil
	}

	kind := "select"
	title := "选择项"
	subtitle := ""
	query := ""
	searchable := false
	noMatches := false

	// Pre-scan hint & block for dialog kind and cursor presence so indented option rows
	// (such as Pi /settings rows) are parsed accurately in a single pass.
	hintLow := strings.ToLower(hintText)
	if strings.Contains(hintLow, "enter/space to change") {
		kind = "settings"
		title = "会话设置"
		searchable = true
	}
	hasCursorRow := false
	for _, raw := range block {
		tr := strings.TrimSpace(strings.Trim(raw, "│"))
		for _, cursor := range []string{"→ ", "❯ ", "› ", "▸ "} {
			if strings.HasPrefix(tr, cursor) {
				hasCursorRow = true
				break
			}
		}
		if hasCursorRow {
			break
		}
	}

	var options []*sidekickv1.InteractiveDialogOption
	selectedIdx := int32(-1)
	footerReached := false

	for _, raw := range block {
		t := strings.TrimSpace(raw)
		if t == "" || isDialogRuleLine(t) || isPiFooterStatusLine(t) {
			continue
		}
		// Strip optional vertical box borders around dialog rows.
		t = strings.TrimSpace(strings.Trim(t, "│"))
		if t == "" {
			continue
		}
		low := strings.ToLower(t)

		// Detect dialog kind & title metadata.
		switch {
		case strings.Contains(low, "only showing models from configured providers") ||
			(strings.Contains(low, "scope:") && strings.Contains(low, "scoped")):
			kind = "model"
			title = "选择模型"
			searchable = true
			continue
		case strings.Contains(low, "select model") || strings.Contains(low, "choose a model"):
			kind = "model"
			title = "选择模型"
			continue
		case strings.Contains(low, "tab") && strings.Contains(low, "scope"):
			kind = "model"
			title = "选择模型"
			searchable = true
			continue
		case low == "thinking level":
			kind = "thinking"
			title = "思考强度"
			searchable = true
			continue
		case strings.Contains(low, "cycles thinking levels"):
			kind = "thinking"
			title = "思考强度"
			searchable = true
			continue
		case strings.HasPrefix(low, "model name:") ||
			strings.HasPrefix(low, "model catalogs refreshed") ||
			strings.HasPrefix(low, "refreshing model catalogs"):
			if strings.HasPrefix(low, "model name:") || strings.HasPrefix(low, "refreshing model catalogs") {
				if subtitle == "" {
					subtitle = t
				}
			}
			if len(options) > 0 {
				footerReached = true
			}
			continue
		case strings.HasPrefix(low, "no matching"):
			noMatches = true
			subtitle = "没有匹配的选项"
			footerReached = true
			continue
		case dialogScrollRe.MatchString(t):
			subtitle = t
			if len(options) > 0 {
				footerReached = true
			}
			continue
		}

		// Search input line in Pi selectors (`> query` or `>`).
		if t == ">" || strings.HasPrefix(t, "> ") {
			searchable = true
			query = strings.TrimSpace(strings.TrimPrefix(t, ">"))
			continue
		}

		if footerReached {
			continue
		}

		// Skip wrapped trailing token continuations from a previous model line (e.g. bare "default").
		if len(options) > 0 && !strings.HasPrefix(raw, " ") && !strings.HasPrefix(t, "→") && !strings.HasPrefix(t, "❯") && !strings.HasPrefix(t, "›") && !strings.HasPrefix(t, "▸") {
			continue
		}

		// Parse Pi selector option rows:
		// ModelSelector:    "→ ✓ deepseek/deepseek-v4.1-flash [commandcode] · default"
		// ThinkingSelector: "→ ✓ high       Deep reasoning (~16k tokens) · default"
		// SettingsSelector: "→ Auto-compact                      true"
		// Generic:          "→ 1. Option" / "  2. Option"
		optKind := kind
		if optKind == "select" && (searchable || hasCursorRow) {
			optKind = "settings"
		}
		if opt := parseOptionRow(raw, optKind); opt != nil {
			if opt.Selected && selectedIdx < 0 {
				selectedIdx = int32(len(options))
			}
			options = append(options, opt)
			continue
		}

		// Capture first non-option header line as title if still generic.
		if title == "选择项" && len(options) == 0 && !strings.HasPrefix(low, "type something") {
			title = t
		}
	}

	if len(options) == 0 {
		if searchable && (noMatches || query != "") {
			return &sidekickv1.InteractiveDialog{
				Open:          true,
				Kind:          kind,
				Title:         title,
				Subtitle:      subtitle,
				Query:         query,
				Options:       nil,
				SelectedIndex: 0,
				Hint:          hintText,
				Searchable:    true,
			}
		}
		return nil
	}
	if selectedIdx < 0 {
		selectedIdx = 0
		options[0].Selected = true
	}
	return &sidekickv1.InteractiveDialog{
		Open:          true,
		Kind:          kind,
		Title:         title,
		Subtitle:      subtitle,
		Query:         query,
		Options:       options,
		SelectedIndex: selectedIdx,
		Hint:          hintText,
		Searchable:    searchable,
	}
}

func parseGenericInteractiveDialog(_ string, lines []string) *sidekickv1.InteractiveDialog {
	// Require a strong interactive dialog anchor (permission prompt, model selector title,
	// or explicit confirm/cancel navigation hint) so normal chat prose is NEVER misclassified.
	anchorIdx := -1
	kind := "menu"
	title := ""
	hint := ""
	searchable := false

	for i := len(lines) - 1; i >= 0; i-- {
		t := strings.TrimSpace(lines[i])
		low := strings.ToLower(t)
		if (strings.Contains(low, "enter") && strings.Contains(low, "esc")) ||
			strings.Contains(low, "press enter to confirm") ||
			strings.Contains(low, "enter to select") ||
			strings.Contains(low, "enter to confirm") ||
			strings.Contains(low, "↑↓") || strings.Contains(low, "↑/↓") {
			hint = t
			anchorIdx = i
			break
		}
	}

	scanEnd := len(lines)
	if anchorIdx >= 0 {
		scanEnd = anchorIdx
	}
	scanStart := scanEnd - 22
	if scanStart < 0 {
		scanStart = 0
	}

	// Scan for explicit dialog titles (Claude/Codex/Devin/Agy).
	titleIdx := -1
	for i := scanEnd - 1; i >= scanStart; i-- {
		t := strings.TrimSpace(strings.Trim(lines[i], "│"))
		low := strings.ToLower(t)
		switch {
		case strings.Contains(low, "select model") || strings.Contains(low, "choose a model") || low == "models":
			kind = "model"
			title = "选择模型"
			titleIdx = i
		case strings.Contains(low, "thinking level") || strings.Contains(low, "reasoning effort"):
			kind = "thinking"
			title = "思考强度"
			titleIdx = i
		case strings.Contains(low, "do you want to proceed") ||
			strings.Contains(low, "do you want to allow") ||
			strings.Contains(low, "do you want to make this edit") ||
			strings.Contains(low, "approve this command") ||
			strings.Contains(low, "permission required"):
			kind = "permission"
			title = t
			titleIdx = i
		}
		if titleIdx >= 0 {
			break
		}
	}

	if anchorIdx < 0 && titleIdx < 0 {
		return nil
	}

	blockStart := scanStart
	if titleIdx >= 0 {
		blockStart = titleIdx + 1
	} else {
		for i := scanEnd - 1; i >= scanStart; i-- {
			if isDialogRuleLine(strings.TrimSpace(lines[i])) {
				blockStart = i + 1
				break
			}
		}
	}

	var options []*sidekickv1.InteractiveDialogOption
	selectedIdx := int32(-1)
	query := ""

	for i := blockStart; i < scanEnd; i++ {
		raw := lines[i]
		t := strings.TrimSpace(strings.Trim(raw, "│"))
		if t == "" || isDialogRuleLine(t) {
			continue
		}
		if strings.HasPrefix(strings.ToLower(t), "search:") || strings.HasPrefix(strings.ToLower(t), "filter:") {
			searchable = true
			if idx := strings.IndexByte(t, ':'); idx >= 0 {
				query = strings.TrimSpace(t[idx+1:])
			}
			continue
		}
		if opt := parseOptionRow(raw, kind); opt != nil {
			if opt.Selected && selectedIdx < 0 {
				selectedIdx = int32(len(options))
			}
			options = append(options, opt)
			continue
		}
		if title == "" && len(options) == 0 {
			title = t
		}
	}

	if len(options) < 2 {
		return nil
	}
	if selectedIdx < 0 {
		selectedIdx = 0
		options[0].Selected = true
	}
	if title == "" {
		title = "交互选择"
	}
	return &sidekickv1.InteractiveDialog{
		Open:          true,
		Kind:          kind,
		Title:         title,
		Query:         query,
		Options:       options,
		SelectedIndex: selectedIdx,
		Hint:          hint,
		Searchable:    searchable,
	}
}

func parseOptionRow(raw, kind string) *sidekickv1.InteractiveDialogOption {
	// Preserve leading whitespace check to distinguish indented list items from headings.
	clean := strings.TrimSpace(strings.Trim(raw, "│"))
	if clean == "" {
		return nil
	}

	selected := false
	rest := clean
	for _, cursor := range []string{"→ ", "❯ ", "› ", "▸ ", "> "} {
		if strings.HasPrefix(rest, cursor) {
			selected = true
			rest = strings.TrimSpace(strings.TrimPrefix(rest, cursor))
			break
		}
	}

	current := false
	if strings.HasPrefix(rest, "✓ ") || strings.HasPrefix(rest, "✔ ") {
		current = true
		rest = strings.TrimSpace(strings.TrimPrefix(strings.TrimPrefix(rest, "✓ "), "✔ "))
	}

	numbered := false
	if m := dialogNumberedRe.FindStringSubmatch(rest); len(m) == 3 {
		numbered = true
		rest = strings.TrimSpace(m[2])
	}

	// Must look like an actual option row: either cursor-selected, current-marked, numbered,
	// or indented row inside a known model/thinking/settings selector.
	isIndented := strings.HasPrefix(raw, "  ") || strings.HasPrefix(strings.TrimPrefix(strings.TrimSpace(raw), "│"), "  ")
	allowIndented := isIndented && (kind == "model" || kind == "thinking" || kind == "settings")
	if !selected && !current && !numbered && !allowIndented {
		return nil
	}
	if rest == "" {
		return nil
	}
	// Reject hint/footer/search lines accidentally indented.
	low := strings.ToLower(rest)
	if strings.Contains(low, "to select") || strings.Contains(low, "to cancel") ||
		strings.Contains(low, "esc to ") || strings.Contains(low, "enter to ") ||
		strings.Contains(low, "enter/space to ") ||
		strings.HasPrefix(low, "model name:") ||
		strings.HasPrefix(low, "model catalogs ") ||
		strings.HasPrefix(low, "no matching") ||
		dialogScrollRe.MatchString(rest) {
		return nil
	}

	if strings.Contains(low, "(current)") {
		current = true
		rest = strings.TrimSpace(strings.ReplaceAll(rest, "(current)", ""))
	}

	label, desc := splitOptionLabelAndDescription(rest, kind)
	if label == "" {
		return nil
	}
	return &sidekickv1.InteractiveDialogOption{
		Label:       label,
		Description: desc,
		Selected:    selected,
		Current:     current,
	}
}

func splitOptionLabelAndDescription(rest, kind string) (label, desc string) {
	// Pi ModelSelector format: "deepseek/deepseek-v4.1-flash [commandcode] · default"
	if kind == "model" {
		if idx := strings.IndexByte(rest, '['); idx > 0 {
			label = strings.TrimSpace(rest[:idx])
			desc = strings.TrimSpace(rest[idx:])
			return label, desc
		}
	}
	// Column-aligned description separated by >=2 spaces (Pi ThinkingSelector / Claude /model).
	if idx := strings.Index(rest, "  "); idx > 0 {
		label = strings.TrimSpace(rest[:idx])
		desc = strings.TrimSpace(rest[idx:])
		return label, desc
	}
	return strings.TrimSpace(rest), ""
}
