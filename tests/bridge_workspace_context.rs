//! 工作区上下文：git 解析、未跟踪预览、nvim 匹配与命令渲染。
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use sidekick_core::bridge::workspace_context::{
    MAX_WORKSPACE_DIFF_BYTES, build_resume_command, choose_str, match_nvim_servers,
    merge_git_workspace, parse_git_numstat, parse_git_porcelain_z, parse_nvim_snapshot,
    render_open_command, render_snapshot_command, synthesize_untracked_diff, vim_single_quote,
};
use sidekick_core::frames::ChangedFile;
use sidekick_core::state::NvimServerRecord;

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_dir(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sk-wsctx-{tag}-{unique}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

#[test]
fn vim_quoting_strips_controls() {
    assert_eq!(vim_single_quote("abc"), "'abc'");
    assert_eq!(vim_single_quote("it's"), "'it''s'");
    assert_eq!(vim_single_quote("a\u{0}b\u{1f}c"), "'abc'");
}

#[test]
fn parses_porcelain_status() {
    let raw =
        b"## main...origin/main\x00 M src/lib.rs\x00?? new file.md\x00R  new.rs\x00old.rs\x00";
    let (branch, files) = parse_git_porcelain_z(raw);
    assert_eq!(branch, "main");
    let paths: Vec<(&str, &str)> = files
        .iter()
        .map(|file| (file.path.as_str(), file.status.as_str()))
        .collect();
    assert_eq!(
        paths,
        vec![("src/lib.rs", "M"), ("new file.md", "??"), ("new.rs", "R")],
        "重命名后的原路径应被吞掉"
    );

    // 无提交提示与空状态。
    let (branch, files) = parse_git_porcelain_z(b"## No commits yet on trunk\x00");
    assert_eq!(branch, "trunk");
    assert!(files.is_empty());
    let (branch, files) = parse_git_porcelain_z(b"## Initial commit on dev\x00");
    assert_eq!(branch, "dev");
    assert!(files.is_empty());
    let (branch, files) = parse_git_porcelain_z(b"");
    assert_eq!(branch, "");
    assert!(files.is_empty());
}

#[test]
fn parses_numstat_accumulating() {
    let mut stats: BTreeMap<String, (i32, i32)> = BTreeMap::new();
    parse_git_numstat(b"10\t2\tsrc/a.rs\n5\t0\tsrc/b.rs\n", &mut stats);
    parse_git_numstat(b"1\t1\tsrc/a.rs\ninvalid\n", &mut stats);
    assert_eq!(stats.get("src/a.rs"), Some(&(11, 3)));
    assert_eq!(stats.get("src/b.rs"), Some(&(5, 0)));
}

#[test]
fn synthesizes_untracked_preview() -> TResult {
    let root = temp_dir("untracked")?;
    std::fs::create_dir_all(root.join("docs"))?;
    std::fs::write(root.join("docs/new.md"), "line one\nline two\n")?;
    std::fs::write(root.join("binary.bin"), [0u8, 1, 2])?;
    std::fs::write(root.join("crlf.txt"), "a\r\nb\r\n")?;
    let cwd = root.to_string_lossy().to_string();

    let (added, diff) = synthesize_untracked_diff(&cwd, "docs/new.md", 12 * 1024);
    assert_eq!(added, 2);
    assert!(diff.starts_with("diff --git a/docs/new.md b/docs/new.md\nnew file mode 100644"));
    assert!(diff.contains("@@ -0,0 +1,2 @@"));
    assert!(diff.contains("+line one\n+line two"));
    assert!(!diff.ends_with('\n'));

    // CRLF 归一。
    let (added, diff) = synthesize_untracked_diff(&cwd, "crlf.txt", 12 * 1024);
    assert_eq!(added, 2);
    assert!(diff.contains("+a\n+b"));

    // 二进制、逃逸、缺失、目录都是空。
    assert_eq!(
        synthesize_untracked_diff(&cwd, "binary.bin", 1024),
        (0, String::new())
    );
    assert_eq!(
        synthesize_untracked_diff(&cwd, "../escape.md", 1024),
        (0, String::new())
    );
    assert_eq!(
        synthesize_untracked_diff(&cwd, "missing.md", 1024),
        (0, String::new())
    );
    assert_eq!(
        synthesize_untracked_diff(&cwd, "docs", 1024),
        (0, String::new())
    );

    // 截断标记。
    let long = "x".repeat(4096);
    std::fs::write(root.join("long.txt"), &long)?;
    let (_, diff) = synthesize_untracked_diff(&cwd, "long.txt", 64);
    assert!(diff.contains("(truncated preview)"));
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn merges_git_workspace() -> TResult {
    let root = temp_dir("merge")?;
    std::fs::write(root.join("untracked.md"), "hello\n")?;
    let cwd = root.to_string_lossy().to_string();
    let mut files = vec![
        ChangedFile {
            path: "src/a.rs".to_owned(),
            status: "M".to_owned(),
            ..Default::default()
        },
        ChangedFile {
            path: "untracked.md".to_owned(),
            status: "??".to_owned(),
            ..Default::default()
        },
    ];
    let mut stats: BTreeMap<String, (i32, i32)> = BTreeMap::new();
    stats.insert("src/a.rs".to_owned(), (7, 3));
    let diff = merge_git_workspace(
        &mut files,
        &stats,
        &cwd,
        true,
        b"unstaged diff\n",
        b"staged diff\n",
    );
    assert_eq!((files[0].added, files[0].removed), (7, 3));
    assert_eq!(files[1].added, 1);
    assert!(diff.contains("unstaged diff"));
    assert!(diff.contains("staged diff"));
    assert!(diff.contains("diff --git a/untracked.md"));

    // 不取 diff 时只填统计。
    let mut files = vec![ChangedFile {
        path: "untracked.md".to_owned(),
        status: "??".to_owned(),
        ..Default::default()
    }];
    let diff = merge_git_workspace(&mut files, &BTreeMap::new(), &cwd, false, b"x", b"y");
    assert_eq!(diff, "");
    assert_eq!(files[0].added, 1);
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn ranks_nvim_servers_by_directory() {
    let record = |server: &str, cwd: &str| NvimServerRecord {
        server: server.to_owned(),
        cwd: cwd.to_owned(),
        pid: 0,
        updated_at: 0,
    };
    let records = vec![
        record("/tmp/nvim.1", "/other"),
        record("/tmp/nvim.2", "/repo/sub"),
        record("/tmp/nvim.3", "/repo"),
        record("/tmp/nvim.4", "/repo"),
        record("", "/repo"),
    ];
    let matched = match_nvim_servers(&records, "/repo/sub/dir");
    assert_eq!(
        matched,
        vec!["/tmp/nvim.2", "/tmp/nvim.3", "/tmp/nvim.4", "/tmp/nvim.1"],
        "精确前缀更长的优先，同目录保持原序"
    );
    assert!(match_nvim_servers(&[], "/repo").is_empty());
}

#[test]
fn resume_commands_match_baseline() {
    assert_eq!(
        build_resume_command("opencode", "", "ses-42"),
        r#"opencode --session "ses-42""#
    );
    assert_eq!(
        build_resume_command("pi", "/repo", "c1"),
        "cd \"/repo\" && pi --session \"c1\""
    );
    assert_eq!(
        build_resume_command("codex", "", "c2"),
        "codex resume \"c2\""
    );
    assert_eq!(
        build_resume_command("claude", "/repo", "c3"),
        "cd \"/repo\" && claude --resume \"c3\""
    );
    assert_eq!(
        build_resume_command("agy", "/repo", "c4"),
        "cd \"/repo\" && agy --conversation \"c4\""
    );
    assert_eq!(
        build_resume_command("antigravity", "/repo", ""),
        "cd \"/repo\" && agy"
    );
    assert_eq!(
        build_resume_command("devin", "/repo", "c5"),
        "cd \"/repo\" && devin --resume \"c5\""
    );
    assert_eq!(
        build_resume_command("omp", "/repo", "c6"),
        "cd \"/repo\" && omp --resume \"c6\""
    );
    assert_eq!(choose_str("  ", "fallback"), "fallback");
    assert_eq!(choose_str(" value ", "fallback"), " value ");
}

#[test]
fn renders_nvim_lua_templates() {
    let snapshot = render_snapshot_command("/repo");
    assert!(snapshot.contains("remote_bridge"));
    assert!(snapshot.contains("'/repo'"));
    let open = render_open_command(r#"{"tool":"pi"}"#);
    assert!(open.contains("remote_bridge"));
    assert!(
        open.contains("'{\"tool\":\"pi\"}'"),
        "JSON 应被单引号包裹：{open}"
    );
}

#[test]
fn parses_nvim_snapshot_payload() -> TResult {
    let raw = br#"{
        "server":"/tmp/nvim.0",
        "cwd":"/repo",
        "file":"src/lib.rs",
        "line":12,
        "col":3,
        "open_buffers":["a","b","c"],
        "diagnostics":[{"file":"a","line":1,"col":2,"severity":"warn","message":"m","source":"lua"}]
    }"#;
    let snapshot = parse_nvim_snapshot(raw)?;
    assert_eq!(snapshot.server, "/tmp/nvim.0");
    assert_eq!(snapshot.file, "src/lib.rs");
    assert_eq!((snapshot.line, snapshot.col), (12, 3));
    assert_eq!(snapshot.open_buffers, vec!["a", "b", "c"]);
    assert_eq!(snapshot.diagnostics.len(), 1);
    assert_eq!(snapshot.diagnostics[0].severity, "warn");

    // 缺字段给默认值。
    let empty = parse_nvim_snapshot(b"{}")?;
    assert!(empty.open_buffers.is_empty());
    assert_eq!(empty.line, 0);
    assert!(parse_nvim_snapshot(b"not json").is_err());

    // diff 上限常量可被引用。
    assert_eq!(MAX_WORKSPACE_DIFF_BYTES, 192 * 1024);
    Ok(())
}
