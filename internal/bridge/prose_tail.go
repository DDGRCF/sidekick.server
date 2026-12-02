package bridge

import (
	"regexp"
	"strings"
)

// proseTail extracts the in-flight assistant prose of the current turn from a
// mux terminal capture. Devin (like most scrolling-region TUIs) commits text
// to its structured history only when a turn segment completes — but renders
// it on screen live. Watching the screen's prose region is therefore the only
// source of typewriter-style streaming for mux sessions. The extraction is
// deliberately conservative: anything ambiguous yields no text rather than
// wrong text, because a false draft is far more confusing than a late one.
//
// Devin screen layout (verified against live captures):
//
//	 ❭ <user prompt echo>            ← turn anchor
//	 <blank>
//	 <prose lines, one-space indent> ← the typewriter content
//	 ◆ <tool lines>                  ← excluded
//	⠋ Thinking · 1m 59s …            ← status line (spinner glyphs)
//	──────… <title> ─                ← footer rule
//	❭ Guide Devin while it works     ← input box placeholder
//	──────…                          ← bottom rule
var ansiRE = regexp.MustCompile("\x1b\\[[0-9;?]*[a-zA-Z]")

type proseTail struct {
	text   string
	status string
}

// extractDevinProseTail parses a devin terminal capture and returns the prose
// of the current turn plus the status-line text when present.
func extractDevinProseTail(capture string) proseTail {
	plain := ansiRE.ReplaceAllString(capture, "")
	lines := strings.Split(plain, "\n")

	// 1. Footer boundary: the input box is the last line starting with ❭ whose
	//    text is a placeholder rather than a prompt echo. Everything from the
	//    rule line directly above it downwards is chrome, not content.
	inputIdx := -1
	for i := len(lines) - 1; i >= 0; i-- {
		t := strings.TrimSpace(lines[i])
		if strings.HasPrefix(t, "❭") {
			inputIdx = i
			break
		}
	}
	if inputIdx < 0 {
		return proseTail{}
	}
	footerStart := inputIdx
	for footerStart-1 >= 0 {
		t := strings.TrimSpace(lines[footerStart-1])
		if isRuleLine(t) || t == "" {
			footerStart--
			continue
		}
		break
	}
	// 2. Status line: sits right before the footer rule block.
	status := ""
	for i := footerStart - 1; i >= 0; i-- {
		t := strings.TrimSpace(lines[i])
		if t == "" {
			continue
		}
		if strings.Contains(t, "Thinking") || strings.Contains(t, "esc twice") ||
			strings.Contains(t, "Compacting") || strings.Contains(t, "interrupt") {
			status = cleanupSpaces(t)
		}
		break
	}

	scroll := lines[:footerStart]

	// 3. Turn anchor: the last prompt echo above the footer. Prompt echoes
	//    start with ❭ but are content, unlike the input placeholder — the
	//    placeholder was already cut away with the footer, so any ❭ line left
	//    in the scroll region is an echo.
	anchor := -1
	for i := len(scroll) - 1; i >= 0; i-- {
		t := strings.TrimSpace(scroll[i])
		if strings.HasPrefix(t, "❭") {
			anchor = i
			break
		}
	}
	if anchor < 0 {
		// No visible prompt echo: either the turn has not started or the echo
		// scrolled beyond the capture. Extracting anything here would risk
		// replaying stale prose from earlier turns, so stay silent.
		return proseTail{status: status}
	}

	start := anchor + 1
	end := len(scroll)
	// Drop the status line from the content region.
	for end > start {
		t := strings.TrimSpace(scroll[end-1])
		if t == "" || strings.Contains(t, "esc twice") || isRuleLine(t) {
			end--
			continue
		}
		break
	}

	// 4. Collect prose lines: skip tool lines (◆), the cwd marker (●), rules,
	//    and spinner lines; keep paragraph structure.
	var out []string
	for i := start; i < end; i++ {
		raw := scroll[i]
		t := strings.TrimSpace(raw)
		switch {
		case t == "":
			// collapse blank runs; they separate prose paragraphs
			if len(out) > 0 && out[len(out)-1] != "" {
				out = append(out, "")
			}
		case strings.HasPrefix(t, "◆"), strings.HasPrefix(t, "●"):
			// tool / cwd lines terminate the current prose paragraph run but
			// the turn may continue with more prose afterwards
			if len(out) > 0 && out[len(out)-1] != "" {
				out = append(out, "")
			}
		case isRuleLine(t), strings.Contains(t, "esc twice"):
			// chrome
		case isSpinnerGlyph(t):
			// bare spinner lines
		default:
			out = append(out, cleanupSpaces(t))
		}
	}
	// trim trailing blanks
	for len(out) > 0 && out[len(out)-1] == "" {
		out = out[:len(out)-1]
	}
	text := strings.TrimSpace(strings.Join(out, "\n"))
	// Devin indents prose with a leading space; line-level noise below two
	// words is more likely a rendering artifact than streamed prose.
	if len([]rune(text)) < 4 {
		text = ""
	}
	return proseTail{text: text, status: status}
}

