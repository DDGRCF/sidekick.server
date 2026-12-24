//! Hindsight 1.4.1 engine/memories/pg/recall.py 的时间入口选择，许可见 fixtures/LICENSE。
use super::{Stamp, temporal::DAY};

fn proximity(when: u64, start: u64, end: u64) -> f64 {
    if (start..=end).contains(&when) {
        return 1.0;
    }
    if start == end {
        return 0.0;
    }
    let half_days = (end - start) as f64 / DAY as f64 / 2.0;
    let outside = when.abs_diff(when.clamp(start, end)) as f64 / DAY as f64;
    1.0 - (outside / half_days).min(1.0)
}

// 已按相似度降序。每个时间桶取同一层时仍按相似度排序。
fn spread(
    pool: &[usize],
    similarities: &[f32],
    at: &impl Fn(usize) -> Option<u64>,
    start: u64,
    end: u64,
) -> Vec<usize> {
    const BUCKETS: usize = 8;
    const LIMIT: usize = 10;
    if pool.len() <= LIMIT {
        return pool.to_vec();
    }
    let mut buckets: Vec<(usize, Vec<usize>)> = Vec::new();
    for &id in pool {
        let bucket = at(id).filter(|_| start < end).map_or(0, |t| {
            let frac = t.saturating_sub(start) as f64 / (end - start) as f64;
            ((frac * BUCKETS as f64) as usize).min(BUCKETS - 1)
        });
        if let Some((_, rows)) = buckets.iter_mut().find(|(key, _)| *key == bucket) {
            rows.push(id);
        } else {
            buckets.push((bucket, vec![id]));
        }
    }
    let mut selected = Vec::with_capacity(LIMIT);
    for tier in 0..LIMIT {
        let mut rows: Vec<_> = buckets
            .iter()
            .filter_map(|(_, b)| b.get(tier).copied())
            .collect();
        rows.sort_by(|&a, &b| similarities[b].total_cmp(&similarities[a]));
        selected.extend(rows.into_iter().take(LIMIT - selected.len()));
        if selected.len() == LIMIT {
            break;
        }
    }
    selected
}

pub(super) fn entries(
    window: (u64, u64),
    allowed: &[bool],
    stamps: &[Stamp],
    similarities: &[f32],
    at: impl Fn(usize) -> Option<u64>,
    scores: &mut [Option<f64>],
) -> Vec<usize> {
    let (start, end) = window;
    let inside = |t| (start..=end).contains(&t);
    let mut pools = [Vec::new(), Vec::new(), Vec::new()];
    for (id, &ok) in allowed.iter().enumerate() {
        let stamp = stamps.get(id);
        if ok
            && similarities[id] >= 0.1
            && (at(id).is_some_and(inside) || stamp.is_some_and(|s| s.at > 0 && inside(s.at)))
        {
            let kind = if stamp.is_some_and(|s| !s.source_fact_ids.is_empty()) {
                2
            } else {
                usize::from(stamp.is_some_and(|s| s.experience))
            };
            pools[kind].push(id);
        }
    }
    let mut entries = Vec::new();
    for mut pool in pools {
        pool.sort_by(|&a, &b| similarities[b].total_cmp(&similarities[a]));
        pool.truncate(60);
        for id in spread(&pool, similarities, &at, start, end) {
            scores[id] = at(id).map(|t| proximity(t, start, end));
            entries.push(id);
        }
    }
    entries.sort_by(|&a, &b| {
        scores[b]
            .unwrap_or(0.5)
            .total_cmp(&scores[a].unwrap_or(0.5))
    });
    entries
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn temporal_entries_use_similarity_and_filters() -> Result<(), Box<dyn std::error::Error>> {
        let stamps = vec![
            Stamp {
                source_fact_ids: Vec::new(),
                at: 10,
                experience: false
            };
            4
        ];
        let mut scores = [None; 4];
        let ids = entries(
            (10, 10),
            &[true, true, false, true],
            &stamps,
            &[0.1, 0.099, 0.9, 0.7],
            |id| Some(if id == 3 { 9 } else { 10 }),
            &mut scores,
        );
        assert_eq!(ids, [0, 3]);
        assert_eq!(scores, [Some(1.0), None, None, Some(0.0)]);
        Ok(())
    }

    #[test]
    fn separate_temporal_pool_for_observations() {
        let mut stamps = vec![Stamp::default(); 12];
        stamps[10].experience = true;
        stamps[11].source_fact_ids = vec!["a".into(), "b".into()];
        let mut scores = [None; 12];
        let ids = entries(
            (1, 1),
            &[true; 12],
            &stamps,
            &[0.5; 12],
            |_| Some(1),
            &mut scores,
        );
        assert_eq!(ids.len(), 12);
    }
    #[test]
    fn official_coverage_and_proximity() -> Result<(), Box<dyn std::error::Error>> {
        let days = [0, 0, 0, 1, 1, 2, 3, 4, 5, 6, 7, 8];
        let ids: Vec<_> = (0..days.len()).collect();
        let sims: Vec<_> = ids.iter().map(|&i| 1.0 - i as f32 / 30.0).collect();
        assert_eq!(
            spread(&ids, &sims, &|i| Some(days[i] * DAY), 0, 8 * DAY),
            [0, 3, 5, 6, 7, 8, 9, 10, 1, 4]
        );
        assert_eq!(spread(&ids, &sims, &|_| Some(1), 1, 1), ids[..10]);
        assert_eq!(proximity(4, 4, 4), 1.0);
        assert_eq!(proximity(5, 4, 4), 0.0);
        assert_eq!(proximity(3, 4, 8), 0.5);
        assert_eq!(proximity(10, 4, 8), 0.0);
        Ok(())
    }
}
