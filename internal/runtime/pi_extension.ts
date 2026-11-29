function extractBtwContentLines(content: unknown): string[] {
  if (typeof content === "string") {
    const trimmed = content.trim();
    return trimmed ? [trimmed] : [];
  }
  if (!Array.isArray(content)) return [];
  const lines: string[] = [];
  for (const part of content) {
    if (!part || typeof part !== "object") continue;
    const block: any = part;
    if (block.type === "text" && typeof block.text === "string" && block.text.trim()) {
      lines.push(block.text.trim());
    } else if (block.type === "toolCall" && typeof block.name === "string") {
      try {
        lines.push(`Tool call: ${block.name}(${JSON.stringify(block.arguments ?? {})})`);
      } catch {
        lines.push(`Tool call: ${block.name}(...)`);
      }
    } else if (block.type === "toolResult" && typeof block.name === "string") {
      try {
        lines.push(`Tool result from ${block.name}: ${JSON.stringify(block.result ?? "")}`);
      } catch {
        lines.push(`Tool result from ${block.name}`);
      }
    }
  }
  return lines;
}

function buildBtwContext(entries: any[]): string {
  if (!Array.isArray(entries) || entries.length === 0) return "";
  const sections: string[] = [];
  for (const entry of entries) {
    if (!entry || entry.type !== "message" || !entry.message?.role) continue;
    const role = entry.message.role;
    if (role !== "user" && role !== "assistant") continue;
    const lines = extractBtwContentLines(entry.message.content);
    if (lines.length === 0) continue;
    const label = role === "user" ? "User" : "Assistant";
    sections.push(`${label}: ${lines.join("\n")}`);
  }
  const joined = sections.join("\n\n");
  const MAX_CHARS = 40_000;
  if (joined.length <= MAX_CHARS) return joined;
  return `[Earlier context omitted; showing the last ${MAX_CHARS} characters.]\n${joined.slice(-MAX_CHARS)}`;
}

export default function (pi: any) {
  let runtimeMode = process.env.SIDEKICK_RUNTIME_MODE || "full-access";
  const READ_ONLY_TOOLS = new Set(["read", "grep", "find", "ls", "tool_search"]);

  function summarizeInput(input: any): string {
    if (!input || typeof input !== "object") return String(input ?? "");
    if (typeof input.command === "string") return input.command;
    if (typeof input.cmd === "string") return input.cmd;
    if (typeof input.path === "string") return input.path;
    if (typeof input.file_path === "string") return input.file_path;
    try {
      const s = JSON.stringify(input, null, 2);
      return s.length > 600 ? s.slice(0, 600) + "..." : s;
    } catch {
      return "";
    }
  }

  pi.registerCommand("sidekick-mode", {
    description: "Update sidekick runtime approval mode",
    handler: async (args: string) => {
      const next = (args || "").trim();
      if (next) runtimeMode = next;
    },
  });

  pi.registerCommand("sidekick-btw", {
    description: "Answer an out-of-band /btw side question in RPC mode",
    handler: async (args: string, ctx: any) => {
      const question = String(args ?? "").trim();
      if (!question) {
        ctx?.ui?.notify?.("__sidekick_btw_err__:用法：/btw <问题>", "info");
        return;
      }
      const model = ctx?.model;
      const streamSimple = ctx?.modelRegistry?.streamSimple;
      if (!model || typeof streamSimple !== "function") {
        ctx?.ui?.notify?.("__sidekick_btw_err__:当前 Pi 会话暂未就绪或不支持离线模型查询。", "error");
        return;
      }
      try {
        const entries = ctx?.sessionManager?.getBranch?.() ?? [];
        const history = buildBtwContext(entries);
        const promptText = history
          ? `Session context:\n${history}\n\nSide question:\n${question}`
          : question;
        const res = await streamSimple.call(
          ctx.modelRegistry,
          model,
          {
            systemPrompt:
              "You are answering an out-of-band /btw side question about the ongoing coding session. Do not invoke tools. Answer concisely and directly in the user's language.",
            messages: [
              {
                role: "user",
                content: [{ type: "text", text: promptText }],
                timestamp: Date.now(),
              },
            ],
          },
          {},
        ).result();
        if (res?.stopReason === "error" || res?.errorMessage) {
          ctx?.ui?.notify?.(
            `__sidekick_btw_err__:${String(res?.errorMessage || "旁白模型调用失败")}`,
            "error",
          );
          return;
        }
        const parts = Array.isArray(res?.content) ? res.content : [];
        const answer = parts
          .filter((p: any) => p?.type === "text" && typeof p.text === "string")
          .map((p: any) => p.text)
          .join("")
          .trim();
        ctx?.ui?.notify?.(
          `__sidekick_btw__:${JSON.stringify({ question, answer: answer || "（无回答内容）" })}`,
          "info",
        );
      } catch (err: any) {
        ctx?.ui?.notify?.(
          `__sidekick_btw_err__:${String(err?.message || err || "旁白查询异常")}`,
          "error",
        );
      }
    },
  });

  pi.on("tool_call", async (event: any, ctx: any) => {
    const name = String(event?.toolName || "").toLowerCase();
    if (runtimeMode === "full-access") return undefined;
    if (READ_ONLY_TOOLS.has(name)) return undefined;
    if (runtimeMode === "auto-accept-edits" && (name === "edit" || name === "write")) {
      return undefined;
    }
    if (!ctx?.ui?.confirm) return undefined;
    const summary = summarizeInput(event?.input);
    const ok = await ctx.ui.confirm(`允许执行 ${event?.toolName || name}？`, summary || "请确认是否允许此操作");
    if (!ok) {
      return { block: true, reason: "Denied by remote user" };
    }
    return undefined;
  });
}
