//! Native Rust PreToolUse hook (`rway hook pre-tool-use --format <claude|agy|codex|json>`).
//!
//! Replaces the legacy external `python3 .../claude-code-background.py` script with a single
//! zero-Python, fail-open binary implementation sharing `crate::hosts` as the single source
//! of truth for host detection and wire protocols.

use crate::common::*;
use crate::hosts::{detect_host_with, DetectedHost, HookFormat, HostId};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::env;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

const AGY_MAX_BG_WAIT_MS: i64 = 2000;

const SEPARATORS: &[&str] = &[";", "&&", "||", "|", "&", "(", ")", "|&", ";;"];

const COMMAND_START: &[&str] = &[
    ";", "&&", "||", "|", "&", "(", ")", "|&", ";;", "!", "do", "then", "else", "elif", "if",
    "until", "while", "{", "time", "sudo", "exec", "xargs", "watch", "timeout", "$(",
];

const PGREP_ARG_OPTIONS: &[&str] = &[
    "-u",
    "-U",
    "-g",
    "-G",
    "-P",
    "-s",
    "-t",
    "-F",
    "-d",
    "--uid",
    "--euid",
    "--group",
    "--pgroup",
    "--parent",
    "--session",
    "--terminal",
    "--pidfile",
    "--delimiter",
    "--signal",
    "--ns",
    "--nslist",
    "--older",
    "--cgroup",
];

const GIT_GLOBAL_ARG_OPTS: &[&str] = &[
    "-C",
    "-c",
    "--git-dir",
    "--work-tree",
    "--namespace",
    "--super-prefix",
    "--exec-path",
    "--config-env",
    "--list-cmds",
];

const REPACK_ARG_OPTS: &[&str] = &[
    "--window",
    "--window-memory",
    "--depth",
    "--threads",
    "--max-pack-size",
    "--max-cruft-size",
    "--filter",
    "--keep-pack",
    "--geometric",
    "-g",
    "--expire-to",
    "--filter-to",
];

const PREFIX_KEYWORDS: &[&str] = &[
    "!", "do", "then", "else", "elif", "if", "until", "while", "{", "time", "exec", "command",
    "sudo",
];

const DELEGATE_RUN_ARTIFACTS: &[&str] = &[
    "exit_code",
    "result.md",
    "summary.json",
    "events.jsonl",
    "meta.json",
    "changes.json",
    ".waiting",
    ".delivered",
    "accept.log",
];

