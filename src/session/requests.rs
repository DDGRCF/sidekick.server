//! 待决问答和草稿提交。
use super::{
    Event, RuntimeRequest, RuntimeRequestKind, SingleSession, StreamingDraft, broadcast_draft,
    emit_locked, lock,
};

impl SingleSession {
    /// 待决运行时请求（插入顺序快照）。
    pub fn pending_requests(&self) -> Vec<RuntimeRequest> {
        lock(&self.inner).pending.clone()
    }

    pub(crate) fn pending_request(&self, id: &str) -> Option<RuntimeRequest> {
        lock(&self.inner)
            .pending
            .iter()
            .find(|r| r.request_id == id)
            .cloned()
    }

    /// 打开一个待决请求并广播；同 id 复开时替换内容但保留插入顺序。
    /// 草稿活跃时同步发出等待状态草稿（审批/输入文案）。
    pub fn open_request(&self, request: RuntimeRequest, now_ms: i64) {
        if request.request_id.is_empty() {
            return;
        }
        let mut inner = lock(&self.inner);
        if inner.closed {
            return;
        }
        let mut request = request;
        request.resolved = false;
        match inner
            .pending
            .iter_mut()
            .find(|r| r.request_id == request.request_id)
        {
            Some(slot) => *slot = request.clone(),
            None => inner.pending.push(request.clone()),
        }
        inner.activity_since_ms = now_ms;
        emit_locked(&mut inner, Event::Request(request.clone()));
        let draft_active = inner.draft.as_ref().is_some_and(|d| d.active);
        if draft_active {
            let status = if request.kind == RuntimeRequestKind::Approval {
                "等待审批…"
            } else {
                "等待输入…"
            };
            let changed = inner.draft.as_ref().is_some_and(|d| d.status != status);
            if changed {
                if let Some(draft) = &mut inner.draft {
                    draft.status = status.to_owned();
                }
                if let Some(draft) = inner.draft.clone() {
                    emit_locked(&mut inner, Event::Draft(draft));
                }
            }
        }
    }

    /// 解决待决请求并广播 resolved 副本；无剩余待决且仍在运行/草稿活跃时
    /// 发出“继续执行…”草稿。`pending` 中移除该条。
    pub fn resolve_request(&self, request_id: &str, now_ms: i64) {
        let mut inner = lock(&self.inner);
        let index = inner
            .pending
            .iter()
            .position(|r| r.request_id == request_id);
        let mut resolved = match index {
            Some(pos) => {
                let mut req = inner.pending.remove(pos);
                req.resolved = true;
                req
            }
            None => RuntimeRequest {
                request_id: request_id.to_owned(),
                resolved: true,
                ..Default::default()
            },
        };
        resolved.resolved = true;
        inner.activity_since_ms = now_ms;
        emit_locked(&mut inner, Event::Request(resolved));
        let running = inner.config.is_running;
        let draft_active = inner.draft.as_ref().is_some_and(|d| d.active);
        if inner.pending.is_empty() && (draft_active || running) {
            let draft = match &mut inner.draft {
                Some(draft) => {
                    draft.active = true;
                    draft.status = "继续执行…".to_owned();
                    draft.clone()
                }
                None => {
                    let draft = StreamingDraft {
                        active: true,
                        model: inner.config.model.clone(),
                        status: "继续执行…".to_owned(),
                        ..Default::default()
                    };
                    inner.draft = Some(draft.clone());
                    draft
                }
            };
            emit_locked(&mut inner, Event::Draft(draft));
        }
    }

    /// 驱动已合并同类增量，首段和终态直接可见，避免二次合并一直等到提交。
    pub(crate) fn publish_draft(&self, draft: StreamingDraft, now_ms: i64) {
        let mut inner = lock(&self.inner);
        if inner.closed || (draft.active && inner.stopping) {
            return;
        }
        inner.last_activity_ms = now_ms;
        inner.draft_dirty = false;
        inner.draft = Some(draft);
        broadcast_draft(&mut inner);
        // 终态已入队，新订阅者只回放活跃草稿。
        if inner.draft.as_ref().is_some_and(|d| !d.active) {
            inner.draft = None;
        }
    }

    /// 合并流式草稿：状态翻转（active 变化，或新激活且无正文/思考）立即广播；
    /// 其余只标脏，等待 `flush_draft_now` 或下一次提交前刷新。
    /// 已关闭或停止中的激活草稿被丢弃。
    pub fn update_draft_coalesced(&self, draft: StreamingDraft, now_ms: i64) {
        let mut inner = lock(&self.inner);
        if inner.closed || (draft.active && inner.stopping) {
            return;
        }
        let prev_active = inner.draft.as_ref().is_some_and(|d| d.active);
        inner.last_activity_ms = now_ms;
        let immediate = prev_active != draft.active
            || (draft.active && draft.text.is_empty() && draft.thinking.is_empty());
        inner.draft_dirty = !immediate;
        inner.draft = Some(draft);
        if immediate {
            broadcast_draft(&mut inner);
        }
    }

    /// 立即刷新当前草稿（即使未标脏，只要存在草稿就广播，基线语义）。
    pub fn flush_draft_now(&self) {
        let mut inner = lock(&self.inner);
        inner.draft_dirty = false;
        broadcast_draft(&mut inner);
    }

    /// 当前草稿快照（订阅快照与测试用）。
    pub fn current_draft(&self) -> Option<StreamingDraft> {
        lock(&self.inner).draft.clone()
    }

    /// 生成 `prefix-N` 形式的消息 id（基线 `nextID`）。
    pub fn next_id(&self, prefix: &str) -> String {
        let mut inner = lock(&self.inner);
        inner.id_counter += 1;
        format!("{prefix}-{}", inner.id_counter)
    }
}
