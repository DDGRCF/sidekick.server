//! 应用协议的版本和身份约束。
use super::{CodecError, Frame, FrameBody, ProtocolVersion, SessionEventKind};

impl Frame {
    /// 校验 V3 必填身份：版本为 3；事件带 session_id/event_seq；
    /// Message 带 conversation_id 与 seq；StreamingDraft 带 turn_id 与 revision；
    /// Subscribe 带 session_id。缺失时显式拒绝，不做无序号回退。
    ///
    /// # Errors
    /// 任一必填字段缺失或版本不是 V3 时返回对应 [`CodecError`]。
    pub fn validate_v3(&self) -> Result<(), CodecError> {
        if self.version != ProtocolVersion::V3 {
            return Err(CodecError::VersionNotV3(self.version.value()));
        }
        if let Some(body) = &self.body {
            match body {
                FrameBody::Subscribe(request) => {
                    if request.session_id.is_empty() {
                        return Err(CodecError::SessionIdMissing);
                    }
                }
                FrameBody::Event(event) => {
                    if event.session_id.is_empty() {
                        return Err(CodecError::SessionIdMissing);
                    }
                    if event.event_seq == 0 {
                        return Err(CodecError::EventSeqMissing);
                    }
                    if let Some(kind) = &event.kind {
                        match kind {
                            SessionEventKind::Message(message) => {
                                if message.conversation_id.is_empty() {
                                    return Err(CodecError::ConversationIdMissing);
                                }
                                if message.seq == 0 {
                                    return Err(CodecError::MessageSeqMissing);
                                }
                            }
                            SessionEventKind::Draft(draft) => {
                                if draft.turn_id.is_empty() {
                                    return Err(CodecError::DraftTurnMissing);
                                }
                                if draft.revision == 0 {
                                    return Err(CodecError::DraftRevisionMissing);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}