const BUILD_WORDS: &[&str] = &[
    "cargo",
    "pnpm",
    "npm",
    "npx",
    "yarn",
    "xtask",
    "make",
    "vitest",
    "playwright",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreToolDecision {
    Allow { guard: Option<&'static str> },
    Deny { reason: String },
}

fn self_match_reason(call: &str) -> String {
    format!(
        "`{call}` also matches the shell running this command: its command line contains the \
pattern, so a wait loop never ends and pkill kills its own shell. Anchor the pattern to \
the program (`pgrep -f '^python3 .*serve.py'`), or match the process name without -f \
(`pgrep -x cargo`). To wait for a background command, do not poll: its completion \
notification arrives by itself; otherwise wait on a PID (`tail --pid=$pid -f /dev/null`) \
or a marker line in a log file."
    )
}

fn prune_reason(call: &str, cli: &str) -> String {
    format!(
        "`{call}` immediately deletes unreachable Git objects that uncleaned {cli} runs depend on \
(needed by diff/apply); pinned refs under `refs/delegate/` make plain `git gc` safe, and \
to clear git's `run 'git prune'` notice you can just remove `.git/gc.log` instead."
    )
}

fn poll_reason(host: HostId, cli: &str) -> String {
    match host {
        HostId::Agy => format!(
            "不要在前台用 while/until + sleep 轮询 {cli} 输出或 run 目录；请改用 \
`{cli} wait --any` 配合 `run_command` 的 `WaitMsBeforeAsync: 500, IsDaemon: false` 放后台等自动唤醒。\
 Do not poll {cli} output or run directories in a foreground while/until sleep loop; \
run `{cli} wait --any` alone with `run_command` (`WaitMsBeforeAsync: 500, IsDaemon: false`) \
so Reactive Wakeup notifies you on completion."
        ),
        HostId::Codex => format!(
            "不要用 while/until + sleep 轮询 {cli} 输出或 run 目录；Codex 下请直接前台分段跑 \
`{cli} wait --any --max 5m`（到期后再续挂）。\
 Do not poll {cli} output or run directories in a while/until sleep loop; \
in Codex run `{cli} wait --any --max 5m` in the foreground and rerun if still running."
        ),
        HostId::Claude | HostId::Pi => format!(
            "不要在前台用 while/until + sleep 轮询 {cli} 输出或 run 目录；请改用 \
`{cli} wait --any` 配合 Bash 工具的 `run_in_background: true` 放后台等完成通知。\
 Do not poll {cli} output or run directories in a foreground while/until sleep loop; \
run `{cli} wait --any` with `run_in_background: true` to be notified on completion."
        ),
    }
}

fn capped_build_reason(host: HostId, call: &str, cli: &str) -> String {
    match host {
        HostId::Agy => format!(
            "`{call}` 给编译/测试命令套了前台 timeout。cargo、pnpm 这类命令可能要排队等别的构建释放锁，\
要等多久无法预估，时限一到就杀掉一个健康的等待，只能重跑。去掉 timeout，用 run_command 的 \
WaitMsBeforeAsync: 500, IsDaemon: false 放后台运行（结束会自动唤醒），重的构建用 `{cli} lane '<命令>'` 排队。 / \
`{call}` wraps a build/test command in a foreground timeout. cargo/pnpm may queue behind another \
build's lock for an unpredictable time; the timeout kills a healthy wait and forces a rerun. Drop \
the timeout and run it with run_command (WaitMsBeforeAsync: 500, IsDaemon: false) so Reactive \
Wakeup notifies you on exit; queue heavy builds with `{cli} lane '<cmd>'`."
        ),
        HostId::Codex => format!(
            "`{call}` 给编译/测试命令套了前台 timeout。cargo、pnpm 这类命令可能要排队等别的构建释放锁，\
要等多久无法预估，时限一到就杀掉一个健康的等待，只能重跑。去掉 timeout，重的构建用 `{cli} lane '<命令>'` 排队。 / \
`{call}` wraps a build/test command in timeout. cargo/pnpm may queue behind another \
build's lock for an unpredictable time; the timeout kills a healthy wait and forces a rerun. Drop \
the timeout and queue heavy builds with `{cli} lane '<cmd>'`."
        ),
        HostId::Claude | HostId::Pi => format!(
            "`{call}` 给编译/测试命令套了前台 timeout。cargo、pnpm 这类命令可能要排队等别的构建释放锁，\
要等多久无法预估，时限一到就杀掉一个健康的等待，只能重跑。去掉 timeout，用 Bash 的 \
run_in_background: true 运行（结束会通知），重的构建用 `{cli} lane '<命令>'` 排队。 / \
`{call}` wraps a build/test command in a foreground timeout. cargo/pnpm may queue behind another \
build's lock for an unpredictable time; the timeout kills a healthy wait and forces a rerun. Drop \
the timeout and run it with run_in_background: true (you are notified on exit); queue heavy builds \
with `{cli} lane '<cmd>'`."
        ),
    }
}

fn blocking_wait_reason(host: HostId, wait_command: &str, mixed: bool, cli: &str) -> String {
    match host {
        HostId::Agy => {
            if mixed {
                format!(
                    "把 wait 单独作为一条后台命令发出：{wait_command}\
（run_command 设 WaitMsBeforeAsync: 500, IsDaemon: false）；其余部分另发一条。"
                )
            } else {
                format!(
                    "{cli} wait/run/reply --wait blocks until colleagues finish. Rerun the same \
command alone with run_command WaitMsBeforeAsync: 500, IsDaemon: false; the \
system wakes you automatically when it exits (Reactive Wakeup), or after 50 \
minutes with a progress glance. Use start (or reply without --wait) to launch, \
then one background wait."
                )
            }
        }
        _ => {
            if mixed {
                format!("把 wait 单独作为一条后台命令发出：{wait_command}；其余部分另发一条。")
            } else {
                format!(
                    "{cli} wait/run/reply --wait blocks until colleagues finish. Rerun the same \
command with the Bash tool's run_in_background: true; you are notified when it \
exits, so keep working meanwhile; it returns on completion or after 50 minutes with a progress glance, \
then rerun the printed command. Use start (or reply without --wait) to launch, then one background wait. \
To look at each run as it finishes, run `{cli} wait --stream` under the Monitor tool (one notification per run), \
or run `{cli} wait --any` in the background and repeat it after each notification."
                )
            }
        }
    }
}

fn is_word_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_assignment(tok: &str) -> bool {
    let Some((key, _)) = tok.split_once('=') else {
        return false;
    };
    let bytes = key.as_bytes();
    !bytes.is_empty()
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes[1..].iter().all(|&b| is_word_char(b))
}

fn is_invoke_token(tok: &str) -> bool {
    if matches!(tok, "rway" | "delegate" | "$D" | "${D}") {
        return true;
    }
    if tok.chars().any(char::is_whitespace) {
        return false;
    }
    tok.ends_with("/bin/rway") || tok.ends_with("/bin/delegate")
}

fn basename(tok: &str) -> &str {
    tok.rsplit('/').next().unwrap_or(tok)
}

fn is_separator(tok: &str) -> bool {
    SEPARATORS.contains(&tok)
}

fn is_command_start_tok(tok: &str) -> bool {
    COMMAND_START.contains(&tok) || tok.ends_with("$(")
}

fn at_command_start(tokens: &[String], i: usize) -> bool {
    let mut j = i;
    while j > 0 {
        let prev = tokens[j - 1].as_str();
        if prev == "env" || is_assignment(prev) {
            j -= 1;
            continue;
        }
        return is_command_start_tok(prev);
    }
    true
}

fn is_separator_end(tok: &str) -> bool {
    is_command_start_tok(tok) || tok.ends_with(';')
}

fn token_at_start(tokens: &[String], i: usize) -> bool {
    let mut j = i;
    while j > 0 {
        let prev = tokens[j - 1].as_str();
        if prev == "env" || is_assignment(prev) {
            j -= 1;
            continue;
        }
        return is_separator_end(prev);
    }
    true
}

fn is_shell_punct(ch: char) -> bool {
    matches!(ch, '(' | ')' | ';' | '<' | '>' | '|' | '&')
}

/// POSIX shell tokenizer matching Python `shlex.shlex(cmd.replace("\n", " ; "), posix=True, punctuation_chars=True)`
/// with `whitespace_split = True`. Returns `None` on unclosed quotes.
fn shlex_tokenize(command: &str) -> Option<Vec<String>> {
    let normalized = command.replace('\n', " ; ");
    let mut chars = normalized.chars().peekable();
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut in_punct = false;
    let mut quote: Option<char> = None;

    while let Some(ch) = chars.next() {
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    cur.push(ch);
                }
            }
            Some('"') => {
                if ch == '"' {
                    quote = None;
                } else if ch == '\\' {
                    if let Some(&nxt) = chars.peek() {
                        if matches!(nxt, '"' | '\\' | '$' | '`' | '\n') {
                            chars.next();
                            if nxt != '\n' {
                                cur.push(nxt);
                            }
                        } else {
                            cur.push('\\');
                        }
                    } else {
                        cur.push('\\');
                    }
                } else {
                    cur.push(ch);
                }
            }
            Some(_) => unreachable!(),
            None => {
                if ch.is_whitespace() {
                    if in_token {
                        tokens.push(std::mem::take(&mut cur));
                        in_token = false;
                        in_punct = false;
                    }
                } else if ch == '#' && !in_token {
                    // Comment to end of line (newlines were already replaced by " ; ").
                    break;
                } else if ch == '\'' || ch == '"' {
                    if in_punct {
                        tokens.push(std::mem::take(&mut cur));
                        in_punct = false;
                    }
                    quote = Some(ch);
                    in_token = true;
                } else if ch == '\\' {
                    if in_punct {
                        tokens.push(std::mem::take(&mut cur));
                        in_punct = false;
                    }
                    if let Some(nxt) = chars.next() {
                        cur.push(nxt);
                        in_token = true;
                    }
                } else if is_shell_punct(ch) {
                    if in_token && !in_punct {
                        tokens.push(std::mem::take(&mut cur));
                    }
                    cur.push(ch);
                    in_token = true;
                    in_punct = true;
                } else {
                    if in_punct {
                        tokens.push(std::mem::take(&mut cur));
                        in_punct = false;
                    }
                    cur.push(ch);
                    in_token = true;
                }
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    if in_token {
        tokens.push(cur);
    }
    Some(tokens)
}

/// POSIX shell word splitter matching Python `shlex.split(segment, comments=True)`.
fn shlex_split_words(segment: &str) -> Option<Vec<String>> {
    let mut chars = segment.chars().peekable();
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;

    while let Some(ch) = chars.next() {
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    cur.push(ch);
                }
            }
            Some('"') => {
                if ch == '"' {
                    quote = None;
                } else if ch == '\\' {
                    if let Some(&nxt) = chars.peek() {
                        if matches!(nxt, '"' | '\\' | '$' | '`' | '\n') {
                            chars.next();
                            if nxt != '\n' {
                                cur.push(nxt);
                            }
                        } else {
                            cur.push('\\');
                        }
                    } else {
                        cur.push('\\');
                    }
                } else {
                    cur.push(ch);
                }
            }
            Some(_) => unreachable!(),
            None => {
                if ch.is_whitespace() {
                    if in_token {
                        tokens.push(std::mem::take(&mut cur));
                        in_token = false;
                    }
                } else if ch == '#' && !in_token {
                    // Comment to end of line.
                    for c in chars.by_ref() {
                        if c == '\n' {
                            break;
                        }
                    }
                } else if ch == '\'' || ch == '"' {
                    quote = Some(ch);
                    in_token = true;
                } else if ch == '\\' {
                    if let Some(nxt) = chars.next() {
                        cur.push(nxt);
                        in_token = true;
                    }
                } else {
                    cur.push(ch);
                    in_token = true;
                }
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    if in_token {
        tokens.push(cur);
    }
    Some(tokens)
}

fn shlex_quote(tok: &str) -> String {
    if !tok.is_empty()
        && tok.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-')
        })
    {
        return tok.to_string();
    }
    format!("'{}'", tok.replace('\'', "'\"'\"'"))
}

