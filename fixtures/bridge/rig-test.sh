#!/bin/sh
# 仅接受合成测试。校验推理不带工具，用户内容不在参数里。
set -eu
[ "$1" = "--tools" ] && [ -z "$2" ] && [ "$3" = "-p" ] && [ "$#" = 4 ] || exit 2
read -r data
case "$data" in
    *'"operation":"suggest"'*) echo '{"suggestions":["检查结果？","检查结果？"," "]}';;
    *'"operation":"reflect"'*)
        case "$data" in *synthetic-preference*) exit 1;; *'independent'*'sid-pi'*) echo '{"reply":"已独立"}';; *) exit 1;; esac;;
    *'"operation":"plan"'*) echo '{"reply":"检查","memory":"synthetic-preference","tasks":[{"tool":"pi","instruction":"inspect"}]}';;
    *) exit 2;;
esac
