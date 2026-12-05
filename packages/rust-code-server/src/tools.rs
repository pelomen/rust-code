use regex::{Regex, RegexBuilder};
use rust_code_core::llm::ToolSpec;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

pub fn specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "read",
            description: "Read a file or list a directory. Returns text with 1-based line numbers; directories return one entry per line with a trailing `/` for subdirectories.",
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File or directory to read (absolute, or relative to the working directory)" },
                    "offset": { "type": "integer", "description": "Line or entry to start reading from (1-based)" },
                    "limit": { "type": "integer", "description": "Maximum number of lines/entries to read (default 2000, capped)" },
                },
                "required": ["path"],
            }),
        },
        ToolSpec {
            name: "write",
            description: "Write (create or overwrite) a text file; parent directories are created automatically.",
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to the file to write to" },
                    "content": { "type": "string", "description": "Content to write to the file" },
                },
                "required": ["path", "content"],
            }),
        },
        ToolSpec {
            name: "edit",
            description: "Replace exact text in a file. oldString must appear exactly once unless replaceAll is true.",
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File to edit" },
                    "oldString": { "type": "string", "description": "Exact text to find and replace" },
                    "newString": { "type": "string", "description": "Text to replace oldString with (must differ from oldString)" },
                    "replaceAll": { "type": "boolean", "description": "Replace every occurrence instead of requiring uniqueness" },
                },
                "required": ["path", "oldString", "newString"],
            }),
        },
        ToolSpec {
            name: "bash",
            description: "Execute a shell command with PowerShell on Windows (or /bin/sh elsewhere) and return combined output. Long commands can set a timeout in milliseconds.",
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Shell command string to execute" },
                    "workdir": { "type": "string", "description": "Working directory; defaults to the session directory" },
                    "timeout": { "type": "integer", "description": "Kill the command after this many milliseconds (default 120000, max 600000)" },
                },
                "required": ["command"],
            }),
        },
        ToolSpec {
            name: "glob",
            description: "Find files by glob pattern (e.g. **/*.ts). Returns matching paths relative to the search directory, most recent first.",
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Glob pattern to match files against" },
                    "path": { "type": "string", "description": "Directory to search. Defaults to the working directory." },
                },
                "required": ["pattern"],
            }),
        },
        ToolSpec {
            name: "grep",
            description: "Search file contents with a regular expression. Returns path:line:text matches, capped at 200.",
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Regular expression to match in file contents" },
                    "path": { "type": "string", "description": "Directory or file to search; defaults to the working directory" },
                    "include": { "type": "string", "description": "Glob to filter file names, e.g. *.rs" },
                },
                "required": ["pattern"],
            }),
        },
        ToolSpec {
            name: "webfetch",
            description: "Fetch a URL and return its text content (up to 200 KB).",
            parameters: json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "http(s) URL to fetch" },
                },
                "required": ["url"],
            }),
        },
    ]
}

const MAX_BYTES: usize = 180_000;
const SKIP_DIRS: &[&str] = &[".git", "node_modules", "target", "dist", "build", ".venv", "__pycache__", ".next", ".svelte-kit", "out"];
const WALK_LIMIT: usize = 40_000;

fn resolve(root: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        root.join(p)
    }
}

fn mtime_secs(path: &Path) -> u64 {
    path.metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn truncate(mut text: String) -> String {
    if text.len() > MAX_BYTES {
        // Trim on a char boundary and note the cut for the model.
        let mut end = MAX_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str("\n… output truncated …");
    }
    text
}

fn is_probably_binary(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(8000)].contains(&0)
}

fn read_text(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    if is_probably_binary(&bytes) {
        return Err(format!("{} appears to be a binary file ({} bytes)", path.display(), bytes.len()));
    }
    Ok(String::from_utf8_lossy(&bytes).to_string())
}