fn shlex_join(args: &[String]) -> String {
    args.iter()
        .map(|a| shlex_quote(a))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Drop here-document bodies: they are data (a prompt, a file being written), not commands.
pub fn strip_heredocs(command: &str) -> String {
    let mut out = Vec::new();
    let mut ends: Vec<String> = Vec::new();
    for line in command.split('\n') {
        if !ends.is_empty() {
            if line.trim() == ends[0] {
                ends.remove(0);
            }
            continue;
        }
        out.push(line);
        let bytes = line.as_bytes();
        let mut i = 0;
        while i + 2 <= bytes.len() {
            if bytes[i] == b'<' && bytes[i + 1] == b'<' {
                if bytes.get(i + 2) == Some(&b'<') {
                    // Here-string `<<<`: skip all consecutive `<`.
                    i += 3;
                    while i < bytes.len() && bytes[i] == b'<' {
                        i += 1;
                    }
                    continue;
                }
                let mut j = i + 2;
                if bytes.get(j) == Some(&b'-') {
                    j += 1;
                }
                while j < bytes.len() && matches!(bytes[j], b' ' | b'\t' | b'\r') {
                    j += 1;
                }
                let q = match bytes.get(j) {
                    Some(&b'\'') => {
                        j += 1;
                        Some(b'\'')
                    }
                    Some(&b'"') => {
                        j += 1;
                        Some(b'"')
                    }
                    _ => None,
                };
                let start = j;
                while j < bytes.len() && is_word_char(bytes[j]) {
                    j += 1;
                }
                if j > start {
                    let closed = match q {
                        Some(qb) => {
                            if bytes.get(j) == Some(&qb) {
                                j += 1;
                                true
                            } else {
                                false
                            }
                        }
                        None => true,
                    };
                    if closed {
                        ends.push(line[start..start + (j - start - usize::from(q.is_some()))].to_string());
                        i = j;
                        continue;
                    }
                }
                i += 2;
            } else {
                i += 1;
            }
        }
    }
    out.join("\n")
}

/// Check 1: Return the first `pgrep -f` / `pkill -f` call whose pattern would match its own shell.
pub fn self_matching_pgrep(command: &str) -> Option<String> {
    let tokens = shlex_tokenize(command)?;
    for (i, token) in tokens.iter().enumerate() {
        let base = basename(token);
        if base != "pgrep" && base != "pkill" {
            continue;
        }
        if i > 0 && !is_command_start_tok(&tokens[i - 1]) {
            continue;
        }
        let mut full = false;
        let mut exact = false;
        let mut pattern: Option<&str> = None;
        let mut j = i + 1;
        while j < tokens.len() && !is_separator(&tokens[j]) {
            let arg = tokens[j].as_str();
            if arg == "--" {
                pattern = tokens.get(j + 1).map(String::as_str);
                break;
            }
            if arg.starts_with("--") {
                let name = arg.split('=').next().unwrap_or(arg);
                full |= name == "--full";
                exact |= name == "--exact";
                j += if PGREP_ARG_OPTIONS.contains(&name) && !arg.contains('=') {
                    2
                } else {
                    1
                };
            } else if arg.starts_with('-') && arg.len() > 1 {
                let flags = &arg[1..];
                full |= flags.contains('f');
                exact |= flags.contains('x');
                j += if PGREP_ARG_OPTIONS.contains(&arg) {
                    2
                } else {
                    1
                };
            } else {
                pattern = Some(arg);
                break;
            }
        }
        if full && !exact {
            if let Some(pat) = pattern {
                if !pat.starts_with('^') {
                    let end = (j + 1).min(tokens.len());
                    return Some(tokens[i..end].join(" "));
                }
            }
        }
    }
    None
}

fn is_immediate_expire(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "now" | "all" | "0" | "0.seconds.ago" | "0 seconds ago"
    )
}

fn expand_tilde_path(raw: &str) -> PathBuf {
    if raw == "~" {
        return crate::common::home();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        let h = crate::common::home();
        if !h.as_os_str().is_empty() {
            return h.join(rest);
        }
    }
    PathBuf::from(raw)
}

fn normalize_join(base: &Path, sub: &str) -> PathBuf {
    let expanded = expand_tilde_path(sub);
    let joined = if expanded.is_absolute() {
        expanded
    } else {
        base.join(expanded)
    };
    let mut out = PathBuf::new();
    for part in joined.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn repo_has_delegate(repo_dir: &Path, git_dir: Option<&str>) -> bool {
    // Fast path: if checking a normal working directory that directly has `.local/run/delegate`,
    // avoid spawning any git subprocess.
    if git_dir.is_none() && repo_dir.join(".local/run/delegate").exists() {
        return true;
    }

    let run_git = |args: &[&str]| -> Option<String> {
        let out = Command::new("git")
            .args(args)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    };

    let (top, common): (Option<PathBuf>, PathBuf) = if let Some(gd_raw) = git_dir {
        let gd = normalize_join(repo_dir, gd_raw);
        let gd_str = gd.to_string_lossy().into_owned();
        let common_out = run_git(&[
            "--git-dir",
            &gd_str,
            "rev-parse",
            "--path-format=absolute",
            "--git-common-dir",
        ]);
        let Some(c) = common_out.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) else {
            return false;
        };
        let top_out = run_git(&[
            "--git-dir",
            &gd_str,
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
        ]);
        let top = top_out
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        (top, PathBuf::from(c))
    } else {
        if !repo_dir.is_dir() {
            return false;
        }
        let d_str = repo_dir.to_string_lossy().into_owned();
        if let Some(out) = run_git(&[
            "-C",
            &d_str,
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-common-dir",
        ]) {
            let lines: Vec<&str> = out.lines().collect();
            if lines.len() >= 2 {
                (Some(PathBuf::from(lines[0])), PathBuf::from(lines[1]))
            } else {
                let Some(c) = run_git(&[
                    "-C",
                    &d_str,
                    "rev-parse",
                    "--path-format=absolute",
                    "--git-common-dir",
                ])
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()) else {
                    return false;
                };
                (None, PathBuf::from(c))
            }
        } else {
            let Some(c) = run_git(&[
                "-C",
                &d_str,
                "rev-parse",
                "--path-format=absolute",
                "--git-common-dir",
            ])
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()) else {
                return false;
            };
            (None, PathBuf::from(c))
        }
    };

    if let Some(ref t) = top {
        if t.join(".local/run/delegate").exists() {
            return true;
        }
    }
    if common.file_name().and_then(|n| n.to_str()) == Some(".git") {
        if let Some(parent) = common.parent() {
            if parent.join(".local/run/delegate").exists() {
                return true;
            }
        }
    }
    let common_str = common.to_string_lossy().into_owned();
    run_git(&[
        "--git-dir",
        &common_str,
        "for-each-ref",
        "--count=1",
        "refs/delegate/",
    ])
    .is_some_and(|s| !s.trim().is_empty())
}

