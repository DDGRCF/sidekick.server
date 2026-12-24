#!/usr/bin/env bash
# 从 make docker-prepare 输出收集测试文件。只重新标记临时副本，保留宿主 SELinux 标签。
set -euo pipefail
cd "$(dirname "$0")/.."
stage=$(mktemp -d /tmp/oms-tests.XXXXXXXX)
trap 'rm -r -- "$stage"' EXIT
mkdir -p "$stage/target/debug"
cp -r fixtures proto tests "$stage/"
mkdir -p "$stage/crates/hindsight/assets"
cp -r crates/hindsight/assets/bge-small-en-v1.5-5c38ec7c "$stage/crates/hindsight/assets/"
cp target/debug/sidekick-{bridge,relay} "$stage/target/debug/"
jq -r 'select(.executable != null and .profile.test == true) | .executable' \
    target/docker-tests.jsonl > "$stage/suites"
test -s "$stage/suites"
# /tmp 可能是有用户配额的 tmpfs。每批只暂存至多 64 MiB 测试程序，
# 串行启动隔离容器，保持每个测试的原始路径和工作目录。
run_batch() {
    local exe
    docker run --rm --read-only --network none --cap-drop ALL --security-opt no-new-privileges \
        --cpus=1 --memory=768m --memory-swap=768m --pids-limit=96 --user "$(id -u):$(id -g)" \
        --tmpfs /tmp:rw,nosuid,nodev,size=192m -e HOME=/tmp/oms-home -e TERM=xterm-256color \
        -e RUST_TEST_THREADS=1 -v "$stage:$PWD:ro,Z" -w "$PWD" \
        "${OMS_TEST_IMAGE:-oms-rust-tests:43}" /bin/sh -ec '
            mkdir -p "$HOME"
            failed=0
            while read -r path; do
                echo "test-suite ${path##*/}"
                timeout 90 "$path" --test-threads=1 </dev/null || failed=1
            done < manifest
            exit "$failed"'

    while IFS= read -r exe; do
        rm -- "$stage/${exe#"$PWD/"}"
    done < "$stage/manifest"
    : > "$stage/manifest"
}

bytes=0
while IFS= read -r exe; do
    [[ "$exe" == "$PWD"/target/debug/* && -x "$exe" ]]
    size=$(stat -c %s "$exe")
    if (( bytes > 0 && bytes + size > 64 * 1024 * 1024 )); then
        run_batch
        bytes=0
    fi
    cp --reflink=auto --parents "${exe#"$PWD/"}" "$stage/"
    printf '%s\n' "$exe" >> "$stage/manifest"
    bytes=$((bytes + size))
done < "$stage/suites"
run_batch
