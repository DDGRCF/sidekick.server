//! Rig SDK 的工具定义与校验。标准构建只编译上游校验源码，不链接整套模型客户端。
//! RIG_SDK=1 时由同版本 rig-core 直接提供类型与校验器，二者共用调用契约测试。
#[cfg(feature = "rig-sdk")]
pub(super) use rig_core::{
    completion::ToolDefinition, message::ToolName, tool::validate::validate,
};
#[cfg(not(feature = "rig-sdk"))]
mod validate;
#[cfg(not(feature = "rig-sdk"))]
pub(super) use validate::validate;

#[cfg(not(feature = "rig-sdk"))]
pub(super) use compact::{ToolDefinition, ToolName};
#[cfg(not(feature = "rig-sdk"))]
mod compact {
    //! 仅保留发送给模型的三个字段，权限检查由宿主执行。
    use serde::Serialize;
    use serde_json::Value;

    #[derive(Serialize)]
    pub(crate) struct ToolName(String);
    impl ToolName {
        pub(crate) fn new(name: &str) -> Result<Self, ()> {
            if name.is_empty() {
                Err(())
            } else {
                Ok(Self(name.to_owned()))
            }
        }
        pub(crate) fn as_str(&self) -> &str {
            &self.0
        }
    }
    #[derive(Serialize)]
    pub(crate) struct ToolDefinition {
        pub(crate) name: ToolName,
        description: String,
        pub(crate) parameters: Value,
    }
    impl ToolDefinition {
        pub(crate) fn new(name: ToolName, description: &str, parameters: Value) -> Self {
            Self {
                name,
                description: description.to_owned(),
                parameters,
            }
        }
    }
}