fn is_dangerous_git(subcmd: &str, args: &[String], configs: &HashMap<String, String>) -> bool {
    if subcmd == "help" {
        return false;
    }
    let dd_pos = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let before_dd = &args[..dd_pos];
    if before_dd.iter().any(|a| a == "-h" || a == "--help") {
        return false;
    }
    match subcmd {
        "prune" => {
            for arg in before_dd {
                if arg == "--dry-run"
                    || (arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains('n'))
                {
                    return false;
                }
            }
            true
        }
        "gc" => {
            let mut prune_mode: Option<String> = configs.get("gc.pruneexpire").cloned();
            let mut i = 0;
            while i < before_dd.len() {
                let arg = before_dd[i].as_str();
                if arg == "--no-prune" {
                    prune_mode = Some("no".to_string());
                } else if arg == "--prune" {
                    if i + 1 < before_dd.len() && is_immediate_expire(&before_dd[i + 1]) {
                        prune_mode = Some(before_dd[i + 1].clone());
                        i += 1;
                    } else {
                        prune_mode = Some("default".to_string());
                    }
                } else if let Some(val) = arg.strip_prefix("--prune=") {
                    prune_mode = Some(val.to_string());
                }
                i += 1;
            }
            prune_mode
                .as_deref()
                .is_some_and(|m| m != "no" && is_immediate_expire(m))
        }
        "reflog" => {
            let mut action: Option<&str> = None;
            let mut rest_start = 0;
            for (idx, arg) in args.iter().enumerate() {
                if !arg.starts_with('-') {
                    action = Some(arg.as_str());
                    rest_start = idx + 1;
                    break;
                }
            }
            if action != Some("expire") {
                return false;
            }
            let rest = &args[rest_start..];
            let rest_dd_pos = rest.iter().position(|a| a == "--").unwrap_or(rest.len());
            let rest_dd = &rest[..rest_dd_pos];
            if rest_dd.iter().any(|a| a == "-h" || a == "--help") {
                return false;
            }
            let mut dry_run = false;
            let mut expire_unreachable: Option<String> =
                configs.get("gc.reflogexpireunreachable").cloned();
            let mut i = 0;
            while i < rest_dd.len() {
                let arg = rest_dd[i].as_str();
                if arg == "--dry-run"
                    || (arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains('n'))
                {
                    dry_run = true;
                } else if arg == "--no-dry-run" {
                    dry_run = false;
                } else if arg == "--expire-unreachable" && i + 1 < rest_dd.len() {
                    expire_unreachable = Some(rest_dd[i + 1].clone());
                    i += 1;
                } else if let Some(val) = arg.strip_prefix("--expire-unreachable=") {
                    expire_unreachable = Some(val.to_string());
                } else if arg == "--expire" && i + 1 < rest_dd.len() {
                    i += 1;
                }
                i += 1;
            }
            !dry_run
                && expire_unreachable
                    .as_deref()
                    .is_some_and(is_immediate_expire)
        }
        "repack" => {
            let mut pack_all = false;
            let mut pack_loosen = false;
            let mut delete_redundant = false;
            let mut keep_unreachable = false;
            let mut cruft = false;
            let mut unpack_unreachable: Option<String> = None;
            let mut cruft_expiration: Option<String> = None;
            let mut explicit_prune = false;
            let mut i = 0;
            while i < before_dd.len() {
                let arg = before_dd[i].as_str();
                if arg == "--keep-unreachable" {
                    keep_unreachable = true;
                } else if arg == "--no-keep-unreachable" {
                    keep_unreachable = false;
                } else if arg == "--cruft" {
                    cruft = true;
                } else if arg == "--no-cruft" {
                    cruft = false;
                } else if arg == "--unpack-unreachable" && i + 1 < before_dd.len() {
                    unpack_unreachable = Some(before_dd[i + 1].clone());
                    i += 1;
                } else if let Some(val) = arg.strip_prefix("--unpack-unreachable=") {
                    unpack_unreachable = Some(val.to_string());
                } else if arg == "--no-unpack-unreachable" {
                    unpack_unreachable = None;
                } else if arg == "--cruft-expiration" && i + 1 < before_dd.len() {
                    cruft_expiration = Some(before_dd[i + 1].clone());
                    i += 1;
                } else if let Some(val) = arg.strip_prefix("--cruft-expiration=") {
                    cruft_expiration = Some(val.to_string());
                } else if arg == "--no-cruft-expiration" {
                    cruft_expiration = None;
                } else if arg == "--prune" || arg.starts_with("--prune=") {
                    explicit_prune = true;
                } else if REPACK_ARG_OPTS.contains(&arg) && i + 1 < before_dd.len() {
                    i += 1;
                } else if arg.starts_with('-') && !arg.starts_with("--") && arg.len() > 1 {
                    let flags = &arg[1..];
                    if flags.contains('a') {
                        pack_all = true;
                    }
                    if flags.contains('A') {
                        pack_loosen = true;
                    }
                    if flags.contains('d') {
                        delete_redundant = true;
                    }
                    if flags.contains('k') {
                        keep_unreachable = true;
                    }
                }
                i += 1;
            }
            if explicit_prune {
                return true;
            }
            if !delete_redundant {
                return false;
            }
            if pack_all && !keep_unreachable && !cruft {
                return true;
            }
            if pack_loosen
                && unpack_unreachable
                    .as_deref()
                    .is_some_and(is_immediate_expire)
            {
                return true;
            }
            if cruft
                && cruft_expiration
                    .as_deref()
                    .is_some_and(is_immediate_expire)
            {
                return true;
            }
            false
        }
        _ => false,
    }
}

/// Check 2: Return the first Git command that immediately drops unreachable objects in a delegate repo.
pub fn dangerous_git_prune(command: &str, base_cwd: &Path) -> Option<String> {
    let tokens = shlex_tokenize(command)?;
    let mut segments: Vec<Vec<String>> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    for token in tokens {
        if is_separator(&token) {
            if !current.is_empty() {
                segments.push(std::mem::take(&mut current));
            }
        } else {
            current.push(token);
        }
    }
    if !current.is_empty() {
        segments.push(current);
    }

    let mut current_dir = base_cwd.to_path_buf();
    for seg in &segments {
        let mut idx = 0;
        let mut env_git_dir: Option<String> = None;
        while idx < seg.len() {
            let tok = seg[idx].as_str();
            if PREFIX_KEYWORDS.contains(&tok) {
                idx += 1;
                continue;
            }
            if tok == "env" {
                idx += 1;
                while idx < seg.len() {
                    let a = seg[idx].as_str();
                    if matches!(a, "-u" | "--unset" | "-C" | "--chdir") && idx + 1 < seg.len() {
                        idx += 2;
                    } else if a == "--" {
                        idx += 1;
                        break;
                    } else if a.starts_with('-') {
                        idx += 1;
                    } else if is_assignment(a) {
                        if let Some(v) = a.strip_prefix("GIT_DIR=") {
                            env_git_dir = Some(v.to_string());
                        }
                        idx += 1;
                    } else {
                        break;
                    }
                }
                continue;
            }
            if is_assignment(tok) {
                if let Some(v) = tok.strip_prefix("GIT_DIR=") {
                    env_git_dir = Some(v.to_string());
                }
                idx += 1;
                continue;
            }
            break;
        }
        if idx >= seg.len() {
            continue;
        }
        let cmd = basename(&seg[idx]);
        if cmd == "cd" {
            for arg in &seg[idx + 1..] {
                if matches!(arg.as_str(), "-L" | "-P" | "--") {
                    continue;
                }
                if !arg.is_empty() && arg != "-" && !arg.starts_with('$') {
                    current_dir = normalize_join(&current_dir, arg);
                }
                break;
            }
            continue;
        }
        if cmd == "sh" || cmd == "bash" {
            for k in (idx + 1)..seg.len().saturating_sub(1) {
                if matches!(seg[k].as_str(), "-c" | "-lc" | "-ec" | "-xc") {
                    if let Some(nested) = dangerous_git_prune(&seg[k + 1], &current_dir) {
                        return Some(nested);
                    }
                    break;
                }
            }
            continue;
        }
        if cmd != "git" {
            continue;
        }
        let mut repo_dir = current_dir.clone();
        let mut git_dir = env_git_dir;
        let mut configs: HashMap<String, String> = HashMap::new();
        let mut j = idx + 1;
        while j < seg.len() && seg[j].starts_with('-') {
            let opt = seg[j].as_str();
            if opt == "-C" && j + 1 < seg.len() {
                repo_dir = normalize_join(&repo_dir, &seg[j + 1]);
                j += 2;
            } else if opt == "-c" && j + 1 < seg.len() {
                if let Some((k, v)) = seg[j + 1].split_once('=') {
                    configs.insert(k.trim().to_ascii_lowercase(), v.to_string());
                }
                j += 2;
            } else if opt == "--git-dir" && j + 1 < seg.len() {
                git_dir = Some(seg[j + 1].clone());
                j += 2;
            } else if let Some(val) = opt.strip_prefix("--git-dir=") {
                git_dir = Some(val.to_string());
                j += 1;
            } else if GIT_GLOBAL_ARG_OPTS.contains(&opt) && j + 1 < seg.len() {
                j += 2;
            } else {
                j += 1;
            }
        }
        if j >= seg.len() {
            continue;
        }
        let subcmd = seg[j].as_str();
        let subargs = &seg[j + 1..];
        if is_dangerous_git(subcmd, subargs, &configs)
            && repo_has_delegate(&repo_dir, git_dir.as_deref())
        {
            return Some(seg[idx..].join(" "));
        }
    }
    None
}

