//! OpenAI Codex CLI (`codex`) as a colleague: models registered as `codex/<id>` run there.
//!
//! Same contract as Pi and agy: full access in the run's working tree (read-only runs work in
//! a snapshot), prompt on stdin (`-`), JSONL events on stdout (`--json`), one thread per run
//! that `reply` and `drain_pi_appends` continue via `codex exec --color never resume <thread_id> -`.
use crate::common::*;
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

pub const BIN: &str = "codex";
const PREFIX: &str = "codex/";

/// Whether a registered model id (`provider/id`) runs on Codex.
pub fn is_codex(model: &str) -> bool {
    model.starts_with(PREFIX)
}

/// Codex's model id without the registry prefix.
pub fn model_id(model: &str) -> &str {
    model.strip_prefix(PREFIX).unwrap_or(model)
}

/// Map `rway` thinking levels to Codex `model_reasoning_effort`.
/// Bundled Codex models start at `"low"` (no `"off"` / `"none"` / `"minimal"`), so
/// `off`, `minimal`, and `low` all map to `"low"`.
pub fn effort(thinking: &str) -> Option<&'static str> {
    match thinking {
        "" => None,
        "off" | "minimal" | "low" => Some("low"),
        "medium" => Some("medium"),
        "high" => Some("high"),
        "xhigh" => Some("xhigh"),
        _ => Some("max"),
    }
}

/// Build the `codex exec` or `codex exec --color never resume` command line.
///
/// Clap invariants verified on `codex-cli 0.177.3`:
/// - `resume` does not accept `--color`; `--color never` MUST appear between `exec` and `resume`.
/// - `-i <path>` MUST appear before `--skip-git-repo-check` so clap's multi-value option
///   cannot greedily consume `<session_id>` or `-`.
/// - `--disable shell_snapshot` avoids `~/.codex/shell_snapshots/*.sh` litter and prevents
///   Codex from overriding `BASH_ENV`.
pub fn command(meta: &Value, thread_id: Option<&str>) -> Vec<String> {
    let resuming = thread_id.filter(|id| !id.is_empty());
    let mut a = if resuming.is_some() {
        vec![
            BIN.to_string(),
            "exec".into(),
            "--color".into(),
            "never".into(),
            "resume".into(),
            "--json".into(),
            "--disable".into(),
            "hooks".into(),
            "--disable".into(),
            "shell_snapshot".into(),
            "--dangerously-bypass-approvals-and-sandbox".into(),
        ]
    } else {
        let mut v = vec![
            BIN.to_string(),
            "exec".into(),
            "--json".into(),
            "--color".into(),
            "never".into(),
            "--disable".into(),
            "hooks".into(),
            "--disable".into(),
            "shell_snapshot".into(),
            "--dangerously-bypass-approvals-and-sandbox".into(),
        ];
        let wd = s(meta, "workdir");
        if !wd.is_empty() {
            v.extend(["-C".into(), wd.into()]);
        }
        v
    };

    let model = model_id(s(meta, "model"));
    if !model.is_empty() {
        a.extend(["-m".into(), model.into()]);
    }
    if let Some(level) = effort(s(meta, "thinking")) {
        a.extend(["-c".into(), format!("model_reasoning_effort=\"{level}\"")]);
    }
    if let Some(images) = meta["images"].as_array() {
        for path in images
            .iter()
            .filter_map(Value::as_str)
            .filter(|p| !p.is_empty())
        {
            a.extend(["-i".into(), path.into()]);
        }
    }
    a.push("--skip-git-repo-check".into());
    if let Some(id) = resuming {
        a.push(id.into());
    }
    a.push("-".into());
    a
}

/// Build plain-text stdin input for `codex exec ... -` (new or resumed).
/// Images are passed natively via `-i` and not repeated in the prompt body.
pub fn input(addendum: &str, prompt: &str) -> String {
    let mut text = String::new();
    if !addendum.is_empty() {
        text.push_str(addendum.trim_end());
        text.push_str("\n\n---\n\n");
    }
    text.push_str(prompt);
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text
}

/// Extract Codex's `thread_id` from a `thread.started` JSONL event.
pub fn thread_id(v: &Value) -> Option<&str> {
    if s(v, "type") != "thread.started" {
        return None;
    }
    let id = s(v, "thread_id");
    (!id.is_empty()).then_some(id)
}

