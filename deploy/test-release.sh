#!/usr/bin/env bash
# 用独立网络和临时文件系统验证两个发布文件，不挂载工作站配置。
set -euo pipefail
cd "$(dirname "$0")/.."
stage=$(mktemp -d /tmp/oms-release.XXXXXXXX)
trap 'rm -r -- "$stage"' EXIT
cp target/release/sidekick-{bridge,relay} "$stage/"
(cd "$stage" && sha256sum sidekick-*)
docker run --rm -i --network none --read-only --cap-drop ALL --security-opt no-new-privileges \
    --user "$(id -u):$(id -g)" --cpus=1 --memory=384m --memory-swap=384m --pids-limit=64 \
    --tmpfs /tmp:rw,nosuid,nodev,size=32m -w /tmp -e HOME=/tmp \
    -v "$stage:/release:ro,Z" "${OMS_TEST_IMAGE:-oms-rust-tests:43}" timeout 25 bash -seu <<'SH'
export PATH=/release:$PATH
sidekick-bridge --version
sidekick-relay --version
printf '%s\n' 'listen = "127.0.0.1:18080"' 'public_url = "http://127.0.0.1:18080"' >relay.toml
: >bridge.toml
sidekick-relay --config /tmp/relay.toml &
relay=$!
sidekick-bridge serve --config /tmp/bridge.toml --socket /tmp/bridge.sock &
bridge=$!
for i in {1..100}; do
    if [[ -S /tmp/bridge.sock ]] && (echo >/dev/tcp/127.0.0.1/18080) 2>/dev/null; then break; fi
    sleep 0.05
done
sidekick-bridge status --socket /tmp/bridge.sock >/dev/null
exec 3<>/dev/tcp/127.0.0.1/18080
printf 'GET /missing-smoke-test HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n' >&3
read -r -t 3 response <&3
[[ "$response" == HTTP/1.*" 404 "* ]]
exec 3>&-
sidekick-bridge stop --socket /tmp/bridge.sock >/dev/null
wait "$bridge"
kill -TERM "$relay"
wait "$relay"
echo 'Release smoke OK'
SH