/// Check 3: Find foreground blocking `rway`/`delegate` `wait`/`run`/`reply --wait` calls.
pub fn blocking_calls(command: &str) -> (Vec<String>, bool) {
    let Some(tokens) = shlex_tokenize(command) else {
        return (Vec::new(), false);
    };
    let mut calls: Vec<String> = Vec::new();
    let mut spans: Vec<(usize, usize)> = Vec::new();

    for (i, token) in tokens.iter().enumerate() {
        if basename(token) == "ssh" && (i == 0 || is_command_start_tok(&tokens[i - 1])) {
            let mut end = i + 1;
            while end < tokens.len() && !is_separator(&tokens[end]) {
                end += 1;
            }
            if end > i + 2 {
                let (nested, _) = blocking_calls(&tokens[end - 1]);
                if !nested.is_empty() {
                    calls.extend(nested);
                    spans.push((i, end));
                }
            }
        }
        if !is_invoke_token(token) {
            continue;
        }
        if !at_command_start(&tokens, i) {
            continue;
        }
        let mut end = i + 1;
        while end < tokens.len() && !is_separator(&tokens[end]) {
            end += 1;
        }
        let argv = &tokens[i + 1..end];
        if argv.is_empty() {
            continue;
        }
        let subcommand = argv[0].as_str();
        let raw_args = &argv[1..];
        let filtered_args: Vec<&str> = if subcommand == "reply" {
            let mut positional = 0usize;
            let mut options = Vec::new();
            let mut skip = false;
            for arg in raw_args {
                let a = arg.as_str();
                if skip {
                    skip = false;
                    continue;
                }
                if a.starts_with('-') && positional < 2 {
                    options.push(a);
                    skip = matches!(
                        a,
                        "--prompt-file"
                            | "--tier"
                            | "--model"
                            | "--thinking"
                            | "--timeout"
                            | "--accept"
                            | "--accept-also"
                            | "--accept-timeout"
                            | "--over-limit"
                            | "--max-answer"
                            | "--evidence"
                            | "--evidence-timeout"
                    );
                } else {
                    positional += 1;
                    if positional == 2 {
                        break;
                    }
                }
            }
            options
        } else {
            raw_args.iter().map(String::as_str).collect()
        };

        if filtered_args.iter().any(|&a| a == "--help" || a == "-h") {
            continue;
        }
        let is_blocking = matches!(subcommand, "wait" | "run")
            || (subcommand == "reply" && filtered_args.contains(&"--wait"));
        if !is_blocking {
            continue;
        }
        calls.push(format!("{token} {}", shlex_join(argv)));
        spans.push((i, end));
    }

    let mixed = if let Some(&(first_start, first_end)) = spans.first() {
        let before_tokens: Vec<&str> = tokens[..first_start]
            .iter()
            .map(String::as_str)
            .filter(|t| !is_separator(t))
            .collect();
        let after_has_any = tokens[first_end..]
            .iter()
            .any(|t| !is_separator(t));
        let only_env_prefix = before_tokens
            .iter()
            .all(|&t| t == "env" || is_assignment(t));
        after_has_any || !only_env_prefix
    } else {
        false
    };
    (calls, mixed)
}

fn has_run_id(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() < 16 {
        return false;
    }
    for i in 0..=bytes.len() - 16 {
        if i > 0 && bytes[i - 1] != b'/' {
            continue;
        }
        if bytes[i] == b'2'
            && bytes[i + 1] == b'0'
            && bytes[i + 2..i + 8].iter().all(u8::is_ascii_digit)
            && bytes[i + 8] == b'-'
            && bytes[i + 9..i + 15].iter().all(u8::is_ascii_digit)
            && bytes[i + 15] == b'-'
        {
            return true;
        }
    }
    false
}

fn extract_var_refs(tok: &str) -> Vec<&str> {
    let mut vars = Vec::new();
    let bytes = tok.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            let mut j = i + 1;
            let braced = bytes.get(j) == Some(&b'{');
            if braced {
                j += 1;
            }
            let start = j;
            if j < bytes.len() && (bytes[j].is_ascii_alphabetic() || bytes[j] == b'_') {
                j += 1;
                while j < bytes.len() && is_word_char(bytes[j]) {
                    j += 1;
                }
                vars.push(&tok[start..j]);
                if braced && bytes.get(j) == Some(&b'}') {
                    j += 1;
                }
                i = j;
                continue;
            }
        }
        i += 1;
    }
    vars
}

fn is_bounded_retry_loop(loop_tokens: &[String]) -> bool {
    let mut has_bound = loop_tokens
        .iter()
        .any(|tok| matches!(tok.as_str(), "-lt" | "-le" | "-gt" | "-ge"));
    let mut has_update = false;
    let mut in_arith = false;
    for (idx, tok) in loop_tokens.iter().enumerate() {
        let t = tok.as_str();
        if t == "((" || t == "$((" || t.ends_with("((") {
            in_arith = true;
            continue;
        }
        if in_arith {
            if t.contains('<') || t.contains('>') {
                has_bound = true;
            }
            if t.contains("++")
                || t.contains("--")
                || t.contains("+=")
                || t.contains("-=")
                || t.contains('+')
                || t.contains('-')
            {
                has_update = true;
            }
            if t.starts_with("))") || t.contains("))") {
                in_arith = false;
            }
            continue;
        }
        if matches!(basename(t), "let" | "expr") && token_at_start(loop_tokens, idx) {
            has_update = true;
        }
        if t.contains("++") || t.contains("--") || t.contains("+=") || t.contains("-=") {
            has_update = true;
        }
        if t.ends_with("=$") && loop_tokens.get(idx + 1).is_some_and(|n| n == "((") {
            has_update = true;
        }
    }
    has_bound && has_update
}

fn targets_delegate(loop_tokens: &[String], env_vars: &HashMap<String, String>) -> bool {
    let mut expanded: Vec<&str> = loop_tokens.iter().map(String::as_str).collect();
    for tok in loop_tokens {
        for var in extract_var_refs(tok) {
            if let Some(val) = env_vars.get(var) {
                expanded.push(val.as_str());
            }
        }
    }
    for (idx, tok) in loop_tokens.iter().enumerate() {
        if token_at_start(loop_tokens, idx)
            && (is_invoke_token(tok) || matches!(tok.as_str(), "rway" | "delegate"))
        {
            return true;
        }
    }
    let mut has_run_id_hit = false;
    let mut has_delegate_word = false;
    let mut has_artifact = false;
    for tok in expanded {
        if [
            ".local/run/delegate",
            ".local/run/pi",
            "DELEGATE_RUNS",
            ".cache/delegate",
            "supervisor.lock",
            "HANDOFF.md",
            "/delegate/",
        ]
        .iter()
        .any(|m| tok.contains(m))
        {
            return true;
        }
        if has_run_id(tok) {
            has_run_id_hit = true;
        }
        let lower = tok.to_ascii_lowercase();
        if lower.contains("delegate") || lower.contains("rway") {
            has_delegate_word = true;
        }
        if DELEGATE_RUN_ARTIFACTS.iter().any(|art| tok.contains(art)) {
            has_artifact = true;
        }
    }
    has_artifact && (has_run_id_hit || has_delegate_word)
}

