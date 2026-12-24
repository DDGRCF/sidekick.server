//! Codex 改名不一定改写 rollout。列表组装时按当前目录查询原生名称，不写回摘要缓存。
use crate::frames::HistoryEntry;
use crate::history::{jsonl, preview, sqlite};
use std::collections::HashMap;
use std::path::Path;

pub(super) fn overlay(root: &Path, entries: &mut [HistoryEntry]) {
    let Some(home) = root.parent().filter(|_| root.ends_with("sessions")) else {
        return;
    };
    // 只采纳本次已从 rollout 解析出来的会话。索引不创建条目，也不参与排序。
    let ids: HashMap<_, _> = entries
        .iter()
        .enumerate()
        .filter_map(|(i, row)| {
            let id = &row.conversation.as_ref()?.id;
            (!id.is_empty()).then(|| (id.clone(), i))
        })
        .collect();
    if ids.is_empty() {
        return;
    }
    let mut indexed = HashMap::new();
    let index = home.join("session_index.jsonl");
    const LIMIT: i64 = 512 * 1024;
    if let Ok(meta) = index.symlink_metadata()
        && meta.is_file()
        && let Ok(size) = i64::try_from(meta.len())
        && let Ok((head, tail)) =
            jsonl::read_head_and_tail(&index, size, if size <= LIMIT { LIMIT } else { 0 }, LIMIT)
    {
        for line in head.iter().chain(&tail) {
            let Ok(row) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            if let Some(i) = row["id"].as_str().and_then(|id| ids.get(id))
                && let Some(name) = row["thread_name"].as_str().filter(|s| s.len() <= 4096)
            {
                indexed.insert(*i, preview(name));
            }
        }
    }
    // 只读一次有界的主键查询。旧版缺少 name 字段或数据库忙时仍可使用 JSONL。
    let path = home.join("state_5.sqlite");
    if path.symlink_metadata().is_ok_and(|m| m.is_file())
        && let Ok(mut db) = sqlite::open_metrics(&path)
    {
        let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "SELECT id, cwd, substr(name, 1, 1024) FROM threads WHERE id IN (",
        );
        let mut values = query.separated(", ");
        for id in ids.keys() {
            values.push_bind(id);
        }
        query.push(")");
        type Name = (String, String, Option<String>);
        if let Ok(rows) =
            futures_executor::block_on(query.build_query_as::<Name>().fetch_all(&mut db))
        {
            for (id, cwd, name) in rows {
                if let Some(&i) = ids.get(&id)
                    && entries[i].cwd == cwd
                {
                    indexed.insert(i, preview(name.as_deref().unwrap_or_default()));
                }
            }
        }
    }
    for (i, name) in indexed {
        if !name.is_empty() {
            entries[i].title = name;
        }
    }
}