/// Entries collected by a bounded walk; `rel` is slash-separated and relative to `root`.
fn walk(root: &Path, include_hidden: bool, visit: &mut impl FnMut(&Path, &str, bool)) {
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut seen = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        if depth > 14 || seen >= WALK_LIMIT {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        let mut names: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        names.sort();
        for path in names {
            if seen >= WALK_LIMIT {
                return;
            }
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let is_dir = path.is_dir();
            if is_dir {
                if SKIP_DIRS.contains(&name) || (name.starts_with('.') && !include_hidden) {
                    continue;
                }
                stack.push((path.clone(), depth + 1));
            } else if name.starts_with('.') && !include_hidden {
                continue;
            }
            seen += 1;
            let rel = path
                .strip_prefix(root)
                .map(|r| r.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| path.to_string_lossy().replace('\\', "/"));
            visit(&path, &rel, is_dir);
        }
    }
}

fn glob_to_regex(pattern: &str) -> Result<Regex, String> {
    let mut out = String::from("^");
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                if i + 1 < chars.len() && chars[i + 1] == '*' {
                    // `**/` matches any depth including zero.
                    if i + 2 < chars.len() && chars[i + 2] == '/' {
                        out.push_str("(?:.*/)?");
                        i += 3;
                        continue;
                    }
                    out.push_str(".*");
                    i += 2;
                    continue;
                }
                out.push_str("[^/]*");
            }
            '?' => out.push('.'),
            '.' | '+' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '^' | '$' => {
                out.push('\\');
                out.push(chars[i]);
            }
            c => out.push(c),
        }
        i += 1;
    }
    out.push('$');
    RegexBuilder::new(&out)
        .size_limit(512 * 1024)
        .dfa_size_limit(512 * 1024)
        .build()
        .map_err(|e| e.to_string())
}

fn tool_read(root: &Path, args: &Value) -> (String, bool) {
    let Some(raw) = args.get("path").and_then(Value::as_str) else {
        return ("read requires a path".into(), true);
    };
    let path = resolve(root, raw);
    let offset = args.get("offset").and_then(Value::as_i64).unwrap_or(1).max(1) as usize;
    let limit = args.get("limit").and_then(Value::as_i64).unwrap_or(2000).clamp(1, 2000) as usize;
    if path.is_dir() {
        let mut entries: Vec<(String, bool, u64)> = Vec::new();
        let Ok(read) = std::fs::read_dir(&path) else {
            return (format!("Cannot list {}", path.display()), true);
        };
        for e in read.flatten() {
            let is_dir = e.path().is_dir();
            let name = e.file_name().to_string_lossy().to_string();
            entries.push((name, is_dir, mtime_secs(&e.path())));
            if entries.len() > 2000 {
                break;
            }
        }
        entries.sort_by(|a, b| b.2.cmp(&a.2));
        let total = entries.len();
        let page: Vec<String> = entries
            .into_iter()
            .skip(offset - 1)
            .take(limit)
            .map(|(name, is_dir, _)| if is_dir { format!("{name}/") } else { name })
            .collect();
        return (format!("{raw}\n{}", page.join("\n") + if total > offset - 1 + limit { "\n… more entries …" } else { "" }), false);
    }
    match read_text(&path) {
        Ok(text) => {
            let lines: Vec<&str> = text.split('\n').collect();
            let start = offset - 1;
            let end = start + limit;
            let slice: Vec<String> = lines[start.min(lines.len())..end.min(lines.len())]
                .iter()
                .enumerate()
                .map(|(i, l)| format!("{}: {}", start + i + 1, l.trim_end_matches('\r')))
                .collect();
            let shown_from = start + 1;
            let shown_to = end.min(lines.len());
            (truncate(format!("Read file {}, lines {shown_from}-{shown_to}\n{}", raw, slice.join("\n"))), false)
        }
        Err(err) => (err, true),
    }
}

fn tool_write(root: &Path, args: &Value) -> (String, bool) {
    let (Some(raw), Some(content)) = (
        args.get("path").and_then(Value::as_str),
        args.get("content").and_then(Value::as_str),
    ) else {
        return ("write requires path and content".into(), true);
    };
    let path = resolve(root, raw);
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return (format!("Cannot create {}: {e}", parent.display()), true);
        }
    }
    match std::fs::write(&path, content) {
        Ok(_) => (format!("Wrote {} bytes to {}", content.len(), path.display()), false),
        Err(e) => (format!("Cannot write {}: {e}", path.display()), true),
    }
}

