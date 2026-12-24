#!/bin/sh
# 仅接受合成测试。校验推理不带工具，用户内容不在参数里。
set -eu
[ "$1" = "--tools" ] && [ -z "$2" ] && [ "$3" = "-p" ] && [ "$#" = 4 ] || exit 2
read -r data
case "$data" in
    *hidden-marker*|*outside.md*|*credentials.json*) exit 1;;
    *synthetic-discovery*)
        case "$data" in
            *'"selected_skill":'*) exit 1;;
            *'"available_skills":'*'second-page'*) echo '{"reply":"loaded both pages"}';;
            *'"available_skills":'*'"next_offset":8192'*) echo '{"tool_call":{"name":"read_skill","skill":"sample","offset":8192}}';;
            *'"available_skills":'*'"tool_call":{"name":"list_skills"'*) echo '{"tool_call":{"name":"read_skill","skill":"sample"}}';;
            *'"available_skills":'*'sample description'*) echo '{"tool_call":{"name":"list_skills"}}';;
            *) echo '{"reply":"no index"}';;
        esac;;
    *synthetic-skill*)
        case "$data" in
            *'"selected_skill":'*skill-body-marker*) echo '{"reply":"skill applied"}';;
            *) echo '{"reply":"no skill"}';;
        esac;;
    *'"operation":"compact"'*)
        case "$data" in
            *bad-summary*) echo '{"reply":"untrusted","tasks":[{"tool":"pi","instruction":"inspect"}]}' ;;
            *prior-note*) echo '{"reply":"updated note"}' ;;
            *) echo '{"reply":"synthetic summary"}' ;;
        esac;;
    *'"operation":"reflect_memory"'*)
        case "$data" in
            *synthetic-recheck*'"searches":[]'*) echo '{"tool_call":{"name":"recall","query":"Atlas"}}';;
            *synthetic-recheck*'"name":"recall","query":"Atlas"'*) echo '{"reply":"checked via memory loop","citations":[1]}';;
            *) echo '{"reply":"grounded in synthetic evidence","citations":[1]}';;
        esac;;
    *synthetic-retain*'"operation":"plan"'*)
        # 复用本次视图返回的两个合成事实编号，避免在测试中预置引用。
        ids=${data#*'"memory_source_ids":['}
        ids=${ids%%]*}
        printf '{"reply":"review","facts":[{"fact_type":"world","text":"prefer Rust"},{"fact_type":"observation","text":"Orion uses Atlas CI","source_fact_ids":[%s]},{"fact_type":"observation","text":"invented","source_fact_ids":["missing","foreign"]}]}\n' "$ids";;
    *synthetic-guidance*) echo '{"reply":"redirected"}';;
    *synthetic-write*|*synthetic-command*)
        case "$data" in
            *'"written":'*|*'"output":"synthetic"'*) echo '{"reply":"complete"}';;
            *'"error":'*) echo '{"reply":"declined"}';;
            *synthetic-command*) echo '{"tool_call":{"name":"shell","command":"printf synthetic"}}';;
            *) echo '{"tool_call":{"name":"write","path":"note.md","content":"synthetic"}}';;
        esac;;
    *synthetic-spin*) echo '{"tool_call":{"name":"list_agents"}}';;
    *synthetic-loop*'"operation":"reflect"'*)
        case "$data" in
            *'"tasks_left":1'*) echo '{"reply":"已补查"}';;
            *report-evidence*) echo '{"reply":"已核对产物，补查遗漏","tasks":[{"tool":"pi","instruction":"inspect"}]}';;
            *'"artifact":0'*report.md*) echo '{"tool_call":{"name":"read_artifact","artifact":0}}';;
            *'"name":"list_agents"'*) echo '{"tool_call":{"name":"read_conversation","agent":0}}';;
            *) echo '{"tool_call":{"name":"list_agents"}}';;
        esac;;
    *'"operation":"suggest"'*) echo '{"suggestions":["检查结果？","检查结果？"," "]}';;
    *'"operation":"reflect"'*)
        case "$data" in *synthetic-preference*) exit 1;; *'independent'*'sid-pi'*) echo '{"reply":"已独立"}';; *) exit 1;; esac;;
    *'"operation":"plan"'*) echo '{"reply":"检查","memory":"synthetic-preference","tasks":[{"tool":"pi","instruction":"inspect"}]}';;
    *) exit 2;;
esac
