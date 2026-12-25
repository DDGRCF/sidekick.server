//! Rig 原生函数目录。按当前决策的权限生成；模型只能提出请求，执行时仍复核权限。
use rig_core::{completion::ToolDefinition, message::ToolName};
use serde_json::{Value, json};

fn object(fields: Value, required: &[&str]) -> Value {
    json!({"type":"object","properties":fields,"required":required,"additionalProperties":false})
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Access {
    LocalRead,
    Read,
    Approval,
    Effect,
}

impl Access {
    pub(super) fn allowed(self, policy: &str) -> bool {
        match policy {
            "review" | "edit" => true,
            "read" => matches!(self, Self::LocalRead | Self::Read),
            _ => false,
        }
    }
}

// 工具只声明一次。参数类型、模型名称、权限与 schema 同源，执行由 runtime 穷尽匹配。
macro_rules! tools {
    ($input:ident; $($variant:ident $args:tt => $name:literal, $access:ident,
        $description:literal, $fields:expr, $required:expr;)+) => {
        #[derive(serde::Deserialize, serde::Serialize)]
        #[serde(tag="name", deny_unknown_fields)]
        pub(super) enum Query {
            $(#[serde(rename=$name)] $variant $args,)+
        }

        impl Query {
            pub(super) fn tool(&self) -> Tool {
                match self { $(Self::$variant { .. } => Tool::$variant,)+ }
            }
        }

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub(super) enum Tool { $($variant,)+ }

        impl Tool {
            const ALL: &[Self] = &[$(Self::$variant,)+];
            fn name(self) -> &'static str {
                match self { $(Self::$variant => $name,)+ }
            }
            pub(super) fn access(self) -> Access {
                match self { $(Self::$variant => Access::$access,)+ }
            }
            fn definition(self, $input: &Value) -> Option<ToolDefinition> {
                let (description, parameters) = match self {
                    $(Self::$variant => ($description, object($fields, $required)),)+
                };
                Some(ToolDefinition::new(ToolName::new(self.name()).ok()?, description, parameters))
            }
        }
    };
}

fn text() -> Value {
    json!({"type":"string"})
}
fn path() -> Value {
    json!({"type":"string","description":"Workspace-relative path"})
}
fn number() -> Value {
    json!({"type":"integer","minimum":0})
}
fn server(input: &Value) -> Value {
    json!({"type":"string","enum":input["mcp"]["servers"]})
}

fn parallel_item(input: &Value) -> Option<Value> {
    let mut names = Vec::new();
    let mut fields = json!({});
    for tool in Tool::ALL
        .iter()
        .filter(|tool| tool.access() == Access::LocalRead)
    {
        names.push(tool.name());
        let def = tool.definition(input)?;
        for (name, field) in def.parameters["properties"].as_object()? {
            if let Some(other) = fields.get(name)
                && other != field
            {
                return None;
            }
            fields[name] = field.clone();
        }
    }
    fields["name"] = json!({"type":"string","enum":names});
    Some(object(fields, &["name"]))
}

tools! {input;
    ListAgents {} => "list_agents", Read,
        "Get indexes of managed agents for the current decision.",
        json!({}), &[];
    ReadConversation { agent: usize, #[serde(default)] before: u64 } => "read_conversation", Read,
        "Read messages by agent index. Page backwards using before.",
        json!({"agent":number(),"before":number()}), &["agent"];
    ReadMessage { agent: usize, seq: u64, #[serde(default)] offset: usize } => "read_message", Read,
        "Read one message by sequence number and character offset.",
        json!({"agent":number(),"seq":number(),"offset":number()}), &["agent", "seq"];
    ListArtifacts { agent: usize, #[serde(default)] before: u64 } => "list_artifacts", Read,
        "Find attached artifacts and their indexes for a managed agent.",
        json!({"agent":number(),"before":number()}), &["agent"];
    ReadArtifact { artifact: usize, #[serde(default)] offset: u64 } => "read_artifact", Read,
        "Read text by artifact index and byte offset.",
        json!({"artifact":number(),"offset":number()}), &["artifact"];
    RecallMemory (super::hindsight::Recall) => "recall_memory", Read,
        "Search confirmed project memory. since and until are Unix seconds. Use ISO 8601 for timestamps.",
        json!({"query":text(),"since":number(),"until":number(),"max_tokens":number(),"query_timestamp":text(),
            "types":{"type":"array","items":{"type":"string","enum":["world","experience","observation"]}},
            "temporal_window":object(json!({"start":text(),"end":text()}), &["start","end"])}),
            &["query"];
    ReflectMemory { query: String, since: Option<u64>, until: Option<u64>, #[serde(default)] include_facts: bool } => "reflect_memory", Read,
        "Reason about project memory and optional sources.",
        json!({"query":text(),"since":number(),"until":number(),"include_facts":{"type":"boolean"}}), &["query"];
    ListDir { #[serde(default)] path: String } => "list_dir", LocalRead,
        "List directory entries.",
        json!({"path":path()}), &[];
    Find { #[serde(default)] path: String, query: String } => "find", LocalRead,
        "Find files by literal name fragment.",
        json!({"path":path(),"query":text()}), &["query"];
    Grep { #[serde(default)] path: String, query: String } => "grep", LocalRead,
        "Find literal text in project files.",
        json!({"path":path(),"query":text()}), &["query"];
    Read { path: String, #[serde(default)] offset: usize } => "read", LocalRead,
        "Read a text file. Follow next_offset in bytes.",
        json!({"path":path(),"offset":number()}), &["path"];
    ListSkills {} => "list_skills", LocalRead,
        "List skills from the project, Rig and shared user directories.",
        json!({}), &[];
    ReadSkill { skill: String, #[serde(default)] offset: usize } => "read_skill", LocalRead,
        "Read a skill by name and byte offset. Use read_skill for every skill source.",
        json!({"skill":text(),"offset":number()}), &["skill"];
    Parallel { calls: Vec<Query> } => "parallel", Read,
        "Batch independent local reads. Use the same fields as the individual tools beside name.",
        json!({"calls":{"type":"array","items":parallel_item(input)?,"minItems":1,"maxItems":input["reads_left"].as_u64().unwrap_or_default().min(super::runtime::READ_CONCURRENCY as u64)}}), &["calls"];
    Edit { path: String, old: String, new: String } => "edit", Effect,
        "Replace one unique literal after reading a file. Bridge obtains any required approval.",
        json!({"path":path(),"old":text(),"new":text()}), &["path", "old", "new"];
    Write { path: String, content: String } => "write", Effect,
        "Create or replace a file. Read existing contents first. Bridge handles approval.",
        json!({"path":path(),"content":text()}), &["path", "content"];
    GitStatus {} => "git_status", Approval,
        "Inspect working tree changes.",
        json!({}), &[];
    GitDiff { path: String } => "git_diff", Approval,
        "Inspect the diff for a file.",
        json!({"path":path()}), &["path"];
    Shell { command: String } => "shell", Effect,
        "Request a workstation command. Requires approval.",
        json!({"command":text()}), &["command"];
    SendAgent { agent: usize, text: String } => "send_agent", Effect,
        "Request approval to continue a finished managed agent.",
        json!({"agent":number(),"text":text()}), &["agent", "text"];
    McpList { server: String } => "mcp_list", Approval,
        "List tools on an approved MCP server.",
        json!({"server":server(input)}), &["server"];
    McpCall { server: String, tool: String, arguments: Value } => "mcp_call", Effect,
        "Call a configured MCP tool with approval.",
        json!({"server":server(input),"tool":text(),"arguments":{"type":"object"}}), &["server", "tool", "arguments"];
}

pub(super) fn effect(name: &str) -> bool {
    Tool::ALL
        .iter()
        .any(|t| t.name() == name && t.access() == Access::Effect)
}

pub(super) fn definitions(input: &Value) -> Option<Vec<ToolDefinition>> {
    let remaining = input["reads_left"].as_u64().unwrap_or_default();
    let policy = match input["tool_policy"].as_str() {
        None if remaining == 0 && input.get("tasks_left").is_none() => return Some(Vec::new()),
        Some(policy @ ("read" | "review" | "edit")) => policy,
        _ => return None,
    };
    let mut tools = Vec::new();
    if remaining > 0 {
        let mcp = input["mcp"]["servers"]
            .as_array()
            .is_some_and(|s| !s.is_empty());
        for tool in Tool::ALL {
            if input.get("rework").is_some()
                && !tool.access().allowed("read")
                && *tool != Tool::SendAgent
            {
                continue;
            }
            if !tool.access().allowed(policy) {
                continue;
            }
            match tool {
                Tool::Parallel if remaining < 2 => continue,
                Tool::McpList | Tool::McpCall if !mcp => continue,
                _ => tools.push(tool.definition(input)?),
            }
        }
    }
    let text = text();
    let mut add = |name: &str, description: &str, fields: Value, required: &[&str]| -> Option<()> {
        tools.push(ToolDefinition::new(
            ToolName::new(name).ok()?,
            description,
            object(fields, required),
        ));
        Some(())
    };
    let left = input["tasks_left"].as_u64().unwrap_or_default();
    if left > 0
        && policy != "read"
        && let Some(names) = input["tools"].as_array().filter(|a| !a.is_empty())
    {
        let item = object(
            json!({"tool":{"type":"string","enum":names},"instruction":text,"artifact":{"type":"string","description":"For a file delivery give its workspace-relative text file path for independent verification. Omit for an answer."}}),
            &["tool", "instruction"],
        );
        add(
            "delegate",
            "Delegate one step to one agent. State concrete acceptance criteria in instruction and identify the artifact for file work. Wait for its result and verify it before choosing the next step. Follow up with the same agent for unfinished work. Explain the step in reply.",
            json!({"reply":text,"task":item}),
            &["reply", "task"],
        )?;
    }
    if input.get("tasks_left").is_some() {
        let fact = object(
            json!({"text":text,"fact_type":{"type":"string","enum":["world","experience","observation"]},"source_fact_ids":{"type":"array","items":text}}),
            &["text", "fact_type"],
        );
        add(
            "propose_memory",
            "Finish with a user-facing reply and memory proposals for user review. Never saves them automatically.",
            json!({"reply":text,"facts":{"type":"array","items":fact,"minItems":1,"maxItems":3}}),
            &["reply", "facts"],
        )?;
    }
    Some(tools)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rig_core::tool::validate::validate;
    use std::collections::HashSet;

    // 从对模型公开的定义反向生成最小和完整参数，避免在测试中再维护一份工具名单。
    fn sample(schema: &Value, all: bool) -> Option<Value> {
        if let Some(choice) = schema["enum"].get(0) {
            return Some(choice.clone());
        }
        match schema["type"].as_str()? {
            "string" => Some(json!("sample")),
            "integer" => Some(json!(1)),
            "boolean" => Some(json!(true)),
            "array" => Some(json!([sample(&schema["items"], false)?])),
            "object" => {
                let mut obj = json!({});
                if let Some(fields) = schema["properties"].as_object() {
                    for (name, field) in fields {
                        if all
                            || schema["required"]
                                .as_array()?
                                .iter()
                                .any(|v| v == name.as_str())
                        {
                            obj[name] = sample(field, all)?;
                        }
                    }
                }
                Some(obj)
            }
            _ => None,
        }
    }

    #[test]
    fn every_tool_has_a_unique_name_and_decodable_schema() -> Result<(), Box<dyn std::error::Error>>
    {
        let input = json!({"reads_left":3,"tool_policy":"review","mcp":{"servers":["ci"]}});
        let defs = definitions(&input).ok_or("missing definitions")?;
        let mut names = HashSet::new();
        assert_eq!(defs.len(), Tool::ALL.len());
        for (def, tool) in defs.iter().zip(Tool::ALL) {
            let name = def.name.as_str();
            assert!(names.insert(name), "duplicate tool {name}");
            for all in [false, true] {
                let mut args = sample(&def.parameters, all).ok_or("invalid schema")?;
                assert!(
                    validate(&def.parameters, &args).is_ok(),
                    "invalid sample for {name}"
                );
                args["name"] = json!(name);
                let q: Query = serde_json::from_value(args)?;
                assert_eq!(q.tool(), *tool, "wrong handler for {name}");
            }
        }
        Ok(())
    }

    #[test]
    fn read_policy_and_parallel_contract_share_the_runtime_access_rules() -> Result<(), &'static str>
    {
        let defs =
            definitions(&json!({"reads_left":3,"tool_policy":"read","mcp":{"servers":["ci"]}}))
                .ok_or("registry")?;
        let parallel = defs
            .iter()
            .find(|d| d.name.as_str() == "parallel")
            .ok_or("parallel")?;
        let names =
            parallel.parameters["properties"]["calls"]["items"]["properties"]["name"]["enum"]
                .as_array()
                .ok_or("local reads")?;
        for tool in Tool::ALL {
            let exposed = defs.iter().any(|d| d.name.as_str() == tool.name());
            assert_eq!(exposed, tool.access().allowed("read"));
            assert_eq!(
                names.iter().any(|v| v == tool.name()),
                tool.access() == Access::LocalRead
            );
            assert!(!tool.access().allowed(""));
        }
        Ok(())
    }
}