fn tool_edit(root: &Path, args: &Value) -> (String, bool) {
    let (Some(raw), Some(old), Some(new)) = (
        args.get("path").and_then(Value::as_str),
        args.get("oldString").and_then(Value::as_str),
        args.get("newString").and_then(Value::as_str),
    ) else {
        return ("edit requires path, oldString and newString".into(), true);
    };
    if old == new {
        return ("oldString and newString must differ".into(), true);
    }
    let replace_all = args.get("replaceAll").and_then(Value::as_bool).unwrap_or(false);
    let path = resolve(root, raw);
    let text = match read_text(&path) {
        Ok(t) => t,
        Err(e) => return (e, true),
    };
    let count = text.matches(old).count();
    if count == 0 {
        return (format!("oldString not found in {}", path.display()), true);
    }
    if count > 1 && !replace_all {
        return (format!("oldString matches {count} times; add more context or set replaceAll"), true);
    }
    let updated = if replace_all {
        text.replace(old, new)
    } else {
        text.replacen(old, new, 1)
    };
    match std::fs::write(&path, updated) {
        Ok(_) => (format!("Edited {}: {count} occurrence(s) replaced", path.display()), false),
        Err(e) => (format!("Cannot write {}: {e}", path.display()), true),
    }
}

fn tool_glob(root: &Path, args: &Value) -> (String, bool) {
    let Some(pattern) = args.get("pattern").and_then(Value::as_str) else {
        return ("glob requires pattern".into(), true);
    };
    let re = match glob_to_regex(pattern) {
        Ok(re) => re,
        Err(e) => return (format!("bad pattern: {e}"), true),
    };
    let base = match args.get("path").and_then(Value::as_str) {
        Some(p) => resolve(root, p),
        None => root.to_path_buf(),
    };
    let mut hits: Vec<(String, u64)> = Vec::new();
    walk(&base, false, &mut |path, rel, is_dir| {
        if is_dir {
            return;
        }
        // Bare patterns like `*.ts` should also match nested files.
        let bare = !pattern.contains('/') && !pattern.contains('\\');
        let file_name = Path::new(rel).file_name().and_then(|n| n.to_str()).unwrap_or("");
        if re.is_match(rel) || (bare && re.is_match(file_name)) {
            hits.push((rel.to_string(), mtime_secs(path)));
        }
    });
    hits.sort_by(|a, b| b.1.cmp(&a.1));
    hits.truncate(200);
    if hits.is_empty() {
        return (format!("No files matched {pattern} under {}", base.display()), false);
    }
    (hits.into_iter().map(|(p, _)| p).collect::<Vec<_>>().join("\n"), false)
}

fn tool_grep(root: &Path, args: &Value) -> (String, bool) {
    let Some(pattern) = args.get("pattern").and_then(Value::as_str) else {
        return ("grep requires pattern".into(), true);
    };
    let re = match RegexBuilder::new(pattern)
        .size_limit(1024 * 1024)
        .dfa_size_limit(1024 * 1024)
        .build()
    {
        Ok(re) => re,
        Err(e) => return (format!("invalid regex: {e}"), true),
    };
    let include = args.get("include").and_then(Value::as_str).map(glob_to_regex).transpose();
    let include = match include {
        Ok(re) => re,
        Err(e) => return (format!("bad include glob: {e}"), true),
    };
    let base = match args.get("path").and_then(Value::as_str) {
        Some(p) => resolve(root, p),
        None => root.to_path_buf(),
    };
    let mut hits: Vec<String> = Vec::new();
    let mut visit = |path: &Path, rel: &str, is_dir: bool| {
        if is_dir || hits.len() >= 200 {
            return;
        }
        if let Some(re) = &include {
            let file_name = Path::new(rel).file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !re.is_match(file_name) {
                return;
            }
        }
        let Ok(text) = read_text(path) else { return };
        for (i, line) in text.lines().enumerate() {
            if line.len() > 2000 {
                continue;
            }
            if re.is_match(line) {
                hits.push(format!("{rel}:{}:{}", i + 1, line.trim()));
                if hits.len() >= 200 {
                    return;
                }
            }
        }
    };
    if base.is_file() {
        let rel = base.to_string_lossy().replace('\\', "/");
        visit(&base, &rel, false);
    } else {
        walk(&base, false, &mut visit);
    }
    let out = hits.join("\n");
    if out.is_empty() {
        return (format!("No matches for {pattern} under {}", base.display()), false);
    }
    (truncate(out), false)
}

