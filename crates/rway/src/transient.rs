//! Upstream outages — a stream cut mid-answer, a reset connection, a 502, a 429 Pi did not
//! retry — end an attempt without the task being wrong. The run waits for the provider to come
//! back, asks Pi whether the model answers again, and lets the same session carry on in place.
//! The recognition rules live here so a new one is added in a single place.

use crate::common::*;
use crate::runs;
use std::path::Path;

/// What every resume sends: the forked session already holds the task, the files read and the
/// edits made, so a fresh start would throw that away.
pub const PROMPT: &str = "上游连接中断了（不是你的问题，也不是任务的问题）。接着中断前的进度继续，不要从头重读，也不要重做已经完成的改动。 / The upstream connection was interrupted, not the task. Continue from the progress you already made: do not re-read what you already read or redo work you already finished.";

/// Resumes before the run falls through to the normal failure and escalation path.
pub const MAX: usize = 3;

/// Waits before each resume. `DELEGATE_RESUME_BACKOFF` replaces the whole list, in seconds and
/// with the usual `15s`/`1m` suffixes (`0` turns resuming off).
pub fn waits() -> Vec<f64> {
    setting("RESUME_BACKOFF", "15,45,120")
        .split(',')
        .filter_map(|item| seconds(item.trim()).ok())
        .take(MAX)
        .collect()
}

/// Limit for the pre-resume probe (`DELEGATE_RESUME_PROBE_TIMEOUT`, default 30s).
pub fn probe_timeout() -> f64 {
    seconds(&setting("RESUME_PROBE_TIMEOUT", "30")).unwrap_or(30.0)
}

/// The failure a resume can wait out.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// The answer stream stopped in the middle.
    Stream,
    /// No usable connection to the provider.
    Connection,
    /// A gateway in front of the model answered 502/503/504.
    Gateway,
    /// 429 throttling Pi itself did not retry.
    RateLimit,
    /// `agy` OAuth2 access token expired (401 UNAUTHENTICATED / Expected OAuth 2 access token):
    /// recoverable once via backoff + re-probe so `agy` can refresh its token.
    AuthRefresh,
}

/// A three-digit status code as a standalone number, so `1401` or a timestamp is not a 401.
fn status(text: &str, code: &str) -> bool {
    let digit = |c: Option<char>| c.is_some_and(|c| c.is_ascii_digit());
    text.match_indices(code).any(|(at, _)| {
        !digit(text[..at].chars().next_back()) && !digit(text[at + code.len()..].chars().next())
    })
}

fn has(text: &str, markers: &[&str]) -> bool {
    markers.iter().any(|marker| text.contains(marker))
}

/// Matches Go/net `...: EOF` connection errors without hitting ordinary words like `typeof`/`thereof`.
fn has_eof(text: &str) -> bool {
    text == "eof"
        || text.match_indices(": eof").any(|(at, _)| {
            !text[at + 5..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        })
}

/// Three-way error classification: retryable upstream outage, explicit permanent failure
/// (stops further fallback scanning), or unknown/informational text.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Class {
    Transient(Kind),
    Permanent,
    Unknown,
}

const STDERR_OFFSETS_FILE: &str = "stderr-offsets.json";

/// Record the starting byte offset in `stderr.log` before launching `attempt`, so `ended_by_kind`
/// and failure classifiers only inspect stderr produced by that attempt.
pub fn record_attempt_stderr_offset(run: &Path, attempt: i64) {
    if attempt <= 0 {
        return;
    }
    let offset = std::fs::metadata(run.join("stderr.log"))
        .map(|m| m.len())
        .unwrap_or(0);
    let path = run.join(STDERR_OFFSETS_FILE);
    let mut doc = json(&path);
    if !doc.is_object() {
        doc = serde_json::json!({});
    }
    doc[attempt.to_string()] = serde_json::json!(offset);
    let _ = write_json(path, &doc);
}