func isRuleLine(t string) bool {
	if len(t) < 10 {
		return false
	}
	n := 0
	for _, r := range t {
		if r == '─' {
			n++
		}
	}
	return n >= 10
}

func isSpinnerGlyph(t string) bool {
	for _, r := range t {
		if r >= '⠀' && r <= '⣿' {
			continue
		}
		return false
	}
	return len(t) > 0
}

// cleanupSpaces normalizes the wide spacing devin applies to CJK text and
// collapses runs of ASCII whitespace.
func cleanupSpaces(s string) string {
	return strings.Join(strings.Fields(s), " ")
}

func truncateStatusRunes(s string, max int) string {
	rs := []rune(strings.TrimSpace(s))
	if len(rs) <= max {
		return string(rs)
	}
	return strings.TrimSpace(string(rs[:max-1])) + "…"
}

// extractAntigravityLiveStatus extracts the lightweight active phase label
// (e.g. "Running command... 1s", "Reading...", "Writing...", "Working...") from
// an Antigravity (`agy`) TUI capture while a turn is in progress. Returns "" on
// idle screens so finished turns never synthesize stale activity.
func extractAntigravityLiveStatus(capture string) string {
	if capture == "" {
		return ""
	}
	plain := ansiRE.ReplaceAllString(capture, "")
	lines := strings.Split(plain, "\n")

	// Confirm an active turn footer near the bottom before reading status lines.
	footerIdx := -1
	checked := 0
	for i := len(lines) - 1; i >= 0 && checked < 6; i-- {
		t := strings.TrimSpace(lines[i])
		if t == "" {
			continue
		}
		checked++
		low := strings.ToLower(t)
		if strings.Contains(low, "esc to cancel") || strings.Contains(low, "esc to interrupt") {
			footerIdx = i
			break
		}
	}
	if footerIdx < 0 {
		return ""
	}

	// Skip the composer input box (`>` bounded by rule lines) above the footer.
	scanTop := footerIdx
	for i := footerIdx - 1; i >= 0 && i >= footerIdx-10; i-- {
		t := strings.TrimSpace(lines[i])
		if t == ">" || strings.HasPrefix(t, "> ") || t == "❯" || strings.HasPrefix(t, "❯ ") {
			scanTop = i
			for scanTop-1 >= 0 {
				above := strings.TrimSpace(lines[scanTop-1])
				if above == "" || isRuleLine(above) {
					scanTop--
					continue
				}
				break
			}
			break
		}
	}

	seenNonEmpty := 0
	for i := scanTop - 1; i >= 0 && seenNonEmpty < 8; i-- {
		t := strings.TrimSpace(lines[i])
		if t == "" || isRuleLine(t) || strings.HasPrefix(t, "└") {
			continue
		}
		seenNonEmpty++

		rs := []rune(t)
		if len(rs) > 0 && rs[0] >= '⠀' && rs[0] <= '⣿' {
			cleaned := strings.TrimLeftFunc(t, func(r rune) bool {
				return (r >= '⠀' && r <= '⣿') || r == ' ' || r == '\t'
			})
			cleaned = cleanupSpaces(cleaned)
			if cleaned != "" {
				return truncateStatusRunes(cleaned, 72)
			}
		}

		for _, prefix := range []string{"● ", "○ "} {
			if strings.HasPrefix(t, prefix) {
				body := cleanupSpaces(strings.TrimPrefix(t, prefix))
				low := strings.ToLower(body)
				if strings.HasPrefix(low, "thought") ||
					strings.HasPrefix(low, "thinking") ||
					strings.HasPrefix(low, "reading") ||
					strings.HasPrefix(low, "resolving") ||
					strings.HasPrefix(low, "writing") ||
					strings.HasPrefix(low, "working") ||
					strings.HasPrefix(low, "running") ||
					strings.HasPrefix(low, "explored") ||
					strings.HasPrefix(low, "used ") ||
					strings.HasPrefix(low, "ran ") ||
					strings.HasPrefix(low, "searching") ||
					strings.HasPrefix(low, "editing") {
					return truncateStatusRunes(body, 72)
				}
			}
		}
	}
	return "工作中…"
}
