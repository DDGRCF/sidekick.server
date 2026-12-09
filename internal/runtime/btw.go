package runtime

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"os/exec"
	"strings"
	"time"
	"unicode/utf8"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

const (
	btwMaxContextBytes = 40_000
	btwMaxHistoryTurns = 10
	btwMaxHistoryBytes = 12_000
	btwMaxQuoteBytes   = 4_000
)

// BtwTurn represents one previous turn in an out-of-band /btw side thread.
type BtwTurn struct {
	Role string // "user" or "assistant"
	Text string
}

// BtwInput describes an out-of-band /btw query against a session snapshot.
type BtwInput struct {
	Tool            string
	Model           string
	Cwd             string
	Messages        []*sidekickv1.Message
	FallbackContext string
	Question        string
	QuoteAuthor     string
	QuoteExcerpt    string
	History         []BtwTurn
	CmdFactory      CommandFactory
}

// isBtwCommand reports whether trimmed input is a `/btw` side question and returns the question body.
func isBtwCommand(trimmed string) (question string, ok bool) {
	if trimmed == "/btw" {
		return "", true
	}
	if strings.HasPrefix(trimmed, "/btw ") {
		return strings.TrimSpace(strings.TrimPrefix(trimmed, "/btw")), true
	}
	return "", false
}

func tailUTF8Safe(s string, maxBytes int) string {
	if maxBytes <= 0 || len(s) <= maxBytes {
		return s
	}
	start := len(s) - maxBytes
	for start < len(s) && !utf8.RuneStart(s[start]) {
		start++
	}
	return s[start:]
}

func headUTF8Safe(s string, maxBytes int) string {
	if maxBytes <= 0 || len(s) <= maxBytes {
		return s
	}
	end := maxBytes
	for end > 0 && !utf8.RuneStart(s[end]) {
		end--
	}
	return strings.TrimSpace(s[:end]) + "…"
}

// buildBtwPromptTranscript serializes recent non-aside messages into a bounded plain-text transcript.
func buildBtwPromptTranscript(msgs []*sidekickv1.Message) string {
	var sections []string
	for _, m := range msgs {
		if m == nil {
			continue
		}
		if m.Role != sidekickv1.Role_ROLE_USER && m.Role != sidekickv1.Role_ROLE_ASSISTANT {
			continue
		}
		var lines []string
		for _, p := range m.Parts {
			switch k := p.Kind.(type) {
			case *sidekickv1.Part_Text:
				txt := strings.TrimSpace(k.Text.GetText())
				if txt == "" {
					continue
				}
				// Skip previous /btw commands and aside answers so side questions stay isolated.
				if strings.HasPrefix(txt, "/btw") ||
					strings.HasPrefix(txt, "> **[旁白 /btw]**") ||
					strings.HasPrefix(txt, "**[旁白 /btw]**") ||
					strings.HasPrefix(txt, "[旁白 /btw]") {
					continue
				}
				lines = append(lines, txt)
			case *sidekickv1.Part_ToolCall:
				if name := strings.TrimSpace(k.ToolCall.GetName()); name != "" {
					in := strings.TrimSpace(k.ToolCall.GetInputJson())
					if len(in) > 300 {
						in = headUTF8Safe(in, 300)
					}
					lines = append(lines, fmt.Sprintf("Tool call: %s(%s)", name, in))
				}
			}
		}
		if len(lines) == 0 {
			continue
		}
		label := "User"
		if m.Role == sidekickv1.Role_ROLE_ASSISTANT {
			label = "Assistant"
		}
		sections = append(sections, label+": "+strings.Join(lines, "\n"))
	}
	joined := strings.Join(sections, "\n\n")
	if len(joined) <= btwMaxContextBytes {
		return joined
	}
	return fmt.Sprintf("[Earlier context omitted; showing the last %d bytes.]\n%s", btwMaxContextBytes, tailUTF8Safe(joined, btwMaxContextBytes))
}

func formatBtwHistory(turns []BtwTurn) string {
	if len(turns) == 0 {
		return ""
	}
	var cleaned []string
	for _, t := range turns {
		txt := strings.TrimSpace(t.Text)
		if txt == "" {
			continue
		}
		label := "User"
		if strings.EqualFold(strings.TrimSpace(t.Role), "assistant") {
			label = "Assistant"
		}
		cleaned = append(cleaned, label+": "+txt)
	}
	if len(cleaned) == 0 {
		return ""
	}
	if len(cleaned) > btwMaxHistoryTurns {
		cleaned = cleaned[len(cleaned)-btwMaxHistoryTurns:]
	}
	joined := strings.Join(cleaned, "\n\n")
	if len(joined) <= btwMaxHistoryBytes {
		return joined
	}
	return "[Earlier side turns omitted.]\n" + tailUTF8Safe(joined, btwMaxHistoryBytes)
}

