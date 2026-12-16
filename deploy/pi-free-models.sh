#!/usr/bin/env bash
# 只对独立的 Pi 实验目录执行。以已有的 Command Code 配置为凭据来源。
set -euo pipefail
umask 077
source_file=${1:?需要 Pi models.json 路径}
target=${2:?需要实验目录下的目标 models.json 路径}
[[ -f "$source_file" && ! "$source_file" -ef "$target" ]]
work=$(mktemp -d /tmp/oms-free.XXXXXXXX)
output=$(mktemp -- "${target}.XXXXXXXX")
trap 'rm -f -- "$work/catalog" "$output"; rmdir "$work"' EXIT
curl --fail --silent --show-error --max-time 15 --max-filesize 2097152 \
    https://api.commandcode.ai/provider/v1/models >"$work/catalog"
jq -e --slurpfile catalog "$work/catalog" '
  .providers.commandcode as $p |
  if $p.baseUrl != "https://api.commandcode.ai/provider/v1" or
     $p.api != "openai-completions" or ($p.apiKey | type != "string" or length == 0)
  then error("需要 Command Code 的 OpenAI 兼容配置") else . end |
  ($p.models | INDEX(.id)) as $known |
  [$catalog[0].data[] |
    select(.id | test("^[A-Za-z0-9_./-]+:free$")) |
    select(.supported_endpoints | index("/chat/completions")) |
    . as $m |
    ($known[.id] // {id, name: (.name + " Free (Command Code)"), maxTokens: 4096, reasoning: false}) |
    .contextWindow = $m.context_length |
    if (.contextWindow | type != "number" or . <= 0) then error("上下文长度缺失") else . end
  ] as $free |
  if ($free | length) == 0 or ($free | unique_by(.id) | length) != ($free | length)
  then error("免费目录为空或重复") else
    {providers: {commandcode: ($p | .models = $free)}}
  end' "$source_file" >"$output"
mv -fT -- "$output" "$target"
jq -r '.providers.commandcode.models[].id' "$target"
