#!/bin/sh
# 仅模拟原生新建握手，记录请求类型以确认没有提交用户消息。
set -eu
[ "$1" = app-server ]
while IFS= read -r line; do
    case "$line" in
        *'"method":"initialize"'*) result='{}' ;;
        *'"method":"thread/start"'*) echo thread >> "$HOME/requests"; result='{"thread":{"id":"test-'$$'"}}' ;;
        *'"method":"turn/start"'*) echo turn >> "$HOME/requests"; exit 1 ;;
        *) continue ;;
    esac
    id=${line#*'"id":'}
    printf '{"id":%s,"result":%s}\n' "${id%%,*}" "$result"
done
