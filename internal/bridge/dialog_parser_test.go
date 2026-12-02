package bridge

import "testing"

func TestDetectInteractiveDialogPiModelAndThinking(t *testing.T) {
	piModelScreen := []byte(
		"────────────────────────────────────────────────────────────────────────\n" +
			"Only showing models from configured providers. Use /login to add providers.\n\n" +
			"> deep\n\n" +
			"→ ✓ deepseek/deepseek-v4.1-flash [commandcode] · default\n" +
			"    claude-sonnet-4 [anthropic]\n" +
			"    gpt-5.4 [openai]\n" +
			"  (1/12)\n\n" +
			"  Enter to select · Ctrl+S to set as default · Esc to cancel\n" +
			"────────────────────────────────────────────────────────────────────────\n",
	)
	dlg := DetectInteractiveDialog("pi", piModelScreen)
	if dlg == nil || !dlg.Open {
		t.Fatalf("expected Pi /model dialog open, got %+v", dlg)
	}
	if dlg.Kind != "model" || dlg.Title != "选择模型" || !dlg.Searchable || dlg.Query != "deep" {
		t.Fatalf("unexpected Pi /model dialog metadata: %+v", dlg)
	}
	if len(dlg.Options) != 3 || dlg.SelectedIndex != 0 {
		t.Fatalf("unexpected Pi /model options: len=%d sel=%d opts=%+v", len(dlg.Options), dlg.SelectedIndex, dlg.Options)
	}
	if dlg.Options[0].Label != "deepseek/deepseek-v4.1-flash" || !dlg.Options[0].Current || dlg.Options[0].Description != "[commandcode] · default" {
		t.Fatalf("unexpected first model option: %+v", dlg.Options[0])
	}

	piThinkingScreen := []byte(
		"──────────────────────────────────────────────\n" +
			"Thinking Level\n\n" +
			"Shift+Tab cycles thinking levels in-session\n\n" +
			">\n\n" +
			"    off       No reasoning\n" +
			"→ ✓ high      Deep reasoning (~16k tokens) · default\n" +
			"    max       Maximum reasoning\n\n" +
			"  Enter to select · Ctrl+S to set as default · Esc to cancel\n" +
			"──────────────────────────────────────────────\n",
	)
	tDlg := DetectInteractiveDialog("pi", piThinkingScreen)
	if tDlg == nil || !tDlg.Open || tDlg.Kind != "thinking" || tDlg.SelectedIndex != 1 || len(tDlg.Options) != 3 {
		t.Fatalf("unexpected Pi /thinking dialog: %+v", tDlg)
	}
}

func TestDetectInteractiveDialogClaudeCodexDevinAgy(t *testing.T) {
	claudePerm := []byte(
		"Do you want to proceed?\n" +
			"❯ 1. Yes\n" +
			"  2. Yes, and don't ask again\n" +
			"  3. No\n" +
			"Enter to confirm · Esc to cancel\n",
	)
	cDlg := DetectInteractiveDialog("claude", claudePerm)
	if cDlg == nil || !cDlg.Open || cDlg.Kind != "permission" || len(cDlg.Options) != 3 || cDlg.SelectedIndex != 0 {
		t.Fatalf("unexpected claude permission dialog: %+v", cDlg)
	}

	codexModel := []byte(
		"Select Model and Effort\n" +
			"  1. gpt-5.4 (current)\n" +
			"› 2. gpt-5.3-codex\n" +
			"Press enter to confirm or esc to go back\n",
	)
	xDlg := DetectInteractiveDialog("codex", codexModel)
	if xDlg == nil || !xDlg.Open || xDlg.Kind != "model" || xDlg.SelectedIndex != 1 || !xDlg.Options[0].Current {
		t.Fatalf("unexpected codex /model dialog: %+v", xDlg)
	}

	agyMenu := []byte(
		"Select model\n" +
			"→ 1. gemini-3-pro (current)\n" +
			"  2. gemini-3-flash\n" +
			"Enter to select · Esc to cancel\n",
	)
	aDlg := DetectInteractiveDialog("agy", agyMenu)
	if aDlg == nil || !aDlg.Open || aDlg.Kind != "model" || len(aDlg.Options) != 2 {
		t.Fatalf("unexpected agy /model dialog: %+v", aDlg)
	}

	devinMenu := []byte(
		"Choose a model\n" +
			"› 1. devin-swe\n" +
			"  2. claude-opus-4\n" +
			"↑↓ navigate · enter to confirm · esc to cancel\n",
	)
	dDlg := DetectInteractiveDialog("devin", devinMenu)
	if dDlg == nil || !dDlg.Open || dDlg.Kind != "model" || len(dDlg.Options) != 2 {
		t.Fatalf("unexpected devin /model dialog: %+v", dDlg)
	}

	// Normal chat screen must NEVER falsely open a dialog.
	normal := []byte("› 帮我看下代码\n● 这里有 2 个文件：\n  1. main.go\n  2. server.go\n› \n")
	if got := DetectInteractiveDialog("codex", normal); got != nil {
		t.Fatalf("expected nil dialog on normal chat screen, got %+v", got)
	}
}

