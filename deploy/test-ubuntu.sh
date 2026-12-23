#!/usr/bin/env bash
# 用 make lab-build 的无投屏产物检查基础 Ubuntu 镜像，不连接宿主会话。
set -euo pipefail
cd "$(dirname "$0")/.."
stage=$(mktemp -d /tmp/docklet-ubuntu.XXXXXXXX)
trap 'rm -r -- "$stage"' EXIT
cp target/debug/sidekick-bridge "$stage/"
for image in ubuntu:22.04 ubuntu:24.04; do
    echo "验证 $image"
    docker run --rm -i --pull=never --network none --read-only --cap-drop ALL \
        --security-opt no-new-privileges --user "$(id -u):$(id -g)" \
        --cpus=1 --memory=384m --memory-swap=384m --pids-limit=64 \
        --tmpfs /tmp:rw,nosuid,nodev,size=32m -w /tmp -e HOME=/tmp \
        -v "$stage:/bin-test:ro,Z" "$image" timeout 20 bash -seu <<'SH'
export PATH=/bin-test:$PATH
: >bridge.toml
sidekick-bridge serve --config /tmp/bridge.toml --socket /tmp/bridge.sock &
bridge=$!
for i in {1..100}; do
    if [[ -S /tmp/bridge.sock ]]; then break; fi
    kill -0 "$bridge"
    sleep 0.05
done
sidekick-bridge status --socket /tmp/bridge.sock >/dev/null
sidekick-bridge ctl sessions --socket /tmp/bridge.sock >/dev/null
sidekick-bridge stop --socket /tmp/bridge.sock >/dev/null
wait "$bridge"
SH
done