/// Check 4a: Foreground `while`/`until` + `sleep` loop polling delegate output or run dirs.
pub fn foreground_delegate_poll(command: &str) -> Option<String> {
    let tokens = shlex_tokenize(command)?;
    let mut env_vars: HashMap<String, String> = HashMap::new();
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i].as_str();
        if token_at_start(&tokens, i) && is_assignment(tok) {
            if let Some((k, v)) = tok.split_once('=') {
                env_vars.insert(k.to_string(), v.to_string());
            }
            i += 1;
            continue;
        }
        if token_at_start(&tokens, i) && matches!(basename(tok), "sh" | "bash") {
            let mut j = i + 1;
            while j < tokens.len() && !is_separator(&tokens[j]) {
                if matches!(tokens[j].as_str(), "-c" | "-lc" | "-ec" | "-xc")
                    && j + 1 < tokens.len()
                {
                    if let Some(nested) = foreground_delegate_poll(&tokens[j + 1]) {
                        return Some(nested);
                    }
                    break;
                }
                j += 1;
            }
            i += 1;
            continue;
        }
        if matches!(tok, "while" | "until") && token_at_start(&tokens, i) {
            let mut depth = 1usize;
            let mut do_idx: Option<usize> = None;
            let mut done_idx: Option<usize> = None;
            let mut j = i + 1;
            while j < tokens.len() {
                let t = tokens[j].as_str();
                if matches!(t, "while" | "until" | "for" | "select") && token_at_start(&tokens, j) {
                    depth += 1;
                } else if t == "do" && depth == 1 && do_idx.is_none() && token_at_start(&tokens, j)
                {
                    do_idx = Some(j);
                } else if t == "done" && token_at_start(&tokens, j) {
                    depth -= 1;
                    if depth == 0 {
                        done_idx = Some(j);
                        break;
                    }
                }
                j += 1;
            }
            if let (Some(_), Some(end)) = (do_idx, done_idx) {
                let loop_tokens = &tokens[i..=end];
                let inner_tokens = &tokens[i + 1..end];
                let has_sleep = inner_tokens
                    .iter()
                    .enumerate()
                    .any(|(k, bt)| basename(bt) == "sleep" && token_at_start(inner_tokens, k));
                if has_sleep
                    && !is_bounded_retry_loop(loop_tokens)
                    && targets_delegate(loop_tokens, &env_vars)
                {
                    let lim = loop_tokens.len().min(12);
                    return Some(loop_tokens[..lim].join(" "));
                }
            }
        }
        i += 1;
    }
    None
}

fn split_build_segments(command: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = command.as_bytes();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if (b == b'&' && bytes.get(i + 1) == Some(&b'&'))
            || (b == b'|' && bytes.get(i + 1) == Some(&b'|'))
        {
            out.push(&command[start..i]);
            i += 2;
            start = i;
        } else if matches!(b, b';' | b'|' | b'&' | b'(' | b'\n') {
            out.push(&command[start..i]);
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }
    out.push(&command[start..]);
    out
}

/// Check 4b: Foreground `timeout N <build>` calls around cargo/pnpm/xtask/rway lane/etc.
pub fn capped_build(command: &str) -> Option<String> {
    for segment in split_build_segments(command) {
        let tokens = shlex_split_words(segment).unwrap_or_else(|| {
            segment
                .split_whitespace()
                .map(str::to_string)
                .collect::<Vec<_>>()
        });
        let mut i = 0;
        while i < tokens.len()
            && (is_assignment(&tokens[i])
                || matches!(tokens[i].as_str(), "env" | "nice" | "time" | "command"))
        {
            i += 1;
        }
        if i >= tokens.len() || basename(&tokens[i]) != "timeout" {
            continue;
        }
        let mut j = i + 1;
        while j < tokens.len() && tokens[j].starts_with('-') {
            j += if matches!(
                tokens[j].as_str(),
                "-s" | "-k" | "--signal" | "--kill-after"
            ) {
                2
            } else {
                1
            };
        }
        j += 1; // duration
        while j < tokens.len() && (is_assignment(&tokens[j]) || tokens[j] == "env") {
            j += 1;
        }
        if j >= tokens.len() {
            continue;
        }
        let word = basename(&tokens[j]);
        let nxt = tokens.get(j + 1).map(String::as_str).unwrap_or("");
        if BUILD_WORDS.contains(&word)
            || (matches!(word, "rway" | "delegate" | "$D" | "${D}") && nxt == "lane")
            || (word.starts_with("python")
                && (nxt.ends_with("gate.sh") || nxt.ends_with("check.py")))
        {
            let end = (j + 2).min(tokens.len());
            return Some(tokens[i..end].join(" "));
        }
    }
    None
}

fn parse_i64_value(val: Option<&Value>) -> Option<i64> {
    match val? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s
            .trim()
            .parse::<i64>()
            .ok()
            .or_else(|| s.trim().parse::<f64>().ok().map(|f| f as i64)),
        _ => None,
    }
}