async fn tool_shell(
    _http: &reqwest::Client,
    root: &Path,
    args: &Value,
    cancel: &Arc<AtomicBool>,
) -> (String, bool) {
    let Some(command) = args.get("command").and_then(Value::as_str) else {
        return ("shell requires command".into(), true);
    };
    let workdir = match args.get("workdir").and_then(Value::as_str) {
        Some(w) => resolve(root, w),
        None => root.to_path_buf(),
    };
    let timeout_ms = args.get("timeout").and_then(Value::as_i64).unwrap_or(120_000).clamp(1_000, 600_000) as u64;

    let mut cmd = if cfg!(windows) {
        let mut c = tokio::process::Command::new("powershell.exe");
        c.args(["-NoProfile", "-NonInteractive", "-Command", command]);
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            c.creation_flags(CREATE_NO_WINDOW);
        }
        c
    } else {
        let mut c = tokio::process::Command::new("/bin/sh");
        c.arg("-c").arg(command);
        c
    };
    cmd.current_dir(&workdir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => return (format!("Cannot start command: {e}"), true),
    };
    let stdout = child.stdout.take().expect("piped");
    let stderr = child.stderr.take().expect("piped");
    let out_task = tokio::spawn(read_lossy(stdout));
    let err_task = tokio::spawn(read_lossy(stderr));
    let status = tokio::select! {
        status = child.wait() => status,
        _ = tokio::time::sleep(Duration::from_millis(timeout_ms)) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            let (out, err) = join_outputs(out_task, err_task).await;
            return (format!("Command timed out after {timeout_ms} ms and was killed.\n{out}{err}"), true);
        }
        _ = poll_cancel(Arc::clone(cancel)) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            let (out, err) = join_outputs(out_task, err_task).await;
            return (format!("Command interrupted by user.\n{out}{err}"), true);
        }
    };
    let (out, err) = join_outputs(out_task, err_task).await;
    let mut text = out;
    if !err.trim().is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&err);
    }
    let code = status.map(|s| s.code().unwrap_or(-1)).unwrap_or(-1);
    let body = if text.trim().is_empty() {
        format!("(no output, exit code {code})")
    } else {
        format!("exit code: {code}\n{text}")
    };
    // A non-zero exit is model-visible data; only spawn/timeout/interrupt failures are tool errors.
    (truncate(body), false)
}

async fn read_lossy<R>(mut reader: R) -> String
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    use tokio::io::AsyncReadExt;
    let mut buf = Vec::new();
    let _ = reader.read_to_end(&mut buf).await;
    String::from_utf8_lossy(&buf).to_string()
}

async fn join_outputs(
    out: tokio::task::JoinHandle<String>,
    err: tokio::task::JoinHandle<String>,
) -> (String, String) {
    (out.await.unwrap_or_default(), err.await.unwrap_or_default())
}

