//! OMP 额度窗口。
use super::*;
/// OMP 的 Provider 显示名。
pub fn omp_provider_label(provider: &str) -> String {
    let lowered = provider.trim().to_lowercase();
    if lowered.contains("codex") || lowered.contains("openai") {
        return "Codex".to_owned();
    }
    if lowered.contains("anthropic") || lowered.contains("claude") {
        return "Claude".to_owned();
    }
    if lowered.contains("google") || lowered.contains("gemini") {
        return "Gemini".to_owned();
    }
    if lowered.contains("copilot") {
        return "Copilot".to_owned();
    }
    if lowered.is_empty() {
        return String::new();
    }
    provider.trim().to_owned()
}

/// 解析 OMP 的 `usage --json`。
///
/// 活动模型（`provider/model` 前缀）对应的报告排前面；没有模型时只有唯一报告
/// 才敢宣称套餐名，避免把别的订阅当成当前套餐。
pub fn parse_omp_usage_json(
    raw: &[u8],
    active_model: &str,
    updated_unix_ms: i64,
) -> Option<QuotaInfo> {
    if raw.is_empty() {
        return None;
    }
    let parsed: Value = serde_json::from_slice(raw).ok()?;
    let reports = parsed
        .get("reports")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if reports.is_empty() {
        return None;
    }

    let trimmed_model = active_model.trim();
    let active_prefix = trimmed_model
        .find('/')
        .filter(|index| *index > 0)
        .map(|index| trimmed_model[..index].trim().to_lowercase())
        .unwrap_or_default();
    let active_label = omp_provider_label(&active_prefix).to_lowercase();

    struct ReportGroup {
        preferred: bool,
        plan: String,
        windows: Vec<QuotaWindow>,
    }
    let mut groups: Vec<ReportGroup> = Vec::new();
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
        let provider_lower = provider.to_lowercase();
        let preferred = !active_prefix.is_empty()
            && !provider_lower.is_empty()
            && (provider_lower == active_prefix
                || (!active_label.is_empty() && preferred_label.to_lowercase() == active_label));

        let limits = report
            .get("limits")
            .and_then(Value::as_array)
            .cloned()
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
                let used = amount.get("used").and_then(Value::as_f64).unwrap_or(0.0);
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
        groups.push(ReportGroup {
            preferred,
            plan,
            windows,
        });
    }
    if groups.is_empty() {
        return None;
    }

    groups.sort_by_key(|group| !group.preferred);
    let mut updated = updated_unix_ms;
    if updated == 0 {
        updated = latest_ts;
    }
    if updated == 0 {
        updated = unix_ms_now();
    }
    let mut quota = QuotaInfo {
        updated_unix_ms: updated,
        ..Default::default()
    };
    if groups[0].preferred || (active_prefix.is_empty() && groups.len() == 1) {
        quota.plan = groups[0].plan.clone();
    }
    for group in &groups {
        if group.preferred && group.plan != quota.plan {
            quota.plan.clear();
        }
        quota.windows.extend(group.windows.iter().cloned());
    }
    if quota.plan.is_empty() && quota.windows.is_empty() {
        return None;
    }
    Some(quota)
}