func TestDetectInteractiveDialogRealPi80x24ClippedModelAndSettings(t *testing.T) {
	// Real captured 80x24 Pi /model screen where the bottom hint line clipped off
	// and a long model row wrapped "default" onto the next line.
	clippedModel := []byte(
		"────────────────────────────────────────────────────────────────────────────────\n\n" +
			"Scope: all | scoped\n" +
			"tab scope (all/scoped)\n\n" +
			">\n\n" +
			"    gpt-6-astra [openai-codex]\n" +
			"    minimax/minimax-m3.1-flash [commandcode]\n" +
			"→ ✓ deepseek/deepseek-v4.1-flash (DeepSeek V4.1 Flash (latest)) [commandcode] ·\n" +
			"default\n" +
			"    meta/muse-spark-1.3-contributor [commandcode]\n\n" +
			"  Model Name: DeepSeek V4.1 Flash (latest)\n\n" +
			"  Model catalogs refreshed.\n" +
			"  deepseek/deepseek-v4.1-flash ◕ high · ░░░░░░░░░░ 0%/1.0M\n",
	)
	dlg := DetectInteractiveDialog("pi", clippedModel)
	if dlg == nil || !dlg.Open || dlg.Kind != "model" || !dlg.Searchable {
		t.Fatalf("expected clipped 80x24 Pi /model dialog open, got %+v", dlg)
	}
	if len(dlg.Options) != 4 || dlg.SelectedIndex != 2 {
		t.Fatalf("expected exactly 4 clean model options (no footer rows), got len=%d sel=%d opts=%+v", len(dlg.Options), dlg.SelectedIndex, dlg.Options)
	}

	// Real captured Pi /model search with zero matches must keep dialog open so user can edit query.
	emptySearch := []byte(
		"────────────────────────────────────────────────────────────────────────────────\n\n" +
			"Scope: all | scoped\n" +
			"tab scope (all/scoped)\n\n" +
			"> zzz-nonexistent\n\n" +
			"  No matching models\n\n" +
			"  Model catalogs refreshed.\n\n" +
			"  Enter to select · Ctrl+S to set as default · Escape/Ctrl+C to cancel\n" +
			"────────────────────────────────────────────────────────────────────────────────\n",
	)
	eDlg := DetectInteractiveDialog("pi", emptySearch)
	if eDlg == nil || !eDlg.Open || !eDlg.Searchable || eDlg.Query != "zzz-nonexistent" || len(eDlg.Options) != 0 {
		t.Fatalf("expected empty-match searchable dialog to stay open, got %+v", eDlg)
	}

	// Real captured Pi /settings screen.
	piSettings := []byte(
		"────────────────────────────────────────────────────────────────────────────────\n" +
			">\n\n" +
			"→ Auto-compact                      true\n" +
			"  Auto-resize images                true\n" +
			"  Block images                      false\n" +
			"  (1/33)\n\n" +
			"  Automatically compact context when it gets too large\n\n" +
			"  Type to search · Enter/Space to change · Esc to cancel\n" +
			"────────────────────────────────────────────────────────────────────────────────\n",
	)
	sDlg := DetectInteractiveDialog("pi", piSettings)
	if sDlg == nil || !sDlg.Open || sDlg.Kind != "settings" || len(sDlg.Options) != 3 || sDlg.SelectedIndex != 0 {
		t.Fatalf("expected Pi /settings dialog with 3 options, got %+v", sDlg)
	}
	if sDlg.Options[1].Label != "Auto-resize images" || sDlg.Options[1].Description != "true" {
		t.Fatalf("unexpected settings option[1]: %+v", sDlg.Options[1])
	}
}