/// Extract cumulative `(uncached_input, output, cache_read)` token counts from a Codex
/// JSONL event (e.g. `turn.completed`).
///
/// Codex reports `input_tokens` inclusive of `cached_input_tokens`. To satisfy `rway`'s
/// invariant `total = input + output + cacheRead` without double counting, we subtract
/// `cached_input_tokens` from `input_tokens` (clamped at 0).
pub fn extract_usage(v: &Value) -> Option<(i64, i64, i64)> {
    let u = v.get("usage")?.as_object()?;
    let raw_input = u.get("input_tokens").and_then(Value::as_i64);
    let cache_read = u.get("cached_input_tokens").and_then(Value::as_i64);
    let output = u.get("output_tokens").and_then(Value::as_i64);
    if raw_input.is_none() && cache_read.is_none() && output.is_none() {
        return None;
    }
    let raw_i = raw_input.unwrap_or(0).max(0);
    let c = cache_read.unwrap_or(0).max(0);
    let o = output.unwrap_or(0).max(0);
    let i = (raw_i - c).max(0);
    if i == 0 && o == 0 && c == 0 {
        return None;
    }
    Some((i, o, c))
}

/// Strip Codex's login/shell wrapper (`/bin/bash -lc '...'`, `/bin/bash -c '...'`,
/// `bash -lc '...'`, `/bin/sh -c '...'`, or unquoted simple commands like `/bin/bash -lc pwd`).
/// Unescapes POSIX `'\''` inside single quotes; returns `raw` unchanged if not wrapped.
pub fn unwrap_shell_command(raw: &str) -> Cow<'_, str> {
    const PREFIXES: [&str; 8] = [
        "/bin/bash -lc ",
        "/bin/bash -c ",
        "bash -lc ",
        "bash -c ",
        "/bin/sh -lc ",
        "/bin/sh -c ",
        "sh -lc ",
        "sh -c ",
    ];
    let trimmed = raw.trim();
    let Some(rest) = PREFIXES
        .iter()
        .find_map(|p| trimmed.strip_prefix(p))
        .map(str::trim)
    else {
        return Cow::Borrowed(raw);
    };
    if rest.is_empty() {
        return Cow::Borrowed(raw);
    }
    if rest.starts_with('\'') && rest.ends_with('\'') && rest.len() >= 2 {
        if let Some(unescaped) = parse_single_quoted(rest) {
            return Cow::Owned(unescaped);
        }
        return Cow::Borrowed(raw);
    }
    if !rest
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '\'' | '"'))
    {
        return Cow::Borrowed(rest);
    }
    Cow::Borrowed(raw)
}

/// Parse a single POSIX single-quoted token where embedded single quotes are encoded as `'\''`.
/// Returns `None` if stray unquoted characters appear after a closing quote.
fn parse_single_quoted(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    if bytes.first() != Some(&b'\'') {
        return None;
    }
    let mut out = String::with_capacity(input.len());
    let mut i = 1;
    let mut closed = false;
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            if i + 3 < bytes.len() && &bytes[i..i + 4] == b"'\\''" {
                out.push('\'');
                i += 4;
                continue;
            }
            if i + 1 == bytes.len() {
                closed = true;
                break;
            }
            return None;
        }
        let ch = input[i..].chars().next()?;
        out.push(ch);
        i += ch.len_utf8();
    }
    closed.then_some(out)
}

/// Unwrapped raw command string from a Codex `command_execution` item event.
pub fn raw_bash_command(v: &Value) -> Option<Cow<'_, str>> {
    if !matches!(s(v, "type"), "item.started" | "item.completed") {
        return None;
    }
    let item = &v["item"];
    if s(item, "type") != "command_execution" {
        return None;
    }
    let cmd = s(item, "command");
    (!cmd.is_empty()).then(|| unwrap_shell_command(cmd))
}

/// Streaming command output progress event for Codex's watchdog.
pub fn is_command_output_event(v: &Value) -> bool {
    s(v, "type") == "item.updated" && s(&v["item"], "type") == "command_execution"
}

fn append_segment(buf: &mut String, text: &str) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    if !buf.is_empty() {
        buf.push_str("\n\n");
    }
    buf.push_str(trimmed);
}