/// Read the slice of `stderr.log` written during `attempt`.
/// Falls back to the full `stderr.log` only when no per-attempt offset table exists (e.g. legacy
/// runs or unit tests that write `stderr.log` directly without `run_agent`).
pub fn attempt_stderr(run: &Path, attempt: i64) -> String {
    let stderr_path = run.join("stderr.log");
    let Ok(bytes) = std::fs::read(&stderr_path) else {
        return String::new();
    };
    let offsets = json(run.join(STDERR_OFFSETS_FILE));
    let Some(map) = offsets.as_object().filter(|m| !m.is_empty()) else {
        return String::from_utf8_lossy(&bytes).into_owned();
    };
    let mut parsed: Vec<(i64, usize)> = map
        .iter()
        .filter_map(|(k, v)| Some((k.parse::<i64>().ok()?, v.as_u64()? as usize)))
        .collect();
    if parsed.is_empty() {
        return String::from_utf8_lossy(&bytes).into_owned();
    }
    parsed.sort_by_key(|(att, _)| *att);
    let Some((_, start)) = parsed.iter().copied().find(|(att, _)| *att == attempt) else {
        // If earlier attempts already recorded offsets, do not leak their stderr into a newer attempt.
        if parsed.iter().any(|(att, _)| *att < attempt) {
            return String::new();
        }
        return String::from_utf8_lossy(&bytes).into_owned();
    };
    let end = parsed
        .iter()
        .filter(|(att, off)| *att > attempt && *off >= start)
        .map(|(_, off)| *off)
        .min()
        .unwrap_or(bytes.len());
    let len = bytes.len();
    let s = start.min(len);
    let e = end.min(len).max(s);
    String::from_utf8_lossy(&bytes[s..e]).into_owned()
}

/// HTTP 426 is only retryable when it clearly reflects a transient transport-layer negotiation
/// hiccup (e.g. WebSocket/HTTP2/ALPN upgrade through a proxy), never a permanent client or API
/// protocol incompatibility.
fn is_transport_negotiation_426(text: &str) -> bool {
    if !(status(text, "426") || text.contains("upgrade required")) {
        return false;
    }
    if has(
        text,
        &[
            "client version",
            "update your",
            "please upgrade",
            "please update",
            "unsupported api",
            "deprecated",
            "minimum version",
            "protocol version not supported",
            "incompatible version",
            "outdated client",
        ],
    ) {
        return false;
    }
    has(
        text,
        &[
            "websocket",
            "sec-websocket",
            "ws://",
            "wss://",
            "http/2",
            "http/1.1",
            "h2c",
            "alpn",
            "tls/",
            "transport",
            "handshake",
            "switching protocols",
            "connection: upgrade",
            "upgrade: websocket",
        ],
    )
}

