//! OMP 额度窗口。
use super::*;
/// OMP 的 Provider 显示名。
pub fn omp_provider_label(provider: &str) -> String {
    match provider.trim().to_ascii_lowercase().as_str() {
        "openai-codex" | "codex" => "Codex",
        "openai" => "OpenAI",
        "anthropic" | "claude" => "Claude",
        "google" | "google-gemini" | "google-gemini-cli" | "gemini" => "Gemini",
        "github-copilot" | "copilot" => "Copilot",
        _ => provider.trim(),
    }
    .to_owned()
}

/// 模型额度只认精确的供应商编号。空模型用于无会话的工具选择页。
pub fn parse_omp_usage_json(
    raw: &[u8],
    active_model: &str,
    updated_unix_ms: i64,
) -> Option<QuotaInfo> {
    let mut index = omp_index(raw, updated_unix_ms)?;
    if active_model.is_empty() {
        return index.remove("");
    }
    let (provider, model) = active_model.split_once('/')?;
    if provider.is_empty() || model.is_empty() {
        return None;
    }
    index.remove(&provider.to_ascii_lowercase())
}

/// 一次解析所有报告。空键只给选择页使用，多个账户同名时不猜测当前账户。
pub(crate) fn omp_index(
    raw: &[u8],
    updated_unix_ms: i64,
) -> Option<std::collections::BTreeMap<String, QuotaInfo>> {
    let parsed: Value = serde_json::from_slice(raw).ok()?;
    let reports = parsed.get("reports")?.as_array()?;
    let mut groups = std::collections::BTreeMap::new();
    // 同一供应商若还有没有用量的账号，即使收到唯一报告也不能断定它属于当前会话。
    let mut seen: std::collections::BTreeSet<_> = parsed["accountsWithoutUsage"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a["provider"].as_str())
        .map(|id| id.trim().to_ascii_lowercase())
        .collect();
    let mut latest_ts = parsed
        .get("generatedAt")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    for report in reports {
        let provider = text_of(report.get("provider"));
        if let Some(fetched) = report.get("fetchedAt").and_then(Value::as_i64)
            && fetched > latest_ts
        {
            latest_ts = fetched;
        }
        let preferred_label = omp_provider_label(&provider);
        let key = provider.trim().to_ascii_lowercase();
        if key.is_empty() || !seen.insert(key.clone()) {
            groups.remove(&key);
            continue;
        }
        let limits = report
            .get("limits")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut entries: Vec<(i64, QuotaWindow)> = Vec::new();
        for limit in limits {
            let Some(amount) = limit.get("amount").filter(|value| !value.is_null()) else {
                continue;
            };
            let used_percent = if let Some(fraction) = amount
                .get("usedFraction")
                .filter(|value| !value.is_null())
                .and_then(Value::as_f64)
            {
                round_to_percent(fraction * 100.0)
            } else if let Some(fraction) = amount
                .get("remainingFraction")
                .filter(|value| !value.is_null())
                .and_then(Value::as_f64)
            {
                round_to_percent((1.0 - fraction) * 100.0)
            } else {
                let Some(used) = amount.get("used").and_then(Value::as_f64) else {
                    continue;
                };
                let cap = amount.get("limit").and_then(Value::as_f64).unwrap_or(0.0);
                if cap > 0.0 {
                    round_to_percent(used * 100.0 / cap)
                } else {
                    round_to_percent(used)
                }
            };

            let mut duration_ms = 0;
            let mut resets_at_sec = 0;
            let mut window_minutes = 0;
            let short: String;
            if let Some(window) = limit.get("window").filter(|value| !value.is_null()) {
                duration_ms = window
                    .get("durationMs")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                if duration_ms > 0 {
                    window_minutes = (duration_ms / 60_000) as u64;
                }
                if let Some(resets) = window.get("resetsAt").and_then(Value::as_i64)
                    && resets > 0
                {
                    resets_at_sec = resets / 1000;
                }
                let window_id = text_of(window.get("id"));
                if !window_id.is_empty() && window_id.chars().count() <= 6 {
                    short = window_id;
                } else if window_minutes > 0 {
                    short =
                        format_quota_window_label(window_minutes, &text_of(window.get("label")));
                } else {
                    short = choose_non_empty(
                        &text_of(window.get("label")),
                        &text_of(limit.get("label")),
                    );
                }
            } else {
                short = text_of(limit.get("label"));
            }

            let label = format!("{preferred_label} {short}").trim().to_owned();
            let label = if label.is_empty() {
                "窗口".to_owned()
            } else {
                label
            };
            entries.push((
                duration_ms,
                QuotaWindow {
                    label,
                    used_percent,
                    window_minutes,
                    resets_at_unix_sec: resets_at_sec,
                },
            ));
        }
        entries.sort_by_key(|(duration, _)| *duration);
        let windows: Vec<QuotaWindow> = entries.into_iter().map(|(_, window)| window).collect();
        let plan = text_of(
            report
                .get("metadata")
                .and_then(|value| value.get("planType")),
        );
        if windows.is_empty() && plan.is_empty() {
            continue;
        }
        groups.insert(
            key,
            QuotaInfo {
                plan,
                windows,
                ..Default::default()
            },
        );
    }
    let updated = if updated_unix_ms > 0 {
        updated_unix_ms
    } else if latest_ts > 0 {
        latest_ts
    } else {
        unix_ms_now()
    };
    let mut picker = QuotaInfo {
        updated_unix_ms: updated,
        ..Default::default()
    };
    for quota in groups.values_mut() {
        quota.updated_unix_ms = updated;
        picker.windows.extend_from_slice(&quota.windows);
        if reports.len() == 1 {
            picker.plan.clone_from(&quota.plan);
        }
    }
    if !picker.windows.is_empty() || !picker.plan.is_empty() {
        groups.insert(String::new(), picker);
    }
    Some(groups)
}
