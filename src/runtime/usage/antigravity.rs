//! Antigravity 额度归组。
use super::*;
/// 解析 Antigravity 的 `usage --json`。
///
/// 分组名归一化为 `Gemini` / `Claude/GPT`，组内窗口按 5h → 7d → 其它排序；
/// 活动模型是 Claude/GPT 时第三方分组排前面，否则 Gemini 排前面。
pub fn parse_antigravity_usage_json(
    raw: &[u8],
    active_model: &str,
    updated_unix_ms: i64,
) -> Option<QuotaInfo> {
    if raw.is_empty() {
        return None;
    }
    let parsed: Value = serde_json::from_slice(raw).ok()?;
    let data = parsed
        .get("command")
        .and_then(|value| value.get("data"))
        .filter(|value| !value.is_null())?;
    let groups = data
        .get("groups")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    struct Grouped {
        third_party: bool,
        windows: Vec<QuotaWindow>,
    }
    let mut grouped: Vec<Grouped> = Vec::new();
    for group in groups {
        let name = text_of(group.get("name"));
        let lowered = name.to_lowercase();
        let mut short_group = name.clone();
        let mut third_party = false;
        if lowered.contains("gemini") {
            short_group = "Gemini".to_owned();
        } else if lowered.contains("claude") || lowered.contains("gpt") {
            short_group = "Claude/GPT".to_owned();
            third_party = true;
        }

        let buckets = group
            .get("buckets")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut items: Vec<(u8, QuotaWindow)> = Vec::new();
        for bucket in buckets {
            let window_text = text_of(bucket.get("window"));
            let window_lower = window_text.to_lowercase();
            let bucket_name = text_of(bucket.get("name"));
            let bucket_name_lower = bucket_name.to_lowercase();
            let bucket_id = text_of(bucket.get("id"));
            let (label, minutes, order) = if window_lower == "5h"
                || bucket_name_lower.contains("five hour")
                || bucket_id.contains("5h")
            {
                ("5h".to_owned(), 300, 0)
            } else if window_lower == "weekly"
                || bucket_name_lower.contains("weekly")
                || bucket_id.contains("weekly")
            {
                ("7d".to_owned(), 7 * 24 * 60, 1)
            } else {
                (choose_non_empty(&window_text, &bucket_name), 0, 2)
            };

            let Some(remaining) = bucket.get("remaining_fraction").and_then(Value::as_f64) else {
                continue;
            };
            let remaining = remaining.clamp(0.0, 1.0);
            let used_percent = clamp_percent(round_to_percent((1.0 - remaining) * 100.0));
            let resets_at = bucket
                .get("reset_time")
                .and_then(Value::as_str)
                .and_then(parse_rfc3339)
                .filter(|seconds| *seconds > 0)
                .unwrap_or(0);
            let full_label = if short_group.is_empty() {
                label
            } else {
                format!("{short_group} {label}")
            };
            items.push((
                order,
                QuotaWindow {
                    label: full_label,
                    used_percent,
                    window_minutes: minutes,
                    resets_at_unix_sec: resets_at,
                },
            ));
        }
        items.sort_by_key(|(order, _)| *order);
        let windows: Vec<QuotaWindow> = items.into_iter().map(|(_, window)| window).collect();
        if !windows.is_empty() {
            grouped.push(Grouped {
                third_party,
                windows,
            });
        }
    }
    if grouped.is_empty() {
        return None;
    }

    let model_lower = active_model.trim().to_lowercase();
    let prefer_third_party = model_lower.contains("claude") || model_lower.contains("gpt");
    grouped.sort_by_key(|group| {
        if prefer_third_party {
            !group.third_party
        } else {
            group.third_party
        }
    });

    let mut quota = QuotaInfo {
        updated_unix_ms: if updated_unix_ms == 0 {
            unix_ms_now()
        } else {
            updated_unix_ms
        },
        ..Default::default()
    };
    for group in grouped {
        quota.windows.extend(group.windows);
    }
    Some(quota)
}
