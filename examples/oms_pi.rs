//! 容器内的 Pi RPC 模拟器。仅在实验工作区生成可重复的分页和流式样本。
#![forbid(unsafe_code)]
use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::{self, BufRead, Write},
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

struct Transcript {
    file: std::fs::File,
    index: usize,
}

impl Transcript {
    fn open(id: &str) -> io::Result<Self> {
        if id.is_empty()
            || id.len() > 80
            || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let root = PathBuf::from("/lab/home/.pi/agent/sessions");
        fs::create_dir_all(&root)?;
        let path = root.join(format!("{id}.jsonl"));
        let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
        if file.metadata()?.len() == 0 {
            writeln!(
                file,
                "{}",
                json!({"type":"session","id":id,"cwd":"/workspace","timestamp":now()})
            )?;
        }
        let index = io::BufReader::new(fs::File::open(path)?)
            .lines()
            .count()
            .saturating_sub(1);
        Ok(Self { file, index })
    }

    fn append(&mut self, role: &str, text: &str) -> io::Result<Value> {
        let parent = format!("m{}", self.index);
        self.index += 1;
        let id = format!("m{}", self.index);
        let msg = json!({"id":id,"role":role,"model":"oms-simulator","content":[{"type":"text","text":text}],"timestamp":now()});
        writeln!(
            self.file,
            "{}",
            json!({"type":"message","id":id,"parentId":parent,"timestamp":now(),"message":msg})
        )?;
        Ok(json!({"type":"message_end","message":msg}))
    }
}

fn main() -> io::Result<()> {
    let args: Vec<_> = std::env::args().collect();
    if args.get(1).is_some_and(|arg| arg == "--seed") {
        for n in [10, 120, 550] {
            let mut t = Transcript::open(&format!("lab-{n}"))?;
            for i in t.index..n {
                if i % 2 == 0 {
                    t.append(
                        "user",
                        &format!("浏览测试 · {n} 条消息 · 第 {} 轮", i / 2 + 1),
                    )?;
                } else {
                    let seq = i + 1;
                    let sample = match seq % 8 {
                        0 => "向上滑动查看历史，再返回会话检查位置。",
                        2 => {
                            "切换到另一会话，检查未读位置是否保持。\n\n- 浏览列表\n- 返回对话\n- 查看最新消息"
                        }
                        4 => "点击代码区域复制，检查长行横向滚动。",
                        _ => {
                            "这条记录包含多行正文。\n\n先停在这段文字，再快速滑动到列表底部。检查滚动、折行和代码块加载是否平稳。"
                        }
                    };
                    t.append(
                        "assistant",
                        &format!("**第 {seq} 条** · Docker 合成记录\n\n{sample}\n\n```rust\nlet sequence = {seq};\n```"),
                    )?;
                }
            }
        }
        return Ok(());
    }
    let id = args
        .windows(2)
        .find(|a| a[0] == "--session")
        .map_or_else(|| format!("lab-{}", now()), |a| a[1].clone());
    let mut t = Transcript::open(&id)?;
    for line in io::stdin().lock().lines() {
        let req: Value = serde_json::from_str(&line?)?;
        let data = match req["type"].as_str().unwrap_or_default() {
            "get_state" => {
                json!({"sessionId":id,"model":{"id":"oms-simulator","provider":"lab"},"thinkingLevel":"off"})
            }
            "get_available_models" => {
                json!({"models":[{"id":"oms-simulator","provider":"lab","name":"Docker 模拟回复"}]})
            }
            "get_available_thinking_levels" => json!({"levels":["off"]}),
            "prompt" => {
                let text = req["message"].as_str().unwrap_or_default();
                println!("{}", t.append("user", text)?);
                println!("{}", json!({"type":"agent_start"}));
                let mut reply = String::new();
                for chunk in [
                    "**Rust 流式演示**\n\n",
                    "已收到消息。",
                    "这是一条本地模拟回复，",
                    "没有调用外部模型。\n\n",
                    "你可以向上滑动，",
                    "观察输出结束时",
                    "阅读位置是否保持稳定。",
                ] {
                    reply.push_str(chunk);
                    println!(
                        "{}",
                        json!({"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":chunk}})
                    );
                    io::stdout().flush()?;
                    std::thread::sleep(Duration::from_millis(220));
                }
                println!("{}", t.append("assistant", &reply)?);
                println!("{}", json!({"type":"agent_end"}));
                continue;
            }
            _ => json!({}),
        };
        println!(
            "{}",
            json!({"type":"response","id":req["id"],"success":true,"data":data})
        );
    }
    Ok(())
}
