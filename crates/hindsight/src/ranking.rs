//! Hindsight 1.4.1 的 RRF、直通重排和事实预算。上游 MIT 许可见 fixtures/LICENSE。
use super::temporal::DAY;

// engine/search/fusion.py::reciprocal_rank_fusion。
// 下标是当前快照内的事实编号。按首次出现保存，稳定排序保留同分次序。
fn fuse(size: usize, arms: [&[usize]; 4]) -> Vec<(usize, f64)> {
    let mut totals = vec![0.0; size];
    let mut order = Vec::new();
    for arm in arms {
        for (offset, &id) in arm.iter().enumerate() {
            if totals[id] == 0.0 {
                order.push(id);
            }
            totals[id] += 1.0 / (60 + offset + 1) as f64;
        }
    }
    let mut merged: Vec<_> = order.into_iter().map(|id| (id, totals[id])).collect();
    merged.sort_by(|a, b| b.1.total_cmp(&a.1));
    merged
}

// engine/search/reranking.py::apply_combined_scoring，reranking="rrf"。
// 本地只有时间点，没有跨月区间。普通事实的 proof_count 乘数为 1。
fn passthrough(
    mut merged: Vec<(usize, f64)>,
    now: u64,
    at: impl Fn(usize) -> Option<u64>,
    proximity: &[Option<f64>],
    stamps: &[super::Stamp],
) -> Vec<(usize, f64)> {
    merged.truncate(300); // DEFAULT_RERANKER_MAX_CANDIDATES
    let denom = merged.len().saturating_sub(1).max(1) as f64;
    for (rank, (id, score)) in merged.iter_mut().enumerate() {
        let base = 1.0 - 0.9 * rank as f64 / denom;
        let recency = at(*id).map_or(0.5, |t| {
            let days = (now as f64 - t as f64) / DAY as f64;
            (1.0 - days / 365.0).clamp(0.1, 1.0)
        });
        let temporal = proximity[*id].unwrap_or(0.5);
        let count = stamps.get(*id).map_or(0, |s| s.source_fact_ids.len());
        let proof = proof_multiplier(count);
        *score = base * (1.0 + 0.2 * (recency - 0.5)) * (1.0 + 0.2 * (temporal - 0.5)) * proof;
    }
    merged.sort_by(|a, b| b.1.total_cmp(&a.1));
    merged
}

// Hindsight 1.4.1 apply_combined_scoring，单条证据为中性，最多提升 5%。
fn proof_multiplier(count: usize) -> f64 {
    let norm = (0.5 + (count.max(1) as f64).ln() / 10.0).clamp(0.0, 1.0);
    1.0 + 0.1 * (norm - 0.5)
}

pub(super) fn rank(
    arms: [&[usize]; 4],
    now: u64,
    at: impl Fn(usize) -> Option<u64>,
    proximity: &[Option<f64>],
    stamps: &[super::Stamp],
) -> Vec<usize> {
    let merged = fuse(proximity.len(), arms);
    passthrough(merged, now, at, proximity, stamps)
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

// engine/fact_budget.py::select_facts_within_budget。计数方式与本地条数上限由调用方负责。
pub(super) fn within_budget(
    ids: &[usize],
    mut tokens: u64,
    cost: impl Fn(usize) -> u64,
) -> Vec<usize> {
    if tokens == 0 {
        return Vec::new();
    }
    let mut selected = Vec::new();
    for &id in ids {
        let n = cost(id);
        if n <= tokens {
            tokens -= n;
            selected.push(id);
        }
    }
    if selected.is_empty() {
        selected.extend(ids.first().copied());
    }
    selected
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evidence_strength_matches_upstream() {
        assert_eq!(proof_multiplier(0), 1.0);
        assert_eq!(proof_multiplier(1), 1.0);
        // 从 1.4.1 apply_combined_scoring 取得，中性日期、单候选、RRF 模式。
        let expected = [
            1.0069314718055995,
            1.010986122886681,
            1.013862943611199,
            1.016094379124341,
            1.0179175946922805,
            1.0194591014905532,
            1.0207944154167983,
        ];
        for (i, value) in expected.into_iter().enumerate() {
            assert!((proof_multiplier(i + 2) - value).abs() < 1e-12);
        }
        assert_eq!(proof_multiplier(150), 1.05);
    }
    #[test]
    fn official_fusion_and_passthrough() -> Result<(), Box<dyn std::error::Error>> {
        // 官方函数直接输出。A 一年前发生，B 明天提及，C 时间未知，时间路补上 A 的接近度。
        let now = 100_000_000;
        let dates = [Some(now - 365 * DAY), Some(now + DAY), None];
        let merged = fuse(3, [&[0, 1], &[1, 2], &[2], &[0]]);
        assert_eq!(
            merged,
            [
                (0, 0.03278688524590164),
                (1, 0.03252247488101534),
                (2, 0.03252247488101534)
            ]
        );
        let reranked = passthrough(merged, now, |i| dates[i], &[Some(1.0), None, None], &[]);
        assert_eq!(
            reranked,
            [
                (0, 1.012),
                (1, 0.6050000000000001),
                (2, 0.09999999999999998)
            ]
        );
        let reversed = fuse(2, [&[1, 0], &[0, 1], &[], &[]]);
        assert_eq!(
            reversed,
            [(1, 0.03252247488101534), (0, 0.03252247488101534)]
        );
        let ids: Vec<_> = (0..10).collect();
        let ranked = rank(
            [&ids, &[], &[], &[]],
            now,
            |i| dates.get(i).copied().flatten(),
            &[None; 10],
            &[],
        );
        assert_eq!(ranked, [1, 0, 2, 3, 4, 5, 6, 7, 8, 9]);
        Ok(())
    }

    #[test]
    fn passthrough_limits_and_empty_inputs() -> Result<(), Box<dyn std::error::Error>> {
        let ids: Vec<_> = (0..301).collect();
        let order = rank([&ids, &[], &[], &[]], 0, |_| None, &[None; 301], &[]);
        assert_eq!(order, ids[..300]);
        assert_eq!(
            passthrough(vec![(0, 1.0)], 0, |_| Some(DAY), &[None], &[]),
            [(0, 1.1)]
        );
        assert!(rank([&[]; 4], 0, |_| None, &[], &[]).is_empty());
        assert!(within_budget(&[], 1, |_| 1).is_empty());
        assert_eq!(within_budget(&[0, 1, 2], 5, |id| [2, 4, 3][id]), [0, 2]);
        Ok(())
    }
}