/// Classify `text` into retryable transient outage, explicit permanent failure, or unknown text.
/// Case-insensitive: Pi, rpi, agy, codex and gateways word the same failure differently.
pub fn classify(text: &str) -> Class {
    let text = text.trim().to_lowercase();
    if text.is_empty() {
        return Class::Unknown;
    }
    // A gateway status is the outage itself, even when the sentence next to it says "forbidden"
    // ("HTTP 502: Upstream access forbidden"): the request never reached the model.
    if has(
        &text,
        &[
            "bad gateway",
            "service unavailable",
            "gateway timeout",
            "server_overloaded",
            "server overloaded",
            "service overloaded",
            "policy_capacity_unavailable",
            "internal_server_error",
        ],
    ) || ["502", "503", "504"].iter().any(|code| status(&text, code))
    {
        return Class::Transient(Kind::Gateway);
    }
    // `agy` OAuth2 access token expiration: allow one backoff + re-probe so `agy` refreshes
    // its credential automatically; ordinary API key 401s still fall through as permanent.
    if text.contains("expected oauth 2 access token")
        || (text.contains("unauthenticated") && status(&text, "401"))
    {
        return Class::Transient(Kind::AuthRefresh);
    }
    // Anything the caller has to fix: waiting and continuing the same session cannot help.
    if crate::agy_accounts::is_quota_exhausted_error(&text)
        || crate::agy_accounts::is_unrecognized_model_error(&text)
    {
        return Class::Permanent;
    }
    if ["400", "401", "403", "404", "422"]
        .iter()
        .any(|code| status(&text, code))
        || has(
            &text,
            &[
                "unauthorized",
                "unauthenticated",
                "invalid api key",
                "invalid_api_key",
                "invalid x-api-key",
                "incorrect api key",
                "authentication",
                "permission denied",
                "forbidden",
                "bad request",
                "invalid request",
                "invalid_request",
                "model not found",
                "model_not_found",
                "no such model",
                "unknown model",
                "unsupported model",
                "does not exist",
                "not logged in",
                "login required",
                "usage_limit_exceeded",
                "hit your usage limit",
                "usage limit reached",
                "spend_limit_exceeded",
                "session_budget_exceeded",
                "insufficient_quota",
                "quota exceeded",
                "insufficient credit",
                "context length",
                "context_length_exceeded",
                "context_window_exceeded",
                "content policy",
            ],
        )
    {
        return Class::Permanent;
    }
    if status(&text, "426") || text.contains("upgrade required") {
        return if is_transport_negotiation_426(&text) {
            Class::Transient(Kind::Connection)
        } else {
            Class::Permanent
        };
    }
    if has(
        &text,
        &[
            "response stream was interrupted",
            "stream was interrupted",
            "stream interrupted",
            "unexpected end of stream",
            "premature close",
            "socket hang up",
            // rpi (reqwest): the chunked body ends before the answer does.
            "error reading sse body",
            "error decoding response body",
            "unexpected eof",
            "stream disconnected",
            "stream closed before",
        ],
    ) {
        return Class::Transient(Kind::Stream);
    }
    if has(
        &text,
        &[
            "econnreset",
            "connection reset",
            "econnrefused",
            "connection refused",
            "econnaborted",
            "enotfound",
            "eai_again",
            "getaddrinfo",
            "enetunreach",
            "ehostunreach",
            "network is unreachable",
            "network error",
            "fetch failed",
            "other side closed",
            "connection timed out",
            "timed out",
            "etimedout",
            "upstream connect error",
            "upstream request timeout",
            "prematurely closed",
            "broken pipe",
            "epipe",
            "use of closed network connection",
            "transport channel closed",
            "reset without closing handshake",
            "websocket protocol error",
            "websocket closed",
            "websocket connection closed",
            "websocket is closed",
            "websocket disconnected",
            "websocket handshake failed",
            "connection closed unexpectedly",
            "connection closed before",
            "reconnecting...",
            "tls: failed to verify certificate",
            "x509: certificate",
            "certificate signed by unknown authority",
            "tls handshake",
            "remote error: tls:",
            "ssl handshake",
        ],
    ) || has_eof(&text)
    {
        return Class::Transient(Kind::Connection);
    }
    if status(&text, "429") || has(&text, &["too many requests", "rate limit", "rate_limit"]) {
        return Class::Transient(Kind::RateLimit);
    }
    Class::Unknown
}

/// The kind of upstream failure `text` reports, or `None` when the task itself has to change.
/// Case-insensitive: Pi, rpi and the gateways in front of them word the same failure differently.
pub fn kind(text: &str) -> Option<Kind> {
    match classify(text) {
        Class::Transient(found) => Some(found),
        Class::Permanent | Class::Unknown => None,
    }
}

/// The transient failure kind and error text that ended `attempt`, ready to show the caller.
/// `None` means the attempt failed for a reason a resume cannot fix. A 429 Pi already retried
/// with its own backoff is not counted again: Pi's retry ran and did not help.
///
/// Scan order for `attempt`:
/// 1. Explicit terminal `turn_error` events (newest first)
/// 2. This attempt's isolated slice of `stderr.log` (newest non-empty line first)
/// 3. Earlier `tool_error` events in this attempt (newest first)
///
/// Any explicit `Class::Permanent` error immediately halts scanning and returns `None`, so an
/// earlier transient `tool_error` or stale stderr line can never pull a permanent failure back
/// into retry or escalation.
pub fn ended_by_kind(run: &Path, attempt: i64) -> Option<(Kind, String)> {
    let events = runs::events(run);
    let mine: Vec<&serde_json::Value> = events
        .iter()
        .filter(|event| n(event, "attempt") == attempt)
        .collect();
    let pi_retried = |found: Kind| {
        found == Kind::RateLimit
            && mine.iter().any(|event| {
                s(event, "e") == "retry" && kind(s(event, "errorMessage")) == Some(found)
            })
    };

    let scan = |texts: &[String]| -> Option<Option<(Kind, String)>> {
        for text in texts.iter().rev() {
            match classify(text) {
                Class::Permanent => return Some(None),
                Class::Transient(found) => {
                    if pi_retried(found) {
                        continue;
                    }
                    return Some(Some((found, clip(text, 300))));
                }
                Class::Unknown => continue,
            }
        }
        None
    };

    // 1. Explicit terminal turn_error events take top precedence.
    let turn_errors: Vec<String> = mine
        .iter()
        .filter(|event| s(event, "e") == "turn_error")
        .map(|event| s(event, "detail").trim().to_string())
        .filter(|detail| !detail.is_empty())
        .collect();
    if let Some(decision) = scan(&turn_errors) {
        return decision;
    }

    // 2. Per-attempt stderr slice (falls back to whole stderr.log only if no offset table exists).
    let stderr_lines: Vec<String> = attempt_stderr(run, attempt)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.trim().to_string())
        .collect();
    if let Some(decision) = scan(&stderr_lines) {
        return decision;
    }

    // 3. Fallback to tool_error events only when neither turn_error nor stderr resolved the cause.
    let tool_errors: Vec<String> = mine
        .iter()
        .filter(|event| s(event, "e") == "tool_error")
        .map(|event| s(event, "detail").trim().to_string())
        .filter(|detail| !detail.is_empty())
        .collect();
    if let Some(decision) = scan(&tool_errors) {
        return decision;
    }

    None
}

