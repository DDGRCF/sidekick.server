// 仅写入进程与会话元数据。终端重绘、窗口变化和输入回显不会改变执行状态。
import { existsSync, renameSync, rmSync, writeFileSync } from "node:fs";

export default function terminalStatus(pi) {
    const path = process.env.SIDEKICK_PI_STATUS;
    if (!path) return;
    let running = false;
    let compacting = false;
    let revision = 0;
    function publish(ctx) {
        const file = ctx.sessionManager.getSessionFile();
        const status = {
            pid: process.pid,
            revision: ++revision,
            busy: running || compacting,
            id: ctx.sessionManager.getSessionId(),
            saved: Boolean(file && existsSync(file)),
        };
        const tmp = path + "." + process.pid;
        writeFileSync(tmp, JSON.stringify(status), { mode: 0o600, flag: "wx" });
        renameSync(tmp, path);
    }
    pi.on("session_start", (_, ctx) => publish(ctx));
    pi.on("before_agent_start", (_, ctx) => { running = true; publish(ctx); });
    pi.on("agent_start", (_, ctx) => { running = true; publish(ctx); });
    pi.on("agent_settled", (_, ctx) => { running = false; publish(ctx); });
    pi.on("session_before_compact", (_, ctx) => { compacting = true; publish(ctx); });
    for (const name of ["session_compact", "session_compact_failed"]) {
        pi.on(name, (_, ctx) => { compacting = false; publish(ctx); });
    }
    pi.on("session_shutdown", () => { rmSync(path, { force: true }); });
}