async fn poll_cancel(cancel: Arc<AtomicBool>) {
    while !cancel.load(Ordering::Relaxed) {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn tool_webfetch(http: &reqwest::Client, args: &Value) -> (String, bool) {
    let Some(url) = args.get("url").and_then(Value::as_str) else {
        return ("webfetch requires url".into(), true);
    };
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return ("only http(s) URLs are allowed".into(), true);
    }
    match http.get(url).send().await {
        Ok(resp) => match resp.text().await {
            Ok(text) => (truncate(text), false),
            Err(e) => (format!("Cannot decode body: {e}"), true),
        },
        Err(e) => (format!("Fetch failed: {e}"), true),
    }
}

pub async fn execute(
    http: &reqwest::Client,
    name: &str,
    args: &Value,
    root: &Path,
    cancel: &Arc<AtomicBool>,
) -> (String, bool) {
    if cancel.load(Ordering::Relaxed) {
        return ("interrupted".into(), true);
    }
    match name {
        "read" => tool_read(root, args),
        "write" => tool_write(root, args),
        "edit" => tool_edit(root, args),
        "glob" => tool_glob(root, args),
        "grep" => tool_grep(root, args),
        "bash" | "shell" => tool_shell(http, root, args, cancel).await,
        "webfetch" => tool_webfetch(http, args).await,
        other => (format!("Unknown tool: {other}"), true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    fn tmpdir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rust-code-tools-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn read_numbers_lines_and_respects_offset() {
        let dir = tmpdir("read");
        std::fs::write(dir.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        let (out, err) = tool_read(&dir, &json!({ "path": "a.txt" }));
        assert!(!err);
        assert!(out.contains("1: one") && out.contains("3: three"), "{out}");
        let (out, _) = tool_read(&dir, &json!({ "path": "a.txt", "offset": 2, "limit": 1 }));
        assert!(out.contains("2: two") && !out.contains("1: one"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn edit_requires_unique_match_unless_replace_all() {
        let dir = tmpdir("edit");
        std::fs::write(dir.join("b.txt"), "x x x").unwrap();
        let (out, err) = tool_edit(&dir, &json!({ "path": "b.txt", "oldString": "x", "newString": "y" }));
        assert!(err && out.contains("3 times"), "{out}");
        let (out, err) = tool_edit(
            &dir,
            &json!({ "path": "b.txt", "oldString": "x x", "newString": "y", "replaceAll": true }),
        );
        assert!(!err, "{out}");
        assert_eq!(std::fs::read_to_string(dir.join("b.txt")).unwrap(), "y x");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn glob_matches_nested_and_plain_patterns() {
        let dir = tmpdir("glob");
        std::fs::create_dir_all(dir.join("src\\deep")).unwrap();
        std::fs::write(dir.join("src\\deep\\x.ts"), "1").unwrap();
        std::fs::write(dir.join("top.ts"), "1").unwrap();
        std::fs::write(dir.join("skip.log"), "1").unwrap();
        let (out, _) = tool_glob(&dir, &json!({ "pattern": "**/*.ts" }));
        assert!(out.contains("src/deep/x.ts") && out.contains("top.ts") && !out.contains("skip.log"), "{out}");
        let (out, _) = tool_glob(&dir, &json!({ "pattern": "*.ts" }));
        assert!(out.contains("top.ts"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn grep_finds_with_line_numbers_and_include_filter() {
        let dir = tmpdir("grep");
        std::fs::write(dir.join("a.rs"), "hello world\nsecond\n").unwrap();
        std::fs::write(dir.join("b.txt"), "hello txt\n").unwrap();
        let (out, _) = tool_grep(&dir, &json!({ "pattern": "hello", "include": "*.rs" }));
        assert_eq!(out.trim(), "a.rs:1:hello world");
        let (out, _) = tool_grep(&dir, &json!({ "pattern": "^second$" }));
        assert_eq!(out.trim(), "a.rs:2:second");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn glob_to_regex_escapes_dots() {
        let re = glob_to_regex("*.txt").unwrap();
        assert!(re.is_match("a.txt") && !re.is_match("aXtxt") && !re.is_match("d/a.txt"));
        let re = glob_to_regex("**/a.txt").unwrap();
        assert!(re.is_match("a.txt") && re.is_match("deep/nested/a.txt"));
    }

    #[tokio::test]
    async fn shell_executes_and_reports_exit_code() {
        let http = reqwest::Client::new();
        let dir = std::env::temp_dir();
        let cancel = Arc::new(AtomicBool::new(false));
        let (out, err) = tool_shell(&http, &dir, &json!({ "command": "echo toolstest" }), &cancel).await;
        assert!(!err, "{out}");
        assert!(out.to_lowercase().contains("toolstest"), "{out}");
        let (out, err) = tool_shell(&http, &dir, &json!({ "command": "exit 3" }), &cancel).await;
        assert!(!err, "non-zero exit is data, not a tool error: {out}");
        assert!(out.contains("3"), "{out}");
    }
}