/// Maps Codex `--json` JSONL events onto `rway`'s event log (`events.jsonl`), matching Pi/agy.
#[derive(Default)]
pub struct Filter {
    started: HashSet<String>,
    /// Active `command_execution` items keyed by `item.id` -> `(clipped_cmd, cmd_hash)`.
    commands: HashMap<String, (String, String)>,
    file_changes_emitted: HashSet<String>,
    /// `agent_message` text with `phase == "final_answer"` since the last tool item.
    final_text: String,
    /// `agent_message` text without a `phase` field since the last tool item.
    unphased_tail: String,
    /// `agent_message` text with `phase == "commentary"` (or other non-final phase) since the last tool item.
    fallback_commentary: String,
}

impl Filter {
    fn clear_text_buffers(&mut self) {
        self.final_text.clear();
        self.unphased_tail.clear();
        self.fallback_commentary.clear();
    }

    fn reset_turn(&mut self) {
        self.started.clear();
        self.commands.clear();
        self.file_changes_emitted.clear();
        self.clear_text_buffers();
    }

    pub fn events(&mut self, v: &Value) -> Vec<Value> {
        match s(v, "type") {
            "turn.started" => {
                self.reset_turn();
                vec![]
            }
            "item.started" => self.handle_item(&v["item"], false),
            "item.updated" => vec![],
            "item.completed" => self.handle_item(&v["item"], true),
            "turn.completed" => {
                let u = &v["usage"];
                let raw_input = u["input_tokens"].as_i64().unwrap_or(0).max(0);
                let cache_read = u["cached_input_tokens"].as_i64().unwrap_or(0).max(0);
                let cache_write = u["cache_write_input_tokens"].as_i64().unwrap_or(0).max(0);
                let output = u["output_tokens"].as_i64().unwrap_or(0).max(0);
                let uncached_input = (raw_input - cache_read).max(0);
                let mut usage_obj = json!({
                    "input": uncached_input,
                    "output": output,
                    "cacheRead": cache_read,
                });
                if cache_write > 0 {
                    usage_obj["cacheWrite"] = json!(cache_write);
                }
                let mut out = vec![json!({
                    "e": "turn",
                    "provider": BIN,
                    "model": Value::Null,
                    "stopReason": "stop",
                    "usage": usage_obj,
                })];
                let final_text = std::mem::take(&mut self.final_text);
                let unphased_tail = std::mem::take(&mut self.unphased_tail);
                let fallback_commentary = std::mem::take(&mut self.fallback_commentary);
                self.started.clear();
                self.commands.clear();
                self.file_changes_emitted.clear();
                let answer = if !final_text.trim().is_empty() {
                    final_text
                } else if !unphased_tail.trim().is_empty() {
                    unphased_tail
                } else {
                    fallback_commentary
                };
                if !answer.trim().is_empty() {
                    out.push(json!({"e": "result", "text": answer}));
                }
                out.push(json!({"e": "settled"}));
                out
            }
            "turn.failed" => {
                self.reset_turn();
                let detail = [s(&v["error"], "message"), s(v, "message")]
                    .into_iter()
                    .find(|x| !x.is_empty())
                    .unwrap_or("error");
                vec![
                    json!({
                        "e": "turn",
                        "provider": BIN,
                        "model": Value::Null,
                        "stopReason": "error",
                        "usage": {},
                    }),
                    json!({"e": "turn_error", "detail": clip(detail, 300)}),
                    json!({"e": "settled"}),
                ]
            }
            "error" => {
                let msg = s(v, "message");
                if msg.trim_start().to_ascii_lowercase().starts_with("reconnecting...") {
                    vec![json!({"e": "retry", "errorMessage": clip(msg, 300)})]
                } else if !msg.is_empty() {
                    vec![json!({"e": "turn_error", "detail": clip(msg, 300)})]
                } else {
                    vec![]
                }
            }
            _ => vec![],
        }
    }