fn is_truthy(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn env_nonempty_with(get_env: &impl Fn(&str) -> Option<String>, key: &str) -> bool {
    get_env(key).is_some_and(|v| !v.trim().is_empty())
}

fn payload_has_key(payload: &Value, key: &str) -> bool {
    match payload.get(key) {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
        Some(Value::Bool(_) | Value::Number(_)) => true,
    }
}

fn detect_pre_tool_host_with(
    payload: &Value,
    cli_fmt: Option<HookFormat>,
    get_env: impl Fn(&str) -> Option<String>,
) -> Option<(HostId, HookFormat)> {
    // Ignored hosts (Cursor, Kilo) always allow silently with empty stdout, even if --format was passed.
    if matches!(detect_host_with(payload, &get_env), DetectedHost::Ignored(_)) {
        return None;
    }
    let is_codex = payload_has_key(payload, "turn_id")
        || env_nonempty_with(&get_env, "CODEX_THREAD_ID")
        || env_nonempty_with(&get_env, "CODEX_SESSION_ID")
        || env_nonempty_with(&get_env, "CODEX_VERSION");

    if let Some(fmt) = cli_fmt {
        let host = match fmt {
            HookFormat::Claude => HostId::Claude,
            HookFormat::Agy => HostId::Agy,
            HookFormat::Codex => HostId::Codex,
            HookFormat::Json => {
                if payload.get("toolCall").is_some_and(Value::is_object) {
                    HostId::Agy
                } else if is_codex {
                    HostId::Codex
                } else {
                    HostId::Claude
                }
            }
        };
        return Some((host, fmt));
    }

    // Payload shape takes priority over ambient env vars (e.g. a Claude `tool_name: "Bash"`
    // payload must not be misclassified as Agy just because ANTIGRAVITY_AGENT is set in env).
    if payload.get("toolCall").is_some_and(Value::is_object) {
        return Some((HostId::Agy, HookFormat::Agy));
    }
    if is_codex {
        return Some((HostId::Codex, HookFormat::Codex));
    }
    if payload.get("tool_name").and_then(Value::as_str) == Some("Bash")
        || env_nonempty_with(&get_env, "CLAUDE_CODE_SESSION_ID")
    {
        return Some((HostId::Claude, HookFormat::Claude));
    }
    None
}

fn is_colleague_env_with(get_env: impl Fn(&str) -> Option<String>) -> bool {
    if get_env("DELEGATE_AGENT").is_some_and(|v| !v.trim().is_empty()) {
        return true;
    }
    get_env("PI_DELEGATE_ACTIVE")
        .is_some_and(|v| {
            let t = v.trim();
            !t.is_empty() && t != "0" && !t.eq_ignore_ascii_case("false")
        })
}

pub fn evaluate_pre_tool_with(
    payload: &Value,
    host: HostId,
    cwd: &Path,
    cli: &str,
    get_env: impl Fn(&str) -> Option<String>,
) -> PreToolDecision {
    if is_colleague_env_with(&get_env) {
        return PreToolDecision::Allow {
            guard: Some("colleague"),
        };
    }

    let spec = crate::hosts::spec(host);
    let Some(proto) = spec.pre_tool_protocol else {
        return PreToolDecision::Allow { guard: None };
    };

    let (raw_command, is_bg): (String, bool) = if host == HostId::Agy {
        let Some(tool_call) = payload.get("toolCall").and_then(Value::as_object) else {
            return PreToolDecision::Allow { guard: None };
        };
        if tool_call.get("name").and_then(Value::as_str) != Some(proto.tool_name) {
            return PreToolDecision::Allow { guard: None };
        }
        let tool_args = tool_call.get("args").and_then(Value::as_object);
        let cmd = tool_args
            .and_then(|a| a.get("CommandLine"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let wait_ms = parse_i64_value(tool_args.and_then(|a| a.get("WaitMsBeforeAsync")));
        let is_daemon = is_truthy(tool_args.and_then(|a| a.get("IsDaemon")));
        let bg = wait_ms.is_some_and(|ms| ms <= AGY_MAX_BG_WAIT_MS) && !is_daemon;
        (cmd, bg)
    } else {
        if payload.get("tool_name").and_then(Value::as_str) != Some(proto.tool_name) {
            return PreToolDecision::Allow { guard: None };
        }
        let tool_input = payload.get("tool_input").and_then(Value::as_object);
        let cmd = tool_input
            .and_then(|a| a.get("command"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let bg = if spec.capabilities.bg_wakes_controller {
            is_truthy(tool_input.and_then(|a| a.get("run_in_background")))
        } else {
            false
        };
        (cmd, bg)
    };

    let command = strip_heredocs(&raw_command);

    if let Some(call) = self_matching_pgrep(&command) {
        return PreToolDecision::Deny {
            reason: self_match_reason(&call),
        };
    }

    if let Some(prune_call) = dangerous_git_prune(&command, cwd) {
        return PreToolDecision::Deny {
            reason: prune_reason(&prune_call, cli),
        };
    }

    if !spec.capabilities.bg_wakes_controller {
        if let Some(capped) = capped_build(&command) {
            return PreToolDecision::Deny {
                reason: capped_build_reason(host, &capped, cli),
            };
        }
        if foreground_delegate_poll(&command).is_some() {
            return PreToolDecision::Deny {
                reason: poll_reason(host, cli),
            };
        }
        return PreToolDecision::Allow { guard: None };
    }

    if host == HostId::Agy {
        let (calls, mixed) = blocking_calls(&command);
        if let Some(wait_command) = calls.first() {
            if mixed {
                return PreToolDecision::Deny {
                    reason: blocking_wait_reason(HostId::Agy, wait_command, true, cli),
                };
            }
            if !is_bg {
                return PreToolDecision::Deny {
                    reason: blocking_wait_reason(HostId::Agy, wait_command, false, cli),
                };
            }
            return PreToolDecision::Allow { guard: None };
        }
        if !is_bg {
            if let Some(capped) = capped_build(&command) {
                return PreToolDecision::Deny {
                    reason: capped_build_reason(HostId::Agy, &capped, cli),
                };
            }
            if foreground_delegate_poll(&command).is_some() {
                return PreToolDecision::Deny {
                    reason: poll_reason(HostId::Agy, cli),
                };
            }
        }
        return PreToolDecision::Allow { guard: None };
    }

    // Claude Code
    if is_bg {
        return PreToolDecision::Allow { guard: None };
    }
    if let Some(capped) = capped_build(&command) {
        return PreToolDecision::Deny {
            reason: capped_build_reason(HostId::Claude, &capped, cli),
        };
    }
    if foreground_delegate_poll(&command).is_some() {
        return PreToolDecision::Deny {
            reason: poll_reason(HostId::Claude, cli),
        };
    }
    let (calls, mixed) = blocking_calls(&command);
    if let Some(wait_command) = calls.first() {
        return PreToolDecision::Deny {
            reason: blocking_wait_reason(HostId::Claude, wait_command, mixed, cli),
        };
    }
    PreToolDecision::Allow { guard: None }
}

pub fn render_pre_tool_decision(format: HookFormat, decision: &PreToolDecision) -> Option<String> {
    match decision {
        PreToolDecision::Allow { guard } => match format {
            HookFormat::Claude | HookFormat::Codex => None,
            HookFormat::Agy => Some(r#"{"decision":"allow"}"#.to_string()),
            HookFormat::Json => {
                let mut doc = json!({
                    "decision": "allow",
                    "reason": "",
                });
                if let Some(g) = guard {
                    doc["guard"] = json!(g);
                }
                Some(doc.to_string())
            }
        },
        PreToolDecision::Deny { reason } => match format {
            HookFormat::Agy | HookFormat::Json => Some(
                json!({
                    "decision": "deny",
                    "reason": reason,
                })
                .to_string(),
            ),
            HookFormat::Claude | HookFormat::Codex => Some(
                json!({
                    "hookSpecificOutput": {
                        "hookEventName": "PreToolUse",
                        "permissionDecision": "deny",
                        "permissionDecisionReason": reason,
                    }
                })
                .to_string(),
            ),
        },
    }
}

fn emit_allow_for(cli_fmt: Option<HookFormat>, guard: Option<&'static str>) {
    if let Some(fmt) = cli_fmt {
        if let Some(line) = render_pre_tool_decision(fmt, &PreToolDecision::Allow { guard }) {
            println!("{line}");
        }
    }
}

/// CLI entrypoint for `rway hook pre-tool-use [--format claude|agy|codex|json] [--cwd PATH] [--json]`.
pub fn pre_tool_cmd(args: &[String]) -> Res<i32> {
    let mut cli_fmt: Option<HookFormat> = None;
    let mut cwd_override: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let (key, inline) = a
            .split_once('=')
            .map_or((a.as_str(), None), |(k, v)| (k, Some(v)));
        match key {
            "--format" => {
                let raw = match inline {
                    Some(v) => v.to_string(),
                    None => {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or("argument --format: expected claude|agy|codex|json")?
                    }
                };
                cli_fmt = Some(HookFormat::parse(&raw).ok_or_else(|| {
                    format!("invalid --format '{raw}' (expected: claude, agy, codex, json)")
                })?);
            }
            "--cwd" => {
                let raw = match inline {
                    Some(v) => v.to_string(),
                    None => {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or("argument --cwd: expected a path")?
                    }
                };
                cwd_override = Some(raw);
            }
            "--json" => cli_fmt = Some(HookFormat::Json),
            _ => {
                return Err(unrecognized_arg(
                    a,
                    &["--format", "--cwd", "--json"],
                    "delegate hook pre-tool-use [--format claude|agy|codex|json] [--cwd PATH] [--json]",
                ));
            }
        }
        i += 1;
    }

    // Drain stdin completely as raw bytes; any I/O error, non-UTF8, empty input, or malformed JSON
    // fails open cleanly with exit code 0.
    let mut raw_bytes = Vec::new();
    if io::stdin().read_to_end(&mut raw_bytes).is_err() {
        emit_allow_for(cli_fmt, Some("io_error"));
        return Ok(0);
    }
    let Ok(stdin_str) = String::from_utf8(raw_bytes) else {
        emit_allow_for(cli_fmt, Some("invalid_payload"));
        return Ok(0);
    };
    let trimmed = stdin_str.trim();
    if trimmed.is_empty() {
        emit_allow_for(cli_fmt, Some("empty_payload"));
        return Ok(0);
    }
    let payload: Value = match serde_json::from_str::<Value>(trimmed) {
        Ok(v) if v.is_object() => v,
        _ => {
            emit_allow_for(cli_fmt, Some("invalid_payload"));
            return Ok(0);
        }
    };

    let get_env = |k: &str| env::var(k).ok();
    let Some((host, render_fmt)) = detect_pre_tool_host_with(&payload, cli_fmt, get_env) else {
        // Ignored / unrecognized host (e.g. Cursor, Kilo): silent empty allow.
        return Ok(0);
    };

    let cwd = cwd_override
        .or_else(|| {
            let p = s(&payload, "cwd").trim();
            (!p.is_empty()).then(|| p.to_string())
        })
        .map(PathBuf::from)
        .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    let decision = evaluate_pre_tool_with(&payload, host, &cwd, crate::common::cli_name(), get_env);
    if let Some(line) = render_pre_tool_decision(render_fmt, &decision) {
        println!("{line}");
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn self_matching_pgrep_and_pkill_rules() {
        for cmd in [
            "until [ -x out/bench ] || ! pgrep -f \"bench\" >/dev/null; do sleep 3; done",
            "while pgrep -af cargo; do sleep 5; done",
            "n=$(pgrep -fc serve.py)",
            "/usr/bin/pkill -f 'until \\[ -x /tmp'",
            "pgrep --full -u zji worker",
            "pgrep -f '[w]orker'",
            "sleep 1\npgrep -f worker",
        ] {
            assert!(self_matching_pgrep(cmd).is_some(), "expected deny: {cmd}");
        }
        for cmd in [
            "pgrep -f '^python3 .*serve.py'",
            "pgrep -x cargo",
            "pgrep cargo",
            "pgrep -fx \"python3 a.py\"",
            "pkill -9 -f ^node",
            "git commit -m \"pgrep -f loops never end\"",
            "rg -n 'pgrep -f' docs",
            "echo pgrep -f x",
        ] {
            assert!(self_matching_pgrep(cmd).is_none(), "expected allow: {cmd}");
        }
        assert!(self_matching_pgrep(&strip_heredocs("cat > notes.md <<'EOF'\npgrep -f x\nEOF")).is_none());
    }

    #[test]
    fn blocking_calls_and_reply_body_isolation() {
        for cmd in [
            "~/.claude/skills/delegate/bin/delegate wait --max 9m",
            "~/.claude/skills/rway/bin/rway wait --max 9m",
            "rway wait --any",
            "delegate wait --any",
            "$D run --accept \"make check\" \"x\"",
            "${D} reply impl --wait \"fix\"",
            "ssh h \"~/s/bin/rway wait r1\"",
            "$D run --help; $D wait",
            "DELEGATE_REMOTE=0 /skills/rway/bin/rway wait --any",
            "cd /repo && env A=1 B=2 $D wait job",
        ] {
            let (calls, _) = blocking_calls(cmd);
            assert!(!calls.is_empty(), "expected blocking: {cmd}");
        }
        for cmd in [
            "$D start --read-only \"x\"",
            "$D reply impl \"more\"",
            "$D status; $D result r",
            "$D wait --help",
            "$D reply job 'compose up -d --wait please'",
            "$D reply job 'example: /skills/rway/bin/rway wait'",
            "git commit -m \"a bare rway wait now collects only this session\"",
            "echo \"/skills/rway/bin/rway wait\"",
        ] {
            let (calls, _) = blocking_calls(cmd);
            assert!(calls.is_empty(), "expected non-blocking: {cmd}");
        }
        let (calls, mixed) = blocking_calls("$D wait --any & python3 analyze.py");
        assert_eq!(calls.len(), 1);
        assert!(mixed);
        let (_, pure_mixed) = blocking_calls("D=/bin/rway; $D wait --any");
        assert!(!pure_mixed);
    }

    #[test]
    fn foreground_poll_and_capped_build_rules() {
        for cmd in [
            "until [ -f .local/run/delegate/20261122-112300-task/exit_code ]; do sleep 5; done",
            "while $D status | grep -q running; do sleep 5; done",
            "while rway status r1 | grep -q running; do sleep 3; done",
            "RUN=.local/run/delegate/r1; until [ -f \"$RUN/exit_code\" ]; do sleep 5; done",
            "bash -c 'until [ -f .local/run/delegate/r1/exit_code ]; do sleep 5; done'",
        ] {
            assert!(foreground_delegate_poll(cmd).is_some(), "expected poll deny: {cmd}");
        }
        for cmd in [
            "i=0; while [ $i -lt 5 ]; do $D status | grep -q delivered && break; i=$((i+1)); sleep 1; done",
            "n=0; while ((n < 3)); do rway status r1 && break; ((n++)); sleep 1; done",
            "until curl -sf http://127.0.0.1:8080/health; do sleep 1; done",
        ] {
            assert!(foreground_delegate_poll(cmd).is_none(), "expected poll allow: {cmd}");
        }
        for cmd in [
            "timeout 110 cargo xtask docs-audit 2>&1 | tail -1",
            "cd /r && timeout 170 pnpm exec vitest run a.ts",
            "timeout -k 5 300 cargo test -p x",
            "timeout 900 rway lane 'pnpm check:web'",
            "timeout 900 delegate lane 'pnpm check:web'",
        ] {
            assert!(capped_build(cmd).is_some(), "expected capped_build deny: {cmd}");
        }
        for cmd in [
            "timeout 20 rway status",
            "timeout 3000 git fetch",
            "cargo build -p x",
        ] {
            assert!(capped_build(cmd).is_none(), "expected capped_build allow: {cmd}");
        }
    }

    #[test]
    fn evaluate_respects_delegate_agent_and_dynamic_cli_name() {
        let cwd = Path::new(".");
        let payload = json!({
            "toolCall": {
                "name": "run_command",
                "args": {
                    "CommandLine": "timeout 60 cargo test",
                    "WaitMsBeforeAsync": 5000,
                }
            }
        });
        let deny = evaluate_pre_tool_with(&payload, HostId::Agy, cwd, "rway", no_env);
        match deny {
            PreToolDecision::Deny { reason } => {
                assert!(reason.contains("rway lane"), "{reason}");
                assert!(!reason.contains("delegate lane"), "{reason}");
            }
            other => panic!("expected deny, got {other:?}"),
        }

        // DELEGATE_AGENT=1 immediately allows even for pgrep -f / wait / timeout!
        let pgrep_payload = json!({
            "toolCall": {
                "name": "run_command",
                "args": {
                    "CommandLine": "pgrep -f worker",
                    "WaitMsBeforeAsync": 5000,
                }
            }
        });
        let allow_col = evaluate_pre_tool_with(&pgrep_payload, HostId::Agy, cwd, "rway", |k| {
            (k == "DELEGATE_AGENT").then(|| "1".to_string())
        });
        assert_eq!(
            allow_col,
            PreToolDecision::Allow {
                guard: Some("colleague")
            }
        );
    }

    #[test]
    fn render_pre_tool_matches_host_protocols() {
        let allow = PreToolDecision::Allow { guard: None };
        assert_eq!(render_pre_tool_decision(HookFormat::Claude, &allow), None);
        assert_eq!(render_pre_tool_decision(HookFormat::Codex, &allow), None);
        assert_eq!(
            render_pre_tool_decision(HookFormat::Agy, &allow).as_deref(),
            Some(r#"{"decision":"allow"}"#)
        );
        let j: Value = serde_json::from_str(
            &render_pre_tool_decision(HookFormat::Json, &allow).unwrap(),
        )
        .unwrap();
        assert_eq!(j["decision"], "allow");

        let deny = PreToolDecision::Deny {
            reason: "blocked".to_string(),
        };
        let c: Value = serde_json::from_str(
            &render_pre_tool_decision(HookFormat::Claude, &deny).unwrap(),
        )
        .unwrap();
        assert_eq!(c["hookSpecificOutput"]["permissionDecision"], "deny");
        assert_eq!(c["hookSpecificOutput"]["permissionDecisionReason"], "blocked");

        let a: Value = serde_json::from_str(
            &render_pre_tool_decision(HookFormat::Agy, &deny).unwrap(),
        )
        .unwrap();
        assert_eq!(a["decision"], "deny");
        assert_eq!(a["reason"], "blocked");
    }

    #[test]
    fn detect_host_prefers_claude_bash_payload_even_with_antigravity_env() {
        let claude_bash = json!({
            "tool_name": "Bash",
            "tool_input": {"command": "rway wait"}
        });
        assert_eq!(
            detect_pre_tool_host_with(&claude_bash, None, |k| {
                (k == "ANTIGRAVITY_AGENT").then(|| "1".to_string())
            }),
            Some((HostId::Claude, HookFormat::Claude))
        );
    }
}
