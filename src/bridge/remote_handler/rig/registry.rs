//! Rig 原生函数目录。按当前决策的权限生成；模型只能提出请求，执行时仍复核权限。
use rig_core::{completion::ToolDefinition, message::ToolName};
use serde_json::{Value, json};

fn object(fields: Value, required: &[&str]) -> Value {
    json!({"type":"object","properties":fields,"required":required,"additionalProperties":false})
}

pub(super) fn definitions(input: &Value) -> Option<Vec<ToolDefinition>> {
    let mut tools = Vec::new();
    let mut add = |name: &str, description: &str, fields: Value, required: &[&str]| -> Option<()> {
        let name = ToolName::new(name).ok()?;
        tools.push(ToolDefinition::new(
            name,
            description,
            object(fields, required),
        ));
        Some(())
    };
    let text = json!({"type":"string"});
    let path = json!({"type":"string","description":"Workspace-relative path"});
    let n = json!({"type":"integer","minimum":0});
    let remaining = input["reads_left"].as_u64().unwrap_or_default();
    let policy = input["tool_policy"].as_str().unwrap_or_default();
    if remaining > 0 {
        add(
            "list_agents",
            "Get indexes of managed agents for the current decision.",
            json!({}),
            &[],
        )?;
        add(
            "read_conversation",
            "Read messages by agent index. Page backwards using before.",
            json!({"agent":n,"before":n}),
            &["agent"],
        )?;
        add(
            "read_message",
            "Read one message by sequence number and character offset.",
            json!({"agent":n,"seq":n,"offset":n}),
            &["agent", "seq"],
        )?;
        add(
            "list_artifacts",
            "Find attached artifacts and their indexes for a managed agent.",
            json!({"agent":n,"before":n}),
            &["agent"],
        )?;
        add(
            "read_artifact",
            "Read text by artifact index and byte offset.",
            json!({"artifact":n,"offset":n}),
            &["artifact"],
        )?;
        add(
            "recall_memory",
            "Search confirmed project memory. since and until are Unix seconds. Use ISO 8601 for timestamps.",
            json!({"query":text,"since":n,"until":n,"max_tokens":n,"query_timestamp":text,
            "types":{"type":"array","items":{"type":"string","enum":["world","experience","observation"]}},
            "temporal_window":object(json!({"start":text,"end":text}),&["start","end"])}),
            &["query"],
        )?;
        if !policy.is_empty() {
            add(
                "reflect_memory",
                "Reason about project memory and optional sources.",
                json!({"query":text,"since":n,"until":n,"include_facts":{"type":"boolean"}}),
                &["query"],
            )?;
            add(
                "list_dir",
                "List directory entries.",
                json!({"path":path}),
                &[],
            )?;
            add(
                "find",
                "Find files by literal name fragment.",
                json!({"path":path,"query":text}),
                &["query"],
            )?;
            add(
                "grep",
                "Find literal text in project files.",
                json!({"path":path,"query":text}),
                &["query"],
            )?;
            add(
                "read",
                "Read a text file. Follow next_offset in bytes.",
                json!({"path":path,"offset":n}),
                &["path"],
            )?;
            add("list_skills", "List project workflows.", json!({}), &[])?;
            add(
                "read_skill",
                "Read a project workflow by name and byte offset.",
                json!({"skill":text,"offset":n}),
                &["skill"],
            )?;
            if remaining >= 2 {
                let item = object(
                    json!({"name":{"type":"string","enum":["list_dir","find","grep","read","list_skills","read_skill"]},"path":path,"query":text,"skill":text,"offset":n}),
                    &["name"],
                );
                add(
                    "parallel",
                    "Batch independent local reads. Use the same fields as the individual tools beside name.",
                    json!({"calls":{"type":"array","items":item,"minItems":1,"maxItems":remaining.min(super::runtime::READ_CONCURRENCY as u64)}}),
                    &["calls"],
                )?;
            }
        }
        if matches!(policy, "edit" | "review") {
            add(
                "edit",
                "Replace one unique literal after reading a file. Bridge obtains any required approval.",
                json!({"path":path,"old":text,"new":text}),
                &["path", "old", "new"],
            )?;
            add(
                "write",
                "Create or replace a file. Read existing contents first. Bridge handles approval.",
                json!({"path":path,"content":text}),
                &["path", "content"],
            )?;
            add(
                "git_status",
                "Inspect working tree changes.",
                json!({}),
                &[],
            )?;
            add(
                "git_diff",
                "Inspect the diff for a file.",
                json!({"path":path}),
                &["path"],
            )?;
            add(
                "shell",
                "Request a workstation command. Requires approval.",
                json!({"command":text}),
                &["command"],
            )?;
            add(
                "send_agent",
                "Request approval to continue a finished managed agent.",
                json!({"agent":n,"text":text}),
                &["agent", "text"],
            )?;
            if let Some(servers) = input["mcp"]["servers"].as_array().filter(|s| !s.is_empty()) {
                let server = json!({"type":"string","enum":servers});
                add(
                    "mcp_list",
                    "List tools on an approved MCP server.",
                    json!({"server":server}),
                    &["server"],
                )?;
                add(
                    "mcp_call",
                    "Call a configured MCP tool with approval.",
                    json!({"server":server,"tool":text,"arguments":{"type":"object"}}),
                    &["server", "tool", "arguments"],
                )?;
            }
        }
    }
    let left = input["tasks_left"].as_u64().unwrap_or_default();
    if left > 0
        && policy != "read"
        && let Some(names) = input["tools"].as_array().filter(|a| !a.is_empty())
    {
        let item = object(
            json!({"tool":{"type":"string","enum":names},"instruction":text}),
            &["tool", "instruction"],
        );
        add(
            "delegate",
            "Start independent sessions for the requested tasks. Give a brief user-facing introduction in reply.",
            json!({"reply":text,"tasks":{"type":"array","items":item,"minItems":1,"maxItems":left.min(3)}}),
            &["reply", "tasks"],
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