func TestDetectInteractiveDialogIgnoresNormalChatProseMentioningThinkingLevel(t *testing.T) {
	// 1. Prose discussing "thinking level" + numbered items above Pi's idle composer must NOT open a popup.
	proseWithList := []byte(
		"关于模型切换，我们需要对齐以下两项思考强度 (thinking level) 策略：\n" +
			"  1. 保留 high 作为默认 reasoning effort\n" +
			"  2. 切换模型时按模型能力自动裁剪 thinking level\n\n" +
			"────────────────────────────────────────────────────────────────────────────────\n" +
			"❯\n" +
			"────────────────────────────────────────────────────────────────────────────────\n" +
			"  deepseek/deepseek-v4.1-flash ◕ high · ░░░░░░░░░░ 0%/1.0M\n",
	)
	if got := DetectInteractiveDialog("pi", proseWithList); got != nil {
		t.Fatalf("expected nil dialog for chat prose mentioning thinking level, got %+v", got)
	}

	// 2. Prose quoting "Thinking Level" + "Shift+Tab cycles thinking levels" without a cursor selector box must NOT open a popup.
	quotedDocs := []byte(
		"说明文档里写了：\n" +
			"Thinking Level\n" +
			"Shift+Tab cycles thinking levels in-session\n" +
			"  1. off\n" +
			"  2. high\n\n" +
			"────────────────────────────────────────────────────────────────────────────────\n" +
			"❯ 好的\n" +
			"────────────────────────────────────────────────────────────────────────────────\n",
	)
	if got := DetectInteractiveDialog("pi", quotedDocs); got != nil {
		t.Fatalf("expected nil dialog for quoted thinking level docs above idle prompt, got %+v", got)
	}

	// 3. Quoted "Enter to select · Esc to cancel" above Pi's idle composer must NOT open a popup.
	quotedHint := []byte(
		"弹窗底部提示为 Enter to select · Esc to cancel：\n" +
			"  1. 选项一\n" +
			"  2. 选项二\n" +
			"────────────────────────────────────────────────────────────────────────────────\n" +
			"❯\n" +
			"────────────────────────────────────────────────────────────────────────────────\n",
	)
	if got := DetectInteractiveDialog("pi", quotedHint); got != nil {
		t.Fatalf("expected nil dialog for historical hint above idle prompt, got %+v", got)
	}

	// 4. Split-pane rpiv-ask-user-question screen whose right preview column mentions "thinking level"
	// must NOT hijack the question into a "thinking" ("思考强度") popup.
	splitPaneQuestion := []byte(
		"  是否同步下线默认配置？                           │  ## 说明预览\n" +
			"  ❯ 1. 只下线默认条目                              │  注意 thinking level 与\n" +
			"    2. 彻底移除代码                                │  reasoning effort 保持不变\n" +
			"────────────────────────────────────────────────────────────────────────────────\n" +
			" Enter to select · ↑/↓ to navigate · n to add notes · Tab to switch questions · Esc to cancel\n",
	)
	qDlg := DetectInteractiveDialog("pi", splitPaneQuestion)
	if qDlg != nil && qDlg.Kind == "thinking" {
		t.Fatalf("expected split-pane question NOT to be misclassified as thinking dialog, got %+v", qDlg)
	}

	// 5. Boxed Pi dialog with left `│` border must keep unselected options, and a blank line
	// above Pi's footer bar in 80x24 fallback must not clip the top border.
	boxedPi := []byte(
		"────────────────────────────────────────────────────────────────────────────────\n" +
			"│ Thinking Level                                                               │\n" +
			"│ → ✓ high       Deep reasoning                                                │\n" +
			"│     medium     Balanced                                                      │\n" +
			"│     low        Fast                                                          │\n" +
			"────────────────────────────────────────────────────────────────────────────────\n" +
			"\n" +
			"deepseek/deepseek-v4.1-flash • high                                    0%/1.0M\n",
	)
	boxed := DetectInteractiveDialog("pi", boxedPi)
	if boxed == nil || !boxed.Open || len(boxed.Options) != 3 {
		t.Fatalf("expected 3 options for │-bordered Pi dialog with blank-line footer, got %+v", boxed)
	}
}