/// Sleep for `wait` seconds, waking early when the caller stops the run.
/// Returns whether the full wait passed.
pub fn wait(seconds: f64) -> bool {
    let until = std::time::Instant::now() + std::time::Duration::from_secs_f64(seconds);
    loop {
        if crate::lane::stopped() {
            return false;
        }
        let left = until.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return true;
        }
        std::thread::sleep(left.min(std::time::Duration::from_millis(200)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_outages_are_transient_and_task_problems_are_not() {
        assert_eq!(
            kind("Upstream response stream was interrupted"),
            Some(Kind::Stream)
        );
        assert_eq!(
            kind("TypeError: fetch failed: ECONNRESET"),
            Some(Kind::Connection)
        );
        assert_eq!(
            kind("HTTP 502: Upstream access forbidden"),
            Some(Kind::Gateway)
        );
        assert_eq!(kind("503 Service Unavailable"), Some(Kind::Gateway));
        assert_eq!(kind("504 Gateway Timeout"), Some(Kind::Gateway));
        assert_eq!(kind("429 Too Many Requests"), Some(Kind::RateLimit));
        assert_eq!(kind("request timed out"), Some(Kind::Connection));
        assert_eq!(
            kind("sse error: error reading sse body: error decoding response body (caused by: request or response body error; error reading a body from connection; unexpected EOF during chunk size line)"),
            Some(Kind::Stream)
        );
        // agy OAuth2 401 expiry is recoverable once via backoff + re-probe.
        assert_eq!(
            kind("UNAUTHENTICATED (code 401): Expected OAuth 2 access token"),
            Some(Kind::AuthRefresh)
        );
        assert_eq!(
            kind("Error: UNAUTHENTICATED (code 401)"),
            Some(Kind::AuthRefresh)
        );
        assert_eq!(
            kind("Request failed: Expected OAuth 2 access token, login cookie or other valid authentication credential"),
            Some(Kind::AuthRefresh)
        );
        // TLS handshake / certificate verification failures and connection EOF / reset.
        assert_eq!(
            kind("Post \"https://daily-cloudcode-pa.googleapis.com/v1internal:loadCodeAssist\": tls: failed to verify certificate: x509: certificate signed by unknown authority"),
            Some(Kind::Connection)
        );
        assert_eq!(
            kind("net/http: TLS handshake timeout"),
            Some(Kind::Connection)
        );
        assert_eq!(
            kind("remote error: tls: handshake failure"),
            Some(Kind::Connection)
        );
        assert_eq!(
            kind("Post \"https://daily-cloudcode-pa.googleapis.com/v1internal:loadCodeAssist\": EOF"),
            Some(Kind::Connection)
        );
        assert_eq!(
            kind("loadCodeAssist: EOF (retryable)"),
            Some(Kind::Connection)
        );
        assert_eq!(
            kind("read tcp 192.0.2.1:443: connection reset by peer"),
            Some(Kind::Connection)
        );
        assert_eq!(
            kind("write tcp 192.0.2.1:443: broken pipe"),
            Some(Kind::Connection)
        );
        // The caller has to fix these; retrying the same session would just repeat the error.
        assert_eq!(kind("401 Unauthorized: invalid api key"), None);
        assert_eq!(kind("UNAUTHENTICATED: invalid api key"), None);
        assert_eq!(kind("403 Forbidden"), None);
        assert_eq!(kind("400 Bad Request: invalid_request_error"), None);
        assert_eq!(kind("404 model not found: p/typo"), None);
        assert_eq!(kind("context length exceeded"), None);
        assert_eq!(kind("the tests still fail"), None);
        // Hard quota exhaustion carrying HTTP 429 / RESOURCE_EXHAUSTED must NOT be retried as RateLimit.
        assert_eq!(
            kind("Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 1h6m5s."),
            None
        );
        assert_eq!(
            kind(r#"AGY_ERROR: {"short_error":"RESOURCE_EXHAUSTED (code 429): Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 1h6m5s.","status":"RESOURCE_EXHAUSTED","error_code":429,"retryable":true}"#),
            None
        );
        // Ordinary words containing "eof" must not trigger EOF matching.
        assert_eq!(kind("syntax error near typeof x"), None);
        assert_eq!(kind("terms thereof are invalid"), None);
        assert_eq!(kind("parse error: eof_marker missing"), None);
        // A number that only looks like a status code is not one.
        assert_eq!(kind("stopped after 1401 tokens"), None);

        // Codex permanent plan/budget/auth/model/context errors must NOT retry even with 429.
        assert_eq!(kind("HTTP 429 usage_limit_exceeded: You've hit your usage limit"), None);
        assert_eq!(kind("429: spend_limit_exceeded"), None);
        assert_eq!(kind("session_budget_exceeded"), None);
        assert_eq!(kind("model_not_found: nonexistent-model-xyz"), None);
        assert_eq!(kind("context_window_exceeded"), None);
        assert_eq!(kind("Not logged in. Run codex login."), None);

        // Codex transient transport / gateway errors must classify as retryable.
        assert_eq!(
            kind("stream disconnected before completion: websocket closed by server"),
            Some(Kind::Stream)
        );
        assert_eq!(kind("transport channel closed"), Some(Kind::Connection));
        assert_eq!(kind("reset without closing handshake"), Some(Kind::Connection));
        assert_eq!(kind("server_overloaded"), Some(Kind::Gateway));
        assert_eq!(kind("policy_capacity_unavailable"), Some(Kind::Gateway));
    }

    #[test]
    fn ended_by_kind_reads_tls_and_eof_from_stderr_log() {
        let base = std::env::temp_dir().join(format!(
            "delegate-transient-test-{}-{}",
            std::process::id(),
            crate::common::epoch()
        ));
        let tls_run = base.join("tls");
        let eof_run = base.join("eof");
        std::fs::create_dir_all(&tls_run).unwrap();
        std::fs::create_dir_all(&eof_run).unwrap();

        std::fs::write(
            tls_run.join("stderr.log"),
            "initializing client\nError: tls: failed to verify certificate: x509: certificate signed by unknown authority\n",
        )
        .unwrap();
        let found_tls = ended_by_kind(&tls_run, 1);
        assert!(
            matches!(found_tls, Some((Kind::Connection, ref msg)) if msg.contains("x509: certificate signed by unknown authority")),
            "expected Kind::Connection for TLS stderr, got {found_tls:?}"
        );

        std::fs::write(
            eof_run.join("stderr.log"),
            "connecting...\nPost \"https://daily-cloudcode-pa.googleapis.com/v1internal:loadCodeAssist\": EOF\n",
        )
        .unwrap();
        let found_eof = ended_by_kind(&eof_run, 1);
        assert!(
            matches!(found_eof, Some((Kind::Connection, ref msg)) if msg.contains("loadCodeAssist\": EOF")),
            "expected Kind::Connection for EOF stderr, got {found_eof:?}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn classify_distinguishes_permanent_transient_unknown_ws_and_426() {
        assert_eq!(classify("model_not_found: bad-model"), Class::Permanent);
        assert_eq!(classify("usage_limit_exceeded"), Class::Permanent);
        assert_eq!(classify("spend_limit_exceeded"), Class::Permanent);
        assert_eq!(classify("session_budget_exceeded"), Class::Permanent);
        assert_eq!(classify("context_window_exceeded"), Class::Permanent);
        assert_eq!(classify("Not logged in. Run codex login."), Class::Permanent);
        assert_eq!(classify("the tests still fail"), Class::Unknown);

        // Bare WebSocket closed variants are retryable Connection errors.
        assert_eq!(classify("websocket closed"), Class::Transient(Kind::Connection));
        assert_eq!(
            classify("WebSocket closed by server"),
            Class::Transient(Kind::Connection)
        );
        assert_eq!(
            classify("websocket connection closed unexpectedly"),
            Class::Transient(Kind::Connection)
        );
        // Auth failure mentioning websocket still stays permanent.
        assert_eq!(
            classify("401 Unauthorized: websocket closed"),
            Class::Permanent
        );

        // 426 with explicit transport negotiation context is retryable; bare/protocol-version 426 is permanent.
        assert_eq!(
            classify("HTTP 426 Upgrade Required: websocket upgrade failed"),
            Class::Transient(Kind::Connection)
        );
        assert_eq!(
            classify("websocket handshake failed: 426 Upgrade Required"),
            Class::Transient(Kind::Connection)
        );
        assert_eq!(
            classify("426 Upgrade Required (Connection: Upgrade, Upgrade: websocket)"),
            Class::Transient(Kind::Connection)
        );
        assert_eq!(
            classify("HTTP 426 Upgrade Required: transport fallback to HTTP/1.1"),
            Class::Transient(Kind::Connection)
        );
        assert_eq!(classify("HTTP 426 Upgrade Required"), Class::Permanent);
        assert_eq!(
            classify("426 Upgrade Required: client version too old, please update codex"),
            Class::Permanent
        );
        assert_eq!(
            classify("426 Upgrade Required: unsupported API protocol version"),
            Class::Permanent
        );
        assert_eq!(
            classify("426 Upgrade Required: websocket client version deprecated, please update"),
            Class::Permanent
        );
    }

    #[test]
    fn ended_by_kind_isolates_attempt_stderr_and_stops_on_permanent_turn_error() {
        let base = std::env::temp_dir().join(format!(
            "delegate-transient-iso-{}-{}",
            std::process::id(),
            crate::common::now_ns()
        ));
        std::fs::create_dir_all(&base).unwrap();

        // Attempt 1 writes 503 to stderr.log.
        record_attempt_stderr_offset(&base, 1);
        append(base.join("stderr.log"), "HTTP 503 Service Unavailable\n").unwrap();
        assert!(matches!(
            ended_by_kind(&base, 1),
            Some((Kind::Gateway, ref msg)) if msg.contains("503")
        ));

        // Attempt 2 starts after the 503, has a transient tool_error earlier in the turn,
        // and ends with a permanent turn_error (`model_not_found`) plus benign stderr.
        record_attempt_stderr_offset(&base, 2);
        append(base.join("stderr.log"), "process exited with status 1\n").unwrap();
        append(
            base.join("events.jsonl"),
            &format!(
                "{}\n{}\n",
                serde_json::json!({"e":"tool_error","attempt":2,"tool":"bash","detail":"503 Service Unavailable"}),
                serde_json::json!({"e":"turn_error","attempt":2,"detail":"model_not_found: nonexistent-model"})
            ),
        )
        .unwrap();
        assert_eq!(
            ended_by_kind(&base, 2),
            None,
            "permanent turn_error must halt scanning before tool_error or prior attempt stderr"
        );

        // Attempt 3 starts after attempt 2 with no new stderr and no transient events:
        // stale attempt-1 503 in stderr.log must NOT leak into attempt 3.
        record_attempt_stderr_offset(&base, 3);
        append(
            base.join("events.jsonl"),
            &format!(
                "{}\n",
                serde_json::json!({"e":"turn_error","attempt":3,"detail":"unexpected application failure"})
            ),
        )
        .unwrap();
        assert_eq!(
            ended_by_kind(&base, 3),
            None,
            "attempt 1 stderr 503 must not leak into attempt 3"
        );

        // Attempt 1 still resolves cleanly to its own slice.
        assert!(matches!(
            ended_by_kind(&base, 1),
            Some((Kind::Gateway, ref msg)) if msg.contains("503")
        ));

        let _ = std::fs::remove_dir_all(&base);
    }
}