// BuildBtwPrompt constructs an out-of-band prompt with bounded session context, optional quoted excerpt, and side-thread history.
func BuildBtwPrompt(in BtwInput) string {
	var prompt strings.Builder
	prompt.WriteString("You are answering an out-of-band /btw side question about the ongoing coding session. ")
	prompt.WriteString("Do not invoke tools or modify files. Answer concisely and directly in the user's language.\n\n")

	ctxText := buildBtwPromptTranscript(in.Messages)
	if ctxText == "" {
		if fb := strings.TrimSpace(in.FallbackContext); fb != "" {
			if len(fb) > btwMaxContextBytes {
				fb = fmt.Sprintf("[Earlier terminal context omitted; showing the last %d bytes.]\n%s", btwMaxContextBytes, tailUTF8Safe(fb, btwMaxContextBytes))
			}
			ctxText = fb
		}
	}
	if ctxText != "" {
		prompt.WriteString("Session context:\n")
		prompt.WriteString(ctxText)
		prompt.WriteString("\n\n")
	}
	if qExcerpt := strings.TrimSpace(in.QuoteExcerpt); qExcerpt != "" {
		if len(qExcerpt) > btwMaxQuoteBytes {
			qExcerpt = headUTF8Safe(qExcerpt, btwMaxQuoteBytes)
		}
		if author := strings.TrimSpace(in.QuoteAuthor); author != "" {
			fmt.Fprintf(&prompt, "Quoted excerpt (from %s):\n%s\n\n", author, qExcerpt)
		} else {
			fmt.Fprintf(&prompt, "Quoted excerpt:\n%s\n\n", qExcerpt)
		}
	}
	if hist := formatBtwHistory(in.History); hist != "" {
		prompt.WriteString("Previous side-thread turns:\n")
		prompt.WriteString(hist)
		prompt.WriteString("\n\n")
	}
	prompt.WriteString("Side question:\n")
	prompt.WriteString(strings.TrimSpace(in.Question))
	return prompt.String()
}

// ExecuteBtw runs an isolated ephemeral CLI invocation for `/btw` without mutating the main conversation.
func ExecuteBtw(ctx context.Context, in BtwInput) (string, error) {
	question := strings.TrimSpace(in.Question)
	if question == "" {
		return "", errors.New("用法：/btw <问题>")
	}
	tool := CanonicalTool(in.Tool)
	bin, args, positional, supported := btwCommandSpec(tool, in.Model)
	if !supported {
		return "", fmt.Errorf("当前 %s 运行时暂不支持旁白单轮查询", tool)
	}
	promptText := BuildBtwPrompt(in)

	if ctx == nil {
		ctx = context.Background()
	}
	runCtx, cancel := context.WithTimeout(ctx, 90*time.Second)
	defer cancel()

	cmdArgs := append([]string(nil), args...)
	if positional {
		cmdArgs = append(cmdArgs, promptText)
	}
	var (
		cmd *exec.Cmd
		err error
	)
	if in.CmdFactory != nil {
		cmd, err = in.CmdFactory(runCtx, tool+"-btw", in.Cwd, cmdArgs, nil)
	} else {
		resolvedBin := bin
		if r, rerr := ResolveToolBinary(tool); rerr == nil {
			resolvedBin = r
		}
		cmd = exec.CommandContext(runCtx, resolvedBin, cmdArgs...)
		if strings.TrimSpace(in.Cwd) != "" {
			cmd.Dir = in.Cwd
		}
	}
	if err != nil {
		return "", fmt.Errorf("启动失败：%w", err)
	}
	if !positional {
		cmd.Stdin = strings.NewReader(promptText)
	}
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	if runErr := cmd.Run(); runErr != nil {
		if errors.Is(runCtx.Err(), context.Canceled) {
			return "", errors.New("旁白查询已取消")
		}
		if errors.Is(runCtx.Err(), context.DeadlineExceeded) {
			return "", errors.New("旁白查询超时（90s）")
		}
		detail := strings.TrimSpace(stderr.String())
		if detail == "" {
			detail = runErr.Error()
		}
		if len(detail) > 400 {
			detail = headUTF8Safe(detail, 400)
		}
		return "", fmt.Errorf("查询失败：%s", detail)
	}
	answer := strings.TrimSpace(stdout.String())
	if answer == "" {
		answer = "（无回答内容）"
	}
	return answer, nil
}

