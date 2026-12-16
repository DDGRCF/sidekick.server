#!/bin/sh
set -eu
resume=false
for arg do
    if [ "$arg" = --session ]; then resume=true; break; fi
done
# 先禁用默认工具，仅 RPC 会话由受信扩展在安装路径检查后开启文件工具。
if [ "${1:-}" = --mode ] && [ "${2:-}" = rpc ]; then
    set -- --no-builtin-tools --extension /pi/bin/pi-workspace.mjs --append-system-prompt "Use the provided file tools inside /workspace. For file creation call write, then verify with read. Never print DSML or simulate a tool result." "$@"
else
    set -- --no-tools "$@"
fi
if [ "$resume" = false ]; then
    set -- --provider commandcode --model "$(cat /pi/bin/model)" "$@"
fi
exec /pi/node /pi/app/dist/bundle/cli.js --no-extensions --no-mcp --no-skills --no-context-files --no-prompt-templates --session-dir /lab/home/.pi/agent/sessions "$@"
