//! 白名单解析。一个有序 Column，按钮只引用纯文本和本表单的绑定，禁止函数与外链。
use super::{ACTION, Error, Result};
use crate::frames::{RuntimeQuestion, RuntimeRequestOption};
use serde_json::{Value, json};
use std::collections::HashMap;

pub(super) struct Layout {
    pub title: String,
    pub questions: Vec<RuntimeQuestion>,
    pub events: HashMap<String, String>,
}

fn invalid() -> Error {
    Error::invalid("invalid A2UI layout, component or binding")
}

pub(super) fn keys(node: &Value, allowed: &[&str]) -> Result<()> {
    if node
        .as_object()
        .is_some_and(|map| map.keys().all(|k| allowed.contains(&k.as_str())))
    {
        Ok(())
    } else {
        Err(invalid())
    }
}

fn string(node: &Value, limit: usize) -> Result<&str> {
    node.as_str()
        .filter(|s| !s.trim().is_empty() && s.len() <= limit)
        .ok_or_else(invalid)
}

fn id(node: &Value) -> Result<&str> {
    let s = string(node, 48)?;
    if !s.starts_with(|c: char| c.is_ascii_alphabetic())
        || !s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
    {
        return Err(invalid());
    }
    Ok(s)
}

fn text(node: &Value) -> Result<&str> {
    keys(node, &["component", "id", "text", "variant"])?;
    if node["component"] != "Text"
        || node
            .get("variant")
            .is_some_and(|v| !matches!(v.as_str(), Some("h2" | "body" | "caption")))
    {
        return Err(invalid());
    }
    string(&node["text"], 2048)
}

fn field(node: &Value, name: &str) -> Result<RuntimeQuestion> {
    let mut q = RuntimeQuestion {
        id: name.into(),
        question: string(&node["label"], 256)?.into(),
        ..Default::default()
    };
    if node["value"] != json!({"path":format!("/{name}")}) {
        return Err(invalid());
    }
    if node["component"] == "TextField" {
        keys(node, &["component", "id", "label", "value"])?;
        q.allow_custom_answer = true;
    } else {
        keys(
            node,
            &["component", "id", "label", "value", "options", "variant"],
        )?;
        q.multi_select = match node.get("variant").map(Value::as_str) {
            None | Some(Some("mutuallyExclusive")) => false,
            Some(Some("multipleSelection")) => true,
            _ => return Err(invalid()),
        };
        for opt in node["options"]
            .as_array()
            .filter(|a| (1..=24).contains(&a.len()))
            .ok_or_else(invalid)?
        {
            keys(opt, &["value", "label"])?;
            let value = string(&opt["value"], 96)?;
            if q.options.iter().any(|x| x.id == value) {
                return Err(invalid());
            }
            q.options.push(RuntimeRequestOption {
                id: value.into(),
                label: string(&opt["label"], 256)?.into(),
                ..Default::default()
            });
        }
    }
    Ok(q)
}

pub(super) fn parse(components: &Value) -> Result<Layout> {
    let mut nodes = HashMap::new();
    for node in components
        .as_array()
        .filter(|a| a.len() <= 64)
        .ok_or_else(invalid)?
    {
        if nodes.insert(id(&node["id"])?, node).is_some() {
            return Err(invalid());
        }
    }
    let root = nodes.remove("root").ok_or_else(invalid)?;
    keys(root, &["id", "component", "children"])?;
    if root["component"] != "Column" {
        return Err(invalid());
    }
    let mut layout = Layout {
        title: String::new(),
        questions: Vec::new(),
        events: HashMap::new(),
    };
    let mut context = serde_json::Map::new();
    let mut actions = RuntimeQuestion {
        id: ACTION.into(),
        question: "Action".into(),
        ..Default::default()
    };
    for child in root["children"].as_array().ok_or_else(invalid)? {
        let key = id(child)?;
        let node = nodes.remove(key).ok_or_else(invalid)?;
        match node["component"].as_str() {
            Some("Button") if actions.options.len() < 4 => {
                keys(node, &["id", "component", "child", "action"])?;
                let label = text(nodes.remove(id(&node["child"])?).ok_or_else(invalid)?)?;
                let action = &node["action"];
                keys(action, &["event"])?;
                let event = &action["event"];
                keys(event, &["name", "context"])?;
                if label.len() > 96 || event["context"].as_object() != Some(&context) {
                    return Err(invalid());
                }
                layout.events.insert(key.into(), id(&event["name"])?.into());
                actions.options.push(RuntimeRequestOption {
                    id: key.into(),
                    label: label.into(),
                    ..Default::default()
                });
            }
            _ if !actions.options.is_empty() => return Err(invalid()),
            Some("Text") => {
                let t = text(node)?;
                if layout.title.is_empty() {
                    layout.title = t.chars().take(100).collect();
                }
            }
            Some("Divider") => keys(node, &["component", "id"])?,
            Some("ChoicePicker" | "TextField") if layout.questions.len() < 12 => {
                layout.questions.push(field(node, key)?);
                context.insert(key.to_owned(), node["value"].clone());
            }
            _ => return Err(invalid()),
        }
    }
    if !nodes.is_empty() || actions.options.is_empty() || layout.title.is_empty() {
        return Err(invalid());
    }
    actions.question = layout.title.clone();
    layout.questions.push(actions);
    Ok(layout)
}