// handleOutOfBandBtw answers legacy in-band `/btw <question>` prompts asynchronously
// without mutating the main agent process.
func (b *sessionBase) handleOutOfBandBtw(trimmed, question string) {
	model := b.Config().GetModel()
	b.appendMessage(sidekickv1.Role_ROLE_USER, "", "", &sidekickv1.Part{
		Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: trimmed}},
	})
	if strings.TrimSpace(question) == "" {
		b.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, "", model, &sidekickv1.Part{
			Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: "[旁白 /btw] 用法：/btw <问题>"}},
		})
		return
	}

	tool := CanonicalTool(b.tool)
	if _, _, _, supported := btwCommandSpec(tool, model); !supported {
		b.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, "", model, &sidekickv1.Part{
			Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: fmt.Sprintf("[旁白 /btw] 当前 %s 运行时暂不支持旁白单轮查询。", tool)}},
		})
		return
	}

	recent, _, _ := b.MessagesPage(0, 0, 60)
	baselineUserSeq := b.LatestUserSeq()
	wasRunning := b.Config().GetIsRunning()
	if !wasRunning {
		b.setRunning(true)
		b.updateDraftCoalesced(&sidekickv1.StreamingDraft{
			Active: true,
			Model:  model,
			Status: "旁白思考中…",
		})
	}

	go func() {
		answer, err := ExecuteBtw(context.Background(), BtwInput{
			Tool:       tool,
			Model:      model,
			Cwd:        b.cwd,
			Messages:   recent,
			Question:   question,
			CmdFactory: b.cmdFactory,
		})
		var outMsg string
		if err != nil {
			outMsg = "[旁白 /btw] " + err.Error()
		} else {
			outMsg = fmt.Sprintf("> **[旁白 /btw]** %s\n\n%s", strings.TrimSpace(question), answer)
		}

		if !wasRunning && b.LatestUserSeq() == baselineUserSeq {
			b.updateDraftCoalesced(&sidekickv1.StreamingDraft{Active: false, Model: model})
			b.flushDraftNow()
			b.setRunning(false)
		}
		b.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, "", model, &sidekickv1.Part{
			Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: outMsg}},
		})
	}()
}

func btwCommandSpec(tool, model string) (bin string, args []string, positional, ok bool) {
	switch tool {
	case "pi":
		args = []string{"-p", "--no-session", "--no-tools", "--no-extensions", "--no-skills", "--no-prompt-templates", "--no-mcp"}
		if m := strings.TrimSpace(model); m != "" {
			args = append(args, "--model", m)
		}
		args = append(args, "--")
		return "pi", args, true, true
	case "claude":
		args = []string{"-p", "--no-session-persistence", "--tools", "", "--output-format", "text"}
		if m := strings.TrimSpace(model); m != "" {
			args = append(args, "--model", m)
		}
		return "claude", args, false, true
	case "codex":
		args = []string{"exec", "--ephemeral", "--skip-git-repo-check", "-s", "read-only"}
		if m := strings.TrimSpace(model); m != "" {
			args = append(args, "-m", m)
		}
		args = append(args, "-")
		return "codex", args, false, true
	case "antigravity":
		args = []string{"--print", "--disable-slash-commands", "--output-format", "text"}
		if m := strings.TrimSpace(model); m != "" {
			args = append(args, "--model", m)
		}
		return "agy", args, false, true
	case "omp":
		args = []string{"-p", "--no-session", "--no-tools"}
		if m := strings.TrimSpace(model); m != "" {
			args = append(args, "--model", m)
		}
		return "omp", args, false, true
	case "grok":
		args = []string{"-p", "--output-format", "plain", "--tools", "", "--no-memory", "--no-subagents"}
		if m := strings.TrimSpace(model); m != "" {
			args = append(args, "--model", m)
		}
		return "grok", args, false, true
	case "opencode":
		// No --no-session exists, so the throwaway session is tagged with a title
		// the history parser filters out of the phone list.
		args = []string{"run", "--title", "sidekick btw"}
		if m := strings.TrimSpace(model); m != "" {
			args = append(args, "--model", m)
		}
		return "opencode", args, true, true
	case "devin":
		args = []string{"-p", "--respect-workspace-trust", "false", "--permission-mode", "auto"}
		if m := strings.TrimSpace(model); m != "" {
			args = append(args, "--model", m)
		}
		args = append(args, "--")
		return "devin", args, true, true
	default:
		return "", nil, false, false
	}
}
