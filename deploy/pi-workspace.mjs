// Pi 的扩展入口。先安装路径检查，再开放工作区工具。
import { lstatSync } from "node:fs";
import { resolve } from "node:path";

import {
    createReadToolDefinition, createWriteToolDefinition,
    createEditToolDefinition, createLsToolDefinition,
} from "@earendil-works/pi-coding-agent";

const root = "/workspace";
const tools = [createReadToolDefinition, createWriteToolDefinition, createEditToolDefinition, createLsToolDefinition];
const denied = { block: true, reason: "仅允许操作 /workspace 内的普通工作文件。" };

function workspacePath(input, cwd) {
    if (typeof input !== "string" || !input || /^[~@]/.test(input)) return;
    // 与 Pi 的路径处理一致，先消除 Unicode 空格差异，再将绝对路径交给内置工具。
    const path = resolve(cwd, input.replace(/[\u00a0\u2000-\u200a\u202f\u205f\u3000]/g, " "));
    if (path !== root && !path.startsWith(root + "/")) return;
    let current = root;
    for (const part of path.slice(root.length + 1).split("/")) {
        if ([".pi", ".git", ".agents"].includes(part)) return;
        current += "/" + part;
        const stat = lstatSync(current, { throwIfNoEntry: false });
        if (stat && !stat.isDirectory() && !(stat.isFile() && stat.nlink === 1)) return;
    }
    return path;
}

export default function workspace(pi) {
    pi.on("tool_call", (event, ctx) => {
        if (!["read", "write", "edit", "ls"].includes(event.toolName)) return denied;
        try {
            const input = event.input;
            const path = workspacePath(input.path ?? (event.toolName === "ls" ? "." : ""), ctx.cwd);
            if (!path) return denied;
            input.path = path;
        } catch {
            return denied;
        }
    });
    for (const create of tools) pi.registerTool(create(root));
}