    fn handle_item(&mut self, item: &Value, done: bool) -> Vec<Value> {
        let item_type = s(item, "type");
        let id = s(item, "id");
        match item_type {
            "agent_message" => {
                if done {
                    let text = s(item, "text");
                    match s(item, "phase") {
                        "final_answer" => append_segment(&mut self.final_text, text),
                        "" => append_segment(&mut self.unphased_tail, text),
                        _ => append_segment(&mut self.fallback_commentary, text),
                    }
                }
                vec![]
            }
            "command_execution" => {
                let mut out = Vec::new();
                let is_first = if id.is_empty() {
                    !done
                } else {
                    self.started.insert(id.to_string())
                };
                if is_first {
                    self.clear_text_buffers();
                    let raw_cmd = s(item, "command");
                    let inner = unwrap_shell_command(raw_cmd);
                    let clipped = clip(&inner, 180);
                    let hash = crate::agents::command_hash(&inner);
                    let mut ev = json!({"e": "bash", "cmd": clipped});
                    if !hash.is_empty() {
                        ev["cmdHash"] = json!(hash);
                    }
                    if !id.is_empty() {
                        ev["cmdId"] = json!(id);
                    }
                    out.push(ev);
                    if !id.is_empty() {
                        self.commands.insert(id.to_string(), (clipped, hash));
                    }
                }
                if done {
                    let recorded = if id.is_empty() {
                        let raw_cmd = s(item, "command");
                        let inner = unwrap_shell_command(raw_cmd);
                        Some((clip(&inner, 180), crate::agents::command_hash(&inner)))
                    } else {
                        self.commands.remove(id)
                    };
                    if let Some((cmd, cmd_hash)) = recorded {
                        let status = s(item, "status");
                        let exit_code = item["exit_code"].as_i64();
                        let ok = status == "completed" && exit_code == Some(0);
                        let agg = s(item, "aggregated_output");
                        let out_hash = if !agg.trim().is_empty() {
                            crate::agents::output_hash(agg)
                        } else {
                            String::new()
                        };
                        let mut done_ev = json!({"e": "bash_done", "ok": ok});
                        if !id.is_empty() {
                            done_ev["cmdId"] = json!(id);
                        }
                        if !cmd.is_empty() {
                            done_ev["cmd"] = json!(cmd);
                        }
                        if !cmd_hash.is_empty() {
                            done_ev["cmdHash"] = json!(cmd_hash);
                        }
                        if !out_hash.is_empty() {
                            done_ev["outHash"] = json!(out_hash);
                        }
                        out.push(done_ev);
                        if !ok {
                            let detail = agg
                                .lines()
                                .rev()
                                .map(str::trim)
                                .find(|line| !line.is_empty())
                                .map(str::to_string)
                                .or_else(|| exit_code.map(|c| format!("exit {c}")))
                                .filter(|x| !x.is_empty())
                                .unwrap_or_else(|| {
                                    if !status.is_empty() {
                                        status.to_string()
                                    } else {
                                        "failed".to_string()
                                    }
                                });
                            out.push(json!({
                                "e": "tool_error",
                                "tool": "bash",
                                "detail": clip(&detail, 240),
                            }));
                        }
                    }
                }
                out
            }
            "file_change" => {
                let mut out = Vec::new();
                let is_first = if id.is_empty() {
                    !done
                } else {
                    self.started.insert(id.to_string())
                };
                if is_first {
                    self.clear_text_buffers();
                }
                if let Some(changes) = item["changes"].as_array().filter(|a| !a.is_empty()) {
                    let should_emit =
                        id.is_empty() || self.file_changes_emitted.insert(id.to_string());
                    if should_emit {
                        for change in changes {
                            let path = s(change, "path");
                            let kind = s(change, "kind");
                            let ev_name = if kind == "add" { "write" } else { "edit" };
                            out.push(json!({"e": ev_name, "path": path}));
                        }
                    }
                }
                if done && s(item, "status") == "failed" {
                    let detail = [
                        s(&item["error"], "message"),
                        s(item, "error"),
                        s(item, "status"),
                    ]
                    .into_iter()
                    .find(|x| !x.is_empty())
                    .unwrap_or("failed");
                    out.push(json!({
                        "e": "tool_error",
                        "tool": "apply_patch",
                        "detail": clip(detail, 240),
                    }));
                }
                out
            }
            "mcp_tool_call" => {
                let mut out = Vec::new();
                let server = s(item, "server");
                let tool_name = s(item, "tool");
                let label = if !server.is_empty() && !tool_name.is_empty() {
                    format!("{server}:{tool_name}")
                } else if !tool_name.is_empty() {
                    tool_name.to_string()
                } else {
                    "mcp".to_string()
                };
                let is_first = if id.is_empty() {
                    !done
                } else {
                    self.started.insert(id.to_string())
                };
                if is_first {
                    self.clear_text_buffers();
                    let arg = match &item["arguments"] {
                        Value::String(text) => text.clone(),
                        Value::Null => String::new(),
                        other => other.to_string(),
                    };
                    out.push(json!({"e": "tool", "tool": label, "arg": clip(&arg, 160)}));
                }
                if done {
                    let err_msg = [s(&item["error"], "message"), s(item, "error")]
                        .into_iter()
                        .find(|x| !x.is_empty());
                    let failed = s(item, "status") == "failed" || err_msg.is_some();
                    if failed {
                        let detail = err_msg
                            .or_else(|| {
                                let st = s(item, "status");
                                (!st.is_empty()).then_some(st)
                            })
                            .unwrap_or("failed");
                        out.push(json!({
                            "e": "tool_error",
                            "tool": label,
                            "detail": clip(detail, 240),
                        }));
                    }
                }
                out
            }
            "web_search" => {
                let mut out = Vec::new();
                let is_first = if id.is_empty() {
                    !done
                } else {
                    self.started.insert(id.to_string())
                };
                if is_first {
                    self.clear_text_buffers();
                    let arg = s(item, "query");
                    out.push(json!({"e": "tool", "tool": "web_search", "arg": clip(arg, 160)}));
                }
                out
            }
            // Non-fatal warnings (e.g. fallback metadata / WebSockets -> HTTPS transport fallback)
            // and non-emitting reasoning/todo_list items.
            "error" | "reasoning" | "todo_list" => vec![],
            _ => vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::TokenCounts;

    const FIXTURE_EXEC_TOOL: &str =
        include_str!("../../../tests/fixtures/codex-0.177.3/exec_tool.jsonl");
    const FIXTURE_RESUME_TURN2: &str =
        include_str!("../../../tests/fixtures/codex-0.177.3/resume_turn2.jsonl");
    const FIXTURE_RESUME_TURN3: &str =
        include_str!("../../../tests/fixtures/codex-0.177.3/resume_turn3.jsonl");
    const FIXTURE_ERROR_MODEL: &str =
        include_str!("../../../tests/fixtures/codex-0.177.3/error_model.jsonl");

    fn parse_fixture(raw: &str) -> Vec<Value> {
        raw.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str::<Value>(l).expect("valid fixture jsonl"))
            .collect()
    }

    #[test]
    fn command_new_session_places_flags_images_and_effort_correctly() {
        let meta = json!({
            "model": "codex/gpt-6.3-astra",
            "thinking": "minimal",
            "workdir": "/tmp/work",
            "images": ["/tmp/a.png", "/tmp/b.png"],
        });
        assert_eq!(
            command(&meta, None),
            [
                "codex",
                "exec",
                "--json",
                "--color",
                "never",
                "--disable",
                "hooks",
                "--disable",
                "shell_snapshot",
                "--dangerously-bypass-approvals-and-sandbox",
                "-C",
                "/tmp/work",
                "-m",
                "gpt-6.3-astra",
                "-c",
                "model_reasoning_effort=\"low\"",
                "-i",
                "/tmp/a.png",
                "-i",
                "/tmp/b.png",
                "--skip-git-repo-check",
                "-",
            ]
        );
    }

    #[test]
    fn command_resume_places_color_before_resume_and_images_before_skip_check() {
        let meta = json!({
            "model": "codex/gpt-6.3-astra",
            "thinking": "xhigh",
            "workdir": "/tmp/work",
            "images": ["/tmp/follow.png"],
        });
        let args = command(&meta, Some("01a26b84-8ddd-7eb0-bce8-331ebf2f4f2c"));
        assert_eq!(
            args,
            [
                "codex",
                "exec",
                "--color",
                "never",
                "resume",
                "--json",
                "--disable",
                "hooks",
                "--disable",
                "shell_snapshot",
                "--dangerously-bypass-approvals-and-sandbox",
                "-m",
                "gpt-6.3-astra",
                "-c",
                "model_reasoning_effort=\"xhigh\"",
                "-i",
                "/tmp/follow.png",
                "--skip-git-repo-check",
                "01a26b84-8ddd-7eb0-bce8-331ebf2f4f2c",
                "-",
            ]
        );
        assert!(!args.contains(&"-C".to_string()));
        let color_pos = args.iter().position(|x| x == "--color").unwrap();
        let resume_pos = args.iter().position(|x| x == "resume").unwrap();
        let img_pos = args.iter().position(|x| x == "-i").unwrap();
        let skip_pos = args.iter().position(|x| x == "--skip-git-repo-check").unwrap();
        assert!(color_pos < resume_pos);
        assert!(img_pos < skip_pos);
    }

    #[test]
    fn effort_maps_off_and_minimal_to_low() {
        assert_eq!(effort(""), None);
        assert_eq!(effort("off"), Some("low"));
        assert_eq!(effort("minimal"), Some("low"));
        assert_eq!(effort("low"), Some("low"));
        assert_eq!(effort("medium"), Some("medium"));
        assert_eq!(effort("high"), Some("high"));
        assert_eq!(effort("xhigh"), Some("xhigh"));
        assert_eq!(effort("max"), Some("max"));
    }

    #[test]
    fn unwrap_shell_command_handles_real_codex_wrappers_and_escapes() {
        assert_eq!(
            unwrap_shell_command("/bin/bash -lc 'echo CODEX_FIXTURE_OK'"),
            "echo CODEX_FIXTURE_OK"
        );
        assert_eq!(unwrap_shell_command("/bin/bash -lc pwd"), "pwd");
        assert_eq!(
            unwrap_shell_command("/bin/bash -c 'echo '\\''hi'\\'''"),
            "echo 'hi'"
        );
        assert_eq!(unwrap_shell_command("bash -lc 'git status'"), "git status");
        assert_eq!(unwrap_shell_command("/bin/sh -c 'ls -la'"), "ls -la");
        assert_eq!(unwrap_shell_command("git status"), "git status");
    }

    #[test]
    fn fixture_exec_tool_filters_commentary_command_final_answer_and_usage() {
        let lines = parse_fixture(FIXTURE_EXEC_TOOL);
        let tid = lines.iter().find_map(thread_id);
        assert_eq!(tid, Some("01a26b84-8ddd-7eb0-bce8-331ebf2f4f2c"));

        let mut filter = Filter::default();
        let mut emitted = Vec::new();
        let mut raw_cmds = Vec::new();
        let mut usages = Vec::new();
        for ev in &lines {
            if let Some(u) = extract_usage(ev) {
                usages.push(u);
            }
            let out = filter.events(ev);
            if out.iter().any(|x| s(x, "e") == "bash") {
                raw_cmds.push(raw_bash_command(ev).unwrap().into_owned());
            }
            emitted.extend(out);
        }

        assert_eq!(raw_cmds, vec!["echo CODEX_FIXTURE_OK"]);
        assert_eq!(usages, vec![(1211, 48, 19968)]);

        let kinds: Vec<&str> = emitted.iter().map(|e| s(e, "e")).collect();
        assert_eq!(kinds, vec!["bash", "bash_done", "turn", "result", "settled"]);
        assert_eq!(s(&emitted[0], "cmd"), "echo CODEX_FIXTURE_OK");
        assert!(!s(&emitted[0], "cmdHash").is_empty());
        assert_eq!(b(&emitted[1], "ok"), true);
        assert!(!s(&emitted[1], "outHash").is_empty());
        assert_eq!(s(&emitted[2], "provider"), "codex");
        assert_eq!(s(&emitted[2], "stopReason"), "stop");
        assert_eq!(n(&emitted[2]["usage"], "input"), 1211);
        assert_eq!(n(&emitted[2]["usage"], "cacheRead"), 19968);
        assert_eq!(n(&emitted[2]["usage"], "output"), 48);
        // commentary must NOT leak into final_answer
        assert_eq!(s(&emitted[3], "text"), "DONE");
    }

    #[test]
    fn fixture_three_turns_cumulative_usage_deltas_match_exact_invariants() {
        let parse_turn = |raw: &str| -> (TokenCounts, String, Vec<Value>) {
            let mut f = Filter::default();
            let mut out = Vec::new();
            let mut tc = None;
            for ev in parse_fixture(raw) {
                if let Some(u) = extract_usage(&ev) {
                    tc = Some(TokenCounts::from_tuple(u));
                }
                out.extend(f.events(&ev));
            }
            let text = out
                .iter()
                .find(|e| s(e, "e") == "result")
                .map(|e| s(e, "text").to_string())
                .unwrap_or_default();
            (tc.expect("turn usage"), text, out)
        };

        let (t1, text1, _) = parse_turn(FIXTURE_EXEC_TOOL);
        let (t2, text2, _) = parse_turn(FIXTURE_RESUME_TURN2);
        let (t3, text3, out3) = parse_turn(FIXTURE_RESUME_TURN3);

        assert_eq!(text1, "DONE");
        assert_eq!(text2, "CODEX_FIXTURE_OK");
        assert_eq!(text3, "/tmp");
        // Verify unquoted `/bin/bash -lc pwd` in turn 3 was unwrapped to `pwd`.
        let bash3 = out3.iter().find(|e| s(e, "e") == "bash").unwrap();
        assert_eq!(s(bash3, "cmd"), "pwd");

        // Turn 1: input=1211, cacheRead=19968, output=48 (total=21227 == 21179+48)
        assert_eq!(t1, TokenCounts::new(1211, 48, 19968));
        assert_eq!(t1.total(), 21179 + 48);

        // Turn 2 delta: 42 / 10624 / 9
        let d2 = t2.sub_clamped(t1);
        assert_eq!(d2, TokenCounts::new(42, 9, 10624));

        // Turn 3 delta: 1353 / 20096 / 43
        let d3 = t3.sub_clamped(t2);
        assert_eq!(d3, TokenCounts::new(1353, 43, 20096));
    }

    #[test]
    fn fixture_error_model_handles_warnings_reconnecting_retry_and_turn_failed() {
        let lines = parse_fixture(FIXTURE_ERROR_MODEL);
        let tid = lines.iter().find_map(thread_id);
        assert_eq!(tid, Some("01a26b84-2f33-74c3-9806-0422661b9b82"));

        let mut filter = Filter::default();
        let mut emitted = Vec::new();
        for ev in &lines {
            emitted.extend(filter.events(ev));
        }

        // item.completed(error) warnings must NOT emit turn_error.
        let retries: Vec<&Value> = emitted.iter().filter(|e| s(e, "e") == "retry").collect();
        assert_eq!(retries.len(), 4);
        assert!(s(retries[0], "errorMessage").starts_with("Reconnecting... 2/5"));

        // Non-reconnecting top-level error + turn.failed
        let turn_ev = emitted
            .iter()
            .find(|e| s(e, "e") == "turn")
            .expect("turn event on turn.failed");
        assert_eq!(s(turn_ev, "provider"), "codex");
        assert_eq!(s(turn_ev, "stopReason"), "error");

        let turn_errors: Vec<&Value> = emitted
            .iter()
            .filter(|e| s(e, "e") == "turn_error")
            .collect();
        assert_eq!(turn_errors.len(), 2);
        for te in &turn_errors {
            assert!(
                !s(te, "detail").contains("Model metadata for")
                    && !s(te, "detail").contains("Falling back from WebSockets"),
                "non-fatal item.completed(error) leaked into turn_error: {te}"
            );
            assert!(s(te, "detail").contains("nonexistent-model-xyz"));
        }

        assert_eq!(s(emitted.last().unwrap(), "e"), "settled");
        assert!(!emitted.iter().any(|e| s(e, "e") == "result"));
    }

    #[test]
    fn answer_priority_prefers_final_over_unphased_over_commentary_and_clears_on_tool() {
        // 1. Unphased messages before a tool are dropped; unphased after tool wins if no final_answer.
        let mut f = Filter::default();
        f.events(&json!({"type":"turn.started"}));
        f.events(&json!({"type":"item.completed","item":{"id":"m0","type":"agent_message","text":"pre-tool note"}}));
        f.events(&json!({"type":"item.started","item":{"id":"c0","type":"command_execution","command":"/bin/bash -lc pwd"}}));
        f.events(&json!({"type":"item.completed","item":{"id":"c0","type":"command_execution","command":"/bin/bash -lc pwd","aggregated_output":"/tmp\n","exit_code":0,"status":"completed"}}));
        f.events(&json!({"type":"item.completed","item":{"id":"m1","type":"agent_message","text":"unphased answer"}}));
        let end = f.events(&json!({"type":"turn.completed","usage":{"input_tokens":10,"cached_input_tokens":0,"output_tokens":5}}));
        let res = end.iter().find(|e| s(e, "e") == "result").unwrap();
        assert_eq!(s(res, "text"), "unphased answer");

        // 2. Fallback to post-tool commentary only when neither final_answer nor unphased exists.
        let mut f2 = Filter::default();
        f2.events(&json!({"type":"turn.started"}));
        f2.events(&json!({"type":"item.completed","item":{"id":"m0","type":"agent_message","text":"early commentary","phase":"commentary"}}));
        f2.events(&json!({"type":"item.started","item":{"id":"c0","type":"web_search","query":"rust"}}));
        f2.events(&json!({"type":"item.completed","item":{"id":"m1","type":"agent_message","text":"only commentary","phase":"commentary"}}));
        let end2 = f2.events(&json!({"type":"turn.completed","usage":{"input_tokens":10,"cached_input_tokens":0,"output_tokens":5}}));
        let res2 = end2.iter().find(|e| s(e, "e") == "result").unwrap();
        assert_eq!(s(res2, "text"), "only commentary");
    }

    #[test]
    fn file_change_mcp_and_failed_command_map_to_delegate_events() {
        let mut f = Filter::default();
        f.events(&json!({"type":"turn.started"}));

        let fc = f.events(&json!({
            "type": "item.completed",
            "item": {
                "id": "fc_1",
                "type": "file_change",
                "status": "completed",
                "changes": [
                    {"path": "src/new.rs", "kind": "add"},
                    {"path": "src/old.rs", "kind": "update"},
                    {"path": "src/del.rs", "kind": "delete"}
                ]
            }
        }));
        assert_eq!(fc.len(), 3);
        assert_eq!((s(&fc[0], "e"), s(&fc[0], "path")), ("write", "src/new.rs"));
        assert_eq!((s(&fc[1], "e"), s(&fc[1], "path")), ("edit", "src/old.rs"));
        assert_eq!((s(&fc[2], "e"), s(&fc[2], "path")), ("edit", "src/del.rs"));

        let mcp = f.events(&json!({
            "type": "item.completed",
            "item": {
                "id": "mcp_1",
                "type": "mcp_tool_call",
                "server": "docs",
                "tool": "search",
                "arguments": {"q": "codex"},
                "status": "failed",
                "error": {"message": "timeout"}
            }
        }));
        assert_eq!(s(&mcp[0], "e"), "tool");
        assert_eq!(s(&mcp[0], "tool"), "docs:search");
        assert_eq!(s(&mcp[1], "e"), "tool_error");
        assert_eq!(s(&mcp[1], "detail"), "timeout");

        let failed_cmd = f.events(&json!({
            "type": "item.completed",
            "item": {
                "id": "cmd_fail",
                "type": "command_execution",
                "command": "/bin/bash -lc 'false'",
                "aggregated_output": "line 1\nboom error\n",
                "exit_code": 1,
                "status": "failed"
            }
        }));
        assert_eq!(s(&failed_cmd[0], "e"), "bash");
        assert_eq!((s(&failed_cmd[1], "e"), b(&failed_cmd[1], "ok")), ("bash_done", false));
        assert_eq!(
            (s(&failed_cmd[2], "e"), s(&failed_cmd[2], "tool"), s(&failed_cmd[2], "detail")),
            ("tool_error", "bash", "boom error")
        );
    }

    #[test]
    fn parallel_commands_completing_out_of_order_carry_their_own_cmd_and_hash() {
        let mut f = Filter::default();
        f.events(&json!({"type":"turn.started"}));

        let start_a = f.events(&json!({
            "type": "item.started",
            "item": {
                "id": "cmd_a",
                "type": "command_execution",
                "command": "/bin/bash -lc 'git status --short'"
            }
        }));
        let start_b = f.events(&json!({
            "type": "item.started",
            "item": {
                "id": "cmd_b",
                "type": "command_execution",
                "command": "/bin/bash -lc 'cargo test -q'"
            }
        }));
        assert_eq!(s(&start_a[0], "cmdId"), "cmd_a");
        assert_eq!(s(&start_b[0], "cmdId"), "cmd_b");

        // A finishes BEFORE B, even though B started later.
        let done_a = f.events(&json!({
            "type": "item.completed",
            "item": {
                "id": "cmd_a",
                "type": "command_execution",
                "status": "completed",
                "exit_code": 0,
                "aggregated_output": "M src/lib.rs\n"
            }
        }));
        assert_eq!(done_a.len(), 1);
        assert_eq!(s(&done_a[0], "e"), "bash_done");
        assert_eq!(s(&done_a[0], "cmdId"), "cmd_a");
        assert_eq!(s(&done_a[0], "cmd"), "git status --short");
        assert_eq!(
            s(&done_a[0], "cmdHash"),
            crate::agents::command_hash("git status --short")
        );

        let done_b = f.events(&json!({
            "type": "item.completed",
            "item": {
                "id": "cmd_b",
                "type": "command_execution",
                "status": "completed",
                "exit_code": 0,
                "aggregated_output": "ok\n"
            }
        }));
        assert_eq!(done_b.len(), 1);
        assert_eq!(s(&done_b[0], "e"), "bash_done");
        assert_eq!(s(&done_b[0], "cmdId"), "cmd_b");
        assert_eq!(s(&done_b[0], "cmd"), "cargo test -q");
        assert_eq!(
            s(&done_b[0], "cmdHash"),
            crate::agents::command_hash("cargo test -q")
        );
    }
}
