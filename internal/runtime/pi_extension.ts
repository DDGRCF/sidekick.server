export default function (pi: any) {
  let runtimeMode = process.env.SIDEKICK_RUNTIME_MODE || "approval-required";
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
