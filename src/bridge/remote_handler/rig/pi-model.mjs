// Pi 只提供模型传输和本机认证。禁止创建 AgentSession、载入工作区插件或执行工具。
import { readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";

async function complete() {
  const { systemPrompt, input, tools, history } = JSON.parse(readFileSync(0, "utf8"));
  const { ModelRuntime } = await import(pathToFileURL(process.argv[1]));
  const selection = process.env.DOCKLET_RIG_PI_MODEL;
  const separator = selection.indexOf("/");
  if (separator <= 0 || separator === selection.length - 1) throw Error();
  const runtime = await ModelRuntime.create({ allowModelNetwork: false });
  try {
    const model = runtime.getModel(selection.slice(0, separator), selection.slice(separator + 1));
    if (!model) throw Error();
    const timestamp = Date.now();
    const messages = [{ role: "user", content: typeof input === "string" ? input : JSON.stringify(input), timestamp }];
    // 这些是 Bridge 回放的历史记录。Pi 的 AssistantMessage 要求包含 usage。
    const counts = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 };
    const usage = { ...counts, totalTokens: 0, cost: { ...counts, total: 0 } };
    for (const batch of history) {
      messages.push({
        role: "assistant", usage, api: model.api, provider: model.provider, model: model.id,
        content: batch.map(({ id, name, args }) => ({ type: "toolCall", id, name, arguments: args })),
        stopReason: "toolUse", timestamp,
      }, ...batch.map(({ id, name, result, error }) => ({
        role: "toolResult", toolCallId: id, toolName: name, isError: error,
        content: [{ type: "text", text: JSON.stringify(result) }], timestamp,
      })));
    }
    const answer = await runtime.completeSimple(model, { systemPrompt, messages, tools }, { maxRetries: 0 });
    if (!["stop", "toolUse", "length"].includes(answer.stopReason)) throw Error();
    const calls = answer.content.filter(c => c.type === "toolCall");
    if (calls.length === 0 && answer.stopReason === "stop") {
      return { text: answer.content.filter(c => c.type === "text").map(c => c.text).join("") };
    }
    if (!calls.length) throw Error();
    // Pi v1.10.0 的截断消息整批失败。保留每个调用的标识，丢弃不完整参数。
    const truncated = answer.stopReason === "length";
    return {
      truncated,
      calls: calls.map(c => ({
        id: c.id, name: c.name,
        arguments: truncated || c.argumentsError != null ? null : c.arguments,
      })),
    };
  } finally {
    await runtime.settleCredentialWrites();
  }
}

try {
  const output = JSON.stringify(await complete());
  if (Buffer.byteLength(output) > 65536) throw Error();
  process.stdout.write(output);
} catch {
  // 认证、网络及服务商异常可能含敏感字段。
  process.exitCode = 1;
}
