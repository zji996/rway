const LAUNCH: &[(&str, &str)] = &[
    ("words", "Prompt text (or use --prompt / --prompt-file)."),
    ("--prompt TEXT", "Prompt text."),
    ("--prompt-file FILE", "Read the prompt from FILE, or - for stdin."),
    ("--tier scout|review|write", "Purpose: scout reads/explores/summarizes; review reads for rigorous review/root causes; write changes code with acceptance. All three tiers must resolve. May combine with --model; scout/review imply read-only. Without either, infer review for reads or write for writes, with a visible notice and status marker. Transient failures without changes may retry on the next different model in this tier."),
    ("--name NAME", "Short label in the run id (default: first clause of the prompt, up to 24 characters)."),
    ("--workdir DIR", "Agent working directory (default: cwd)."),
    ("--image PATH", "Attach an image; repeatable. Never changes the selected model. Pi images=no exits 2: add image to that model's input in Pi models.json, or choose an image-capable --model. Empty Pi list skips the guard."),
    ("--share PATH", "Share a read-only input path; repeatable. Inside the repository, link at the same relative worktree path."),
    ("--read-only", "No writes: Pi uses read-only tools; --shell adds bash in an isolated snapshot. In git, reads a worktree snapshot by default."),
    ("--shell", "Read-only investigation with bash (logs, read-only queries), in a git snapshot only. File changes reject the task; never apply."),
    ("--in-place", "Read-only: read the live working tree. Writes: override defaults.worktree and write in place."),
    ("--accept COMMAND", "Shell command run after a write task; overrides .delegate.json accept."),
    ("--accept-also COMMAND", "Append task tests with && after --accept or the configured default; repeatable, ordered. Runs alone if no base command exists."),
    ("--no-accept", "Disable the default acceptance command; conflicts with --accept-also."),
    ("--protect PATH", "Protect a repository-relative file or directory prefix (trailing /); repeatable. Changes reject before acceptance; generated.paths overlaps allow only generator output, checked on completion."),
    ("--protect-reason PATH REASON", "Protect a path with its reason; repeatable. Report necessary protected changes instead of bypassing protection."),
    ("--allow PATH", "Open a protected path for this run and its replies only; repeatable, inside a protected path. Directories may use a trailing /. Echoed at start."),
    ("--hide-accept", "Keep the acceptance command from the agent for blind verification."),
    ("--accept-timeout DURATION", "Optional acceptance command limit (default: .delegate.json acceptTimeout, else unlimited; silent accept emits stall_warning)."),
    ("--evidence COMMAND", "Run after successful acceptance or answer; records evidence without changing state or exit code."),
    ("--no-evidence", "Disable the default evidence command."),
    ("--no-remote", "Disable SSH remote execution for this run and its replies (same as RWAY_REMOTE=0 / DELEGATE_REMOTE=0)."),
    ("--gpu ID|TAG|auto", "Bind this run to a managed single-GPU slot from user config gpus[] (exact id hard-pins the card; tag or auto picks by gpus[] priority and allows dynamic same-host fallback). Replies inherit the bound card; scoutFirst and automatic read-only review never occupy GPU slots."),
    ("--no-gpu", "Disable GPU binding for this run and its replies (overrides repository gpu.default; same as RWAY_GPU=0 / DELEGATE_GPU=0)."),
    ("--no-brief-check", "Skip the read-only static brief preflight check on backtick paths and symbols (also configurable via .delegate.json briefCheck: false)."),
    ("--no-scout", "Skip the default read-only scout-first map pass for worktree write tasks and cost:high read-only reviews (also configurable via .delegate.json scoutFirst: false). Emits a stderr cost warning for cost:high read-only runs with no --map/--image/--in/--verify-fixes."),
    ("--map RUN|FILE", "Reuse an existing scout/review run's result (or wait on a same-repo running/queued read-only scout/review/探路-* run to share one map across parallel writers) or a local map file as the writer's scout handoff note (implies --no-scout; fail-closed if missing, invalid, non-read-only active, cross-repo active, unreadable, empty, or if the waited-on scout fails/cancels). Records mapSource/mapBaseCommit and appends a drift warning below the map if mentioned files changed before writer start. Use when multiple writers edit the same area; avoid when writers touch unrelated areas or an earlier writer will heavily rewrite code a later writer edits (separate scouts are more accurate)."),
    ("--evidence-timeout DURATION", "Evidence command limit excluding queue time (default: 30m)."),
    ("--max-answer CHARS", "Ask for this answer length; failed compression displays a bounded excerpt and preserves the full result."),
    ("--timeout DURATION", "Optional limit for each attempt; no default. Stall guards remain active."),
    ("--retries N", "Malformed-answer reruns, 0-3 (default: 1)."),
    ("--provider NAME", "Pi provider for --model."),
    ("--model ALIAS", "Exact registered alias or full id, else unique case-insensitive substring of aliases/full ids in config models. Unregistered Pi models are never candidates. May combine with --tier; pins the model and disables automatic model changes. Do not append :thinking."),
    ("--review-model ALIAS", "Override the automatic reviewer model for this run (precedence: --review-model > repo review.model > user review.model > review tier). Falls back to review tier with a card notice if unavailable."),
    ("--review-full", "Force full net diff review on every review round of this run instead of incremental review or sync-round skip."),
    ("--overflow next|queue", "At model capacity: queue for the selected model (default), or explicitly allow the next tier candidate. Overrides rule overflow for this launch; pinned --model still queues."),
    ("--class build|hard|review|design", "Select default thinking when --thinking is omitted (build|review -> medium, hard|design -> high), pick classModels.<class> when configured (unless --model is set), and show user-local fit card advice ({cli} fit)."),
    ("--thinking LEVEL", "off|minimal|low|medium|high|xhigh. Environment > CLI > tier rule > alias thinking > config thinking > backend default; independent of the model name."),
    ("--allow-parallel-writes", "Allow concurrent write runs in one workdir."),
    ("--worktree", "Write in a detached git worktree seeded from the current tree; merge with apply."),
    ("--in RUN", "Read-only: review a separate snapshot of a finished RUN's worktree."),
    ("--verify-fixes RUN", "Read-only incremental re-review against a previous finished isolated read-only review RUN: pins prev.meta.base.tree under refs/delegate/<run-id>/verify-from, injects previous conclusion (<=6 KB inline + full file pointer) and two-tree diff (<=24 KB inline or bounded index), short-circuits with zero model calls when prevTree == currentTree. Mutually exclusive with write mode, reply, --map, --in-place, and --tier scout; implies --no-scout."),
    ("--work ID", "Attach this run to a persistent work item (e.g. W019); replies inherit workId automatically."),
    ("--card TITLE", "Create a new work item (Wxxx) with TITLE and attach this write run in one step (auto-closes on apply/land). Mutually exclusive with --work, --no-card, and --read-only."),
    ("--no-card", "Opt out of automatic work item creation for this write run (overrides autoCard / --tier write auto-card)."),
];

const COLLECT: &[(&str, &str)] = &[
    (
        "--max DURATION",
        "Stop waiting after this long; exit 75 if still running. Claude Code and agy default to a 50m check-in when omitted.",
    ),
    ("--progress", "Also print writes, errors, and retries."),
    (
        "--full",
        "Print the whole answer instead of the abbreviated head and tail.",
    ),
];

const REPLY: &[(&str, &str)] = &[
    ("run", "Target run to continue (if finished) or append to (if active). A write timeout continuation does not consume maxRework."),
    ("words", "Follow-up message (or use --prompt / --prompt-file)."),
    ("--prompt TEXT", "Follow-up message text."),
    ("--prompt-file FILE", "Read the message from FILE, or - for stdin."),
    ("--name NAME", "Short label in the new run id."),
    ("--image PATH", "Attach an image; repeatable. Never changes the selected model. Pi images=no exits 2: add image to that model's input in Pi models.json, or choose an image-capable --model. Empty Pi list skips the guard."),
    ("--accept COMMAND", "Replace the parent's acceptance command; '' removes it."),
    ("--accept-also COMMAND", "Append with && after --accept or the inherited acceptance command; repeatable, ordered. Runs alone if no base command exists."),
    ("--no-accept", "Remove the parent's acceptance command; conflicts with --accept-also."),
    ("--protect / --protect-reason", "Protected paths and reasons are inherited from the previous run and cannot be changed in reply."),
    ("--allow PATH", "Open a protected path for this reply and its follow-up replies only; repeatable, inside a protected path. Directories may use a trailing /. Echoed at start."),
    ("--hide-accept", "Keep the acceptance command from the agent."),
    ("--accept-timeout DURATION", "Optional acceptance command limit (inherited; default: .delegate.json acceptTimeout, else unlimited)."),
    ("--evidence COMMAND", "Replace the inherited evidence command; failure never changes state or exit code."),
    ("--no-evidence", "Remove the inherited evidence command."),
    ("--no-remote", "Disable SSH remote execution for this reply and follow-up replies (same as RWAY_REMOTE=0 / DELEGATE_REMOTE=0)."),
    ("--gpu ID|TAG|auto", "Migrate this reply to a different managed GPU slot (default inherits the parent run's bound GPU)."),
    ("--no-gpu", "Detach GPU binding for this reply and follow-up replies."),
    ("--no-brief-check", "Skip the read-only static brief preflight check on backtick paths and symbols for this reply."),
    ("--evidence-timeout DURATION", "Evidence command limit (inherited; default: 30m)."),
    ("--max-answer CHARS", "Ask for this answer length; above 1.5 times the limit, continue the session once to compress. Keep the original on failure."),
    ("--timeout DURATION", "Optional limit for the attempt; no default. Stall guards remain active."),
    ("--fresh", "Start a new session with only this message; after apply, a new worktree starts from current HEAD."),
    ("--sync", "Force-merge the caller's later changes into the conversation worktree before replying; conflicts stop the reply (default auto-sync keeps the old baseline on conflict)."),
    ("--sync=agent", "Hand text conflicts to the colleague to resolve first (remaining markers fail acceptance); gitlink conflicts default to mainline, generated-file conflicts prompt regeneration, and other binary/structural conflicts still stop the reply."),
    ("--no-sync", "Skip automatic baseline sync on reply and keep the worktree's existing baseline."),
    ("--review-full", "Force full net diff review for this reply instead of incremental review or sync-round skip."),
    ("--when-done", "Compatibility alias (default behavior for active runs): append to the running run's mailbox for turn-boundary delivery in the same session, falling back to a new round after settlement if the final turn is already closing. Visible in status/card/TUI; stop cancels pending appends. Cannot combine with --wait or --now."),
    ("--now", "Active run only (on finished runs, behaves like normal reply with a notice): before stopping, verifies the run can continue in the same session and worktree; refuses without changing state if not continuable (e.g. archived, missing session, or worktree not ready). During two-step scouting, does not interrupt the scout and queues the message into the writer's first prompt instead. Otherwise immediately stops the current round, merges any undelivered appends in order with this message, and launches the next round in the same session and worktree (keeping worktree changes). When to use: direction changed and you need the colleague to stop right away. Cost: the current in-progress step is discarded. Combinable with --wait; mutually exclusive with --when-done."),
    ("--wait", "Wait for the reply's outcome and answer instead of returning after launch."),
    ("--tier scout|review|write", "Continue on this purpose tier; may combine with --model. Ordinary replies keep the saved model and thinking."),
    ("--model ALIAS", "Continue on a registered model alias or full id; unique registry substring accepted."),
    ("--overflow next|queue", "Override model-capacity behavior when selecting a tier; default queue. Ordinary replies keep their model and queue. Replies have priority over new starts."),
    ("--thinking LEVEL", "Change thinking independently: off|minimal|low|medium|high|xhigh."),
    ("--minor", "Write conversations: a short fix (message up to 600 characters) outside the rework budget; a round that changes more than 60 lines counts after all."),
    ("--over-limit REASON", "Write conversations: reply past the .delegate.json maxRework budget (default 1) and record why."),
];

pub(crate) const COMMANDS: &[(&str, &str)] = &[
    ("init", "First-run setup: detect/import host agy login and write recommended strategy preset (config.json + fit.json) without overwriting existing user config."),
    ("start", "Create a background run and return at once; capacity shortages queue automatically."),
    ("run", "Start, then wait for the outcome and answer."),
    (
        "reply",
        "Append a follow-up to an active run (delivered at turn boundary in the same session), or continue a finished run in the background.",
    ),
    ("wait", "Wait for runs or events (--since SEQ); print outcomes, answers, or new cursor."),
    (
        "work",
        "Manage the machine-wide unified work table (<state>/work.jsonl): list, show, add, wait (--kind/--after-applied), close, drop, defer, claim, unclaim, import-md, import-dag.",
    ),
    (
        "fill",
        "Inspect auto-fill concurrency statistics and stop-line alerts (fill stats [--since 24h]).",
    ),
    (
        "quota-shadow",
        "Reconcile shadow-mode quota_would_hold events against real 429 quota failures (recall & false-positive rate).",
    ),
    (
        "hook",
        "Native Stop/PreToolUse hook kernels (hook check, hook pre-tool-use), prioritized pending backlog (hook pending), and weekly telemetry (hook stats).",
    ),
    (
        "hosts",
        "Print the controller host capability and protocol table (claude, agy, codex, pi, plus ignored skill-only hosts).",
    ),
    (
        "install-hooks",
        "Idempotently install or uninstall {cli} Stop/PreToolUse hooks for a supported controller host (--host claude|agy|codex|pi).",
    ),
    (
        "events",
        "Show or follow the machine-wide append-only event stream (--since, --follow, --rebuild, --json).",
    ),
    (
        "tail",
        "Show or follow a single run's live activity log (events.jsonl; alias: log).",
    ),
    ("log", "Alias of tail."),
    (
        "queue",
        "Manage the deterministic DAG continuation queue (add, list, remove/cancel).",
    ),
    (
        "sign",
        "Sign a run's controllerReviewPaths diff SHA-256 hash (or --check validity; invalidated on any edit).",
    ),
    (
        "card",
        "Show a one-screen merge review card (L1: summary, risk items, tests/acceptance layers, folded changes, next steps).",
    ),
    (
        "status",
        "Show counts and concise one-line status across registered repos (status <run> expands rounds, paths, and remote tail); --all lists all chains (collapsed in human output; --json keeps every round).",
    ),
    ("list", "Alias of status."),
    (
        "snapshot",
        "Zero-lock, zero-subprocess JSON snapshot of all repos, runs, work items, events, lane, DAG queue, merges, and radar candidates.",
    ),
    (
        "note",
        "Attach, list, or complete post-merge todos on a run or reply chain (survives clean until --done).",
    ),
    (
        "handoff",
        "Write one-page Markdown handoff (.local/run/delegate/HANDOFF.md) for uncleaned, unmerged runs and pending todos.",
    ),
    (
        "history",
        "Search per-repository finished run index (oldest first) by keywords, --since, or --state.",
    ),
    (
        "show",
        "Print a run's Layer-2 summary (prompt, conclusion, acceptance, post-apply commits, chain, archive).",
    ),
    (
        "board",
        "Print (and refresh) the automatically maintained workspace delegation board Markdown.",
    ),
    (
        "tui",
        "Launch the interactive terminal dashboard (execs {cli}-tui if installed).",
    ),
    ("result", "Print a run's full answer."),
    ("diff", "Show a run's changes as a git diff."),
    ("files", "List repo-relative files changed by a run (one per line, works after apply/clean)."),
    ("patch", "Print retained patch, optionally filtered by path."),
    (
        "land",
        "One-step apply -> verify (mergeAccept or accept) -> stage full chain files -> commit with Delegate-Run trailer -> clean worktree.",
    ),
    (
        "apply",
        "Merge a worktree conversation into the source tree (uncommitted by default; pass --commit to squash-commit).",
    ),
    (
        "reaccept",
        "Rerun acceptance (optionally with a new command) in-place on a rejected acceptFailed write run and resume the review funnel.",
    ),
    (
        "merge",
        "Serially integrate delivered runs in an isolated integration worktree, run per-run accept + mergeAccept, and write merge-report.md ({cli} apply --keep-commits <merge-run> to land).",
    ),
    (
        "radar",
        "Deterministic collect + fingerprint; on change runs a read-only scout to update <state>/radar/<repo>/board.md; pick <id> drafts a brief without dispatching.",
    ),
    (
        "busy",
        "Query live resource occupants (exit 0 busy, 1 idle).",
    ),
    ("lane", "Queue a heavy command with other machine checks."),
    ("remote", "Check SSH remote heavy-command execution (remote check)."),
    (
        "gpu",
        "Manage multi-machine single-GPU compute slots (`gpu status|list|show|pick|exec|drain|disable|enable|check`): PCI Bus ID verification, per-card flock queues, localhost direct execution, and remote slice/MemoryMax/CPUQuota isolation.",
    ),
    ("config", "Show merged effective configuration, including remote."),
    ("stop", "Terminate runs."),
    ("adopt", "Transfer a run (and every round in its reply chain) to the current caller session."),
    ("mark-applied", "Mark a manually merged/committed run as applied against a verified source commit."),
    ("clean", "Delete finished runs."),
    (
        "disk",
        "Check build-cache disk health (disk status) or run liveness-aware zero-cost cleanup and whole-disk global LRU pruning (disk prune [--dry-run] [--json]).",
    ),
    (
        "colab",
        "Monitor Colab GPU balance/rate/sessions with idle detection (`colab status`), stop runtimes (`colab stop`), and manage isolated concurrent multi-account slots with load-balanced selection (`colab login|import|list|pick|use`).",
    ),
    (
        "table",
        "Inspect, refresh, or snooze repository-level read-only external tables declared in .delegate.json (`tables`).",
    ),
    ("fit", "Show or update the four-class model suitability & cost card (fit set; fit bench review; fit stats; fit --json)."),
    (
        "route",
        "Explain, promote, and rollback unified model routing (`route explain ...`, `route promote <role> <alias>`, `route rollback`).",
    ),
    (
        "tiers",
        "Show purpose rules and registered aliases with Pi capabilities; configure --scout/--review/--write, --alias, --thinking.",
    ),
    (
        "probe",
        "Check each tier model's connectivity through Pi itself before dispatching.",
    ),
    (
        "agy",
        "Manage local Antigravity CLI (agy) accounts: agy login [<id>] (local ~/.gemini only), agy account list|status|pick|add|use|note|remove|import-agy-swap|restore-entry.",
    ),
    (
        "completion",
        "Print shell completion script (`{cli} completion bash`; add `eval \"$({cli} completion bash)\"` to ~/.bashrc).",
    ),
    (
        "usage",
        "Summarize local agy token usage by account, day, run, or repo (author vs reviewer split, uncounted running runs listed separately).",
    ),
    (
        "lines",
        "Count total HEAD lines, size budget (.iteration-speed.json), and 24h/7d diff stats across registered repos; `lines baseline` writes size.prodBaseline/prodAllowance.",
    ),
    (
        "escapes",
        "Summarize post-merge escaped defects from `Fixes-Run:` trailers by reviewer model, author model, and task class.",
    ),
    (
        "speed",
        "Calibrate wall-clock estimation parameters (t_chain, t_crit, P_eff, T_merge) per repo from events.jsonl, run rolling --backtest, and track drift.",
    ),
    (
        "step",
        "Run a named verification step and skip it when identical scoped git inputs and --key facts already passed (compatible with iteration-speed step).",
    ),
    (
        "steps",
        "Show each step's last result and median of the last 5 passes for this repository (compatible with iteration-speed steps).",
    ),
    (
        "gate",
        "Run a command against a duration budget (.delegate.json/.iteration-speed.json), exit 3 if over budget, warn on >30% regression, and log numeric Cargo summaries + CPU ms.",
    ),
    (
        "eta",
        "Zero-token, lock-free ETA projection for a run, work item, work DAG (--work), or queue DAG (--queue) with stop-clock blocker attribution.",
    ),
    (
        "protocol",
        "Print the harness protocol version, caller and agents as JSON.",
    ),
    (
        "help",
        "Show compact core help, full command list (`help --all`), or help for a specific command (`help <command>`).",
    ),
];

/// Default first-screen core commands shown by `rway --help` (12 highest-frequency commands).
pub(crate) const CORE_COMMAND_NAMES: &[&str] = &[
    "start", "status", "wait", "result", "card", "diff", "land", "reply", "stop", "work", "board",
    "tui",
];

/// Soft-retired compatibility commands (kept 100% functional in CLI, hidden from default `--help`,
/// grouped under Compatibility in `help --all`; prefer `work` and `board`).
pub(crate) const COMPAT_COMMAND_NAMES: &[&str] = &["queue", "note", "handoff", "list"];

fn brand_help(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains("{cli}") {
        return std::borrow::Cow::Borrowed(text);
    }
    std::borrow::Cow::Owned(text.replace("{cli}", crate::common::cli_name()))
}

fn write_line(out: &mut impl std::io::Write, line: &str) -> bool {
    match writeln!(out, "{line}") {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => false,
        Err(_) => false,
    }
}

fn options(out: &mut impl std::io::Write, rows: &[(&str, &str)]) -> bool {
    for (name, description) in rows {
        let name = brand_help(name);
        let description = brand_help(description);
        let mut line = format!("  {name:<26} ");
        let indent = " ".repeat(29);
        for word in description.split_whitespace() {
            if line.len() + word.len() + 1 > 100 && line.len() > indent.len() {
                if !write_line(out, line.trim_end()) {
                    return false;
                }
                line = indent.clone();
            }
            line.push_str(word);
            line.push(' ');
        }
        if !write_line(out, line.trim_end()) {
            return false;
        }
    }
    true
}

fn command_entry(name: &str) -> Option<(&'static str, &'static str)> {
    COMMANDS.iter().copied().find(|(n, _)| *n == name)
}

pub fn print_top(show_all: bool) {
    let cli = crate::common::cli_name();
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    if !write_line(&mut out, &format!("Usage: {cli} [-h] [--version] <command> [options]\n")) {
        return;
    }
    if !write_line(&mut out, "Background multi-agent delegation orchestrator (compat alias: delegate): dispatch verifiable scout/review/write tasks to Pi or agy colleagues and review by results.\n") {
        return;
    }
    let core_rows: Vec<(&str, &str)> = CORE_COMMAND_NAMES
        .iter()
        .filter_map(|name| command_entry(name))
        .collect();
    if show_all {
        let extra_rows: Vec<(&str, &str)> = COMMANDS
            .iter()
            .copied()
            .filter(|(n, _)| !CORE_COMMAND_NAMES.contains(n) && !COMPAT_COMMAND_NAMES.contains(n))
            .collect();
        let compat_rows: Vec<(&str, &str)> = COMPAT_COMMAND_NAMES
            .iter()
            .filter_map(|name| command_entry(name))
            .collect();
        if !write_line(&mut out, &format!("Core commands ({}):", core_rows.len()))
            || !options(&mut out, &core_rows)
            || !write_line(&mut out, &format!("\nAdditional & ops commands ({}):", extra_rows.len()))
            || !options(&mut out, &extra_rows)
            || !write_line(
                &mut out,
                "\nCompatibility / legacy commands (prefer `work` & `board`):",
            )
            || !options(&mut out, &compat_rows)
        {
            return;
        }
    } else if !write_line(&mut out, &format!("Core commands ({}):", core_rows.len()))
        || !options(&mut out, &core_rows)
        || !write_line(
            &mut out,
            &format!(
                "\nMore commands: run `{cli} help --all` to list all {} commands (ops, config, accounts, and compatibility aliases).",
                COMMANDS.len()
            ),
        )
    {
        return;
    }
    if !write_line(&mut out, "\nOptions:")
        || !options(
            &mut out,
            &[
                ("-h, --help", "Show this help (`help --all` for all commands)."),
                ("--version", "Show the Cargo package version."),
            ],
        )
    {
        return;
    }
    if !write_line(&mut out, "Capacity: maxActive=32 and repoMaxActive=0 (unlimited) are runaway guards; model maxActive, maxHeavy (default: max(2, (available_threads - 2) / 12), memory/IO guard) and available memory are the actual throttles; local CPU concurrency uses a shared jobserver FIFO (<state>/jobserver.fifo, budget - maxHeavy tokens) with an in-process per-command proxy FIFO dynamically fair-sharing by seniority (weights 1, 1/2, 1/4…, floor 2; override cap with heavyJobs). Shortages queue without a timeout or new worktree/pool claim. status shows queue reason/ahead/since; queued runs have no runtime elapsed. stop cancels. Lost supervisors/reboots leave crashed runs, like deferred runs; no automatic recovery.") {
        return;
    }
    if !write_line(&mut out, "\nStates: waiting | running | delivered (accept passed) | answered (no --accept) | rejected (accept failed or protected path changed) | malformed (empty or leaked tool call after reruns) | failed | timeout | stalled | killed | stopped | crashed | needs-redispatch (legacy --after run from 6.21.x).") {
        return;
    }
    if !write_line(
        &mut out,
        "An interrupted upstream (cut stream, TLS/EOF/reset or timed-out connection, 502/503/504, a 429 Pi did not retry) is not the task failing: the run waits 15s/45s/120s, checks the model through `probe`'s path, and continues the same session up to 3 times (DELEGATE_RESUME_BACKOFF, `0` off); `status --json` reports `resumes` and `transientError`. Auth failures, 400s and missing models are not retried.",
    ) {
        return;
    }
    if !write_line(
        &mut out,
        "Exit: 0 delivered/answered, 1 other finished/failed, 2 usage, 3 conflict or unresolved conflict markers, 75 still running at --max, 76 already covered by another waiter (with --exclusive), 77 agentDeny shim refusal.",
    ) {
        return;
    }
    if !write_line(&mut out, ".delegate.json agentDeny: argv prefixes by default; exact: true matches the whole argv. No global-option normalization. Acceptance/evidence/setup/apply use remote-only shims when enabled; caller lane stays local. Shims have no environment bypass.") {
        return;
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    match crate::config::load(crate::common::git_top(&cwd).as_deref()) {
        Ok(config) => {
            if !write_line(&mut out, &format!("Remote: {} (user remote.host; --no-remote or RWAY_REMOTE=0 / DELEGATE_REMOTE=0 disables; remote.light routes light commands to an independent remote light lane; remote check probes)", config.value["remote"])) {
                return;
            }
        }
        Err(error) => eprintln!("{cli} config: {error}"),
    }
    let _ = write_line(&mut out, "Runs: $RWAY_RUNS / $DELEGATE_RUNS or <git root of cwd>/.local/run/delegate (old .local/run/pi runs remain readable).");
}

pub fn print(command: Option<&str>) -> bool {
    let Some(command) = command else {
        print_top(false);
        return true;
    };
    let cli = crate::common::cli_name();
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    let Some((usage, description, rows)) = command_spec(command) else {
        return false;
    };
    if !write_line(&mut out, &format!("Usage: {cli} {command} {}\n", brand_help(usage))) {
        return true;
    }
    if !write_line(&mut out, &format!("{}\n", brand_help(description))) {
        return true;
    }
    if !write_line(&mut out, "Options:")
        || !options(&mut out, &[("-h, --help", "Show this help.")])
        || !options(&mut out, rows)
    {
        return true;
    }
    if matches!(command, "start" | "run" | "reply" | "stop")
        && !options(
            &mut out,
            &[(
                "--json",
                "Print complete JSON fields instead of concise status lines.",
            )],
        )
    {
        return true;
    }
    if matches!(command, "run" | "reply" | "wait") {
        let _ = options(&mut out, COLLECT);
    }
    true
}

pub fn usage_line(command: &str) -> Option<String> {
    let cli = crate::common::cli_name();
    let (usage, _, _) = command_spec(command)?;
    if usage.is_empty() {
        Some(format!("{cli} {command}"))
    } else {
        Some(format!("{cli} {command} {}", brand_help(usage)))
    }
}

pub(crate) type CommandSpec = (&'static str, &'static str, &'static [(&'static str, &'static str)]);

pub(crate) fn command_spec(command: &str) -> Option<CommandSpec> {
    let spec: (&str, &str, &[(&str, &str)]) = match command {
        "start" => ("[options] [words ...]", "Launch in the background and return at once.", LAUNCH),
        "run" => ("[options] [words ...]", "Start, then wait for the outcome and answer.", LAUNCH),
        "reply" => ("[options] run [words ...]", "Continue a finished run in the background, inheriting its agent, workdir, and worktree by default. Use --wait to collect its answer.", REPLY),
        "wait" => ("[options] [runs ...]", "With no run arguments, return once the next run finishes and print its answer (across all repositories for this session by default; pass --current-repo to limit to this repository). Repeat the same command for the next result. With --since SEQ, wait for new events past SEQ and return the new cursor.", &[
            ("runs", "Run ids or directories. With no arguments, collect active and undelivered runs from this caller across all repositories when known."),
            ("--since SEQ", "Wait on the machine-wide event stream and return only events with seq > SEQ plus the new cursor (records read cursor for Stop hook)."),
            ("--current-repo", "Restrict untargeted wait to runs in the current repository only."),
            ("--all", "Select runs regardless of caller (including with --machine); without --any/--stream, also wait for ALL selected runs (up to 50m per call). Timeout lists pending names."),
            ("--machine", "Collect active and waiting runs registered across all repositories on this machine for the current caller (pass --all to include all sessions)."),
            ("--exclusive", "Skip runs already waited on by another live waiter and exit 76 when all are covered (default attaches and waits for the same runs)."),
            ("--json", "Print complete JSON fields instead of concise status lines."),
            ("--no-result", "Print only the outcome line."),
            ("--any", "Return once any selected run finishes or asks a question (the default for no arguments and named runs); lists every run settled since the previous wait (full answer for the first, one-line summary + result command for the rest)."),
            ("--until-all", "Wait until every selected run finishes before returning; Alias of --all for waiting semantics."),
            ("--ignore-stall", "Do not return early on stall_warning events; keep waiting until a run finishes, asks a question, or --max times out."),
            ("--stream", "Print one outcome line per run as each finishes (answers are read with wait <run>) and exit when none is left; without run arguments it also picks up runs this caller starts meanwhile. For hosts that turn each output line into a notification."),
        ]),
        "events" => ("[--since SEQ] [--follow] [--rebuild] [--json] [--redact]", "Show, follow, or rebuild the machine-wide append-only event stream (<state_dir>/events.jsonl). Human-readable non-follow reads advance the caller cursor in cursors.json; --json and --follow leave it unchanged.", &[
            ("--since SEQ", "Only show events with seq > SEQ."),
            ("--follow, -f", "Keep following newly appended events until interrupted."),
            ("--rebuild", "Reconstruct events.jsonl from existing run meta/summary files across known repos."),
            ("--json", "Print raw JSONL event lines."),
            ("--redact", "Whitelist-redact output events: skip private/owner work events and strip paths, commands, accounts, and logs."),
        ]),
        "tail" | "log" => ("<run> [-n N] [--raw] [-f|--follow]", "Show or follow a single run's activity log (<run_dir>/events.jsonl). Alias: `log`.", &[
            ("run", "Run id, slug, or directory."),
            ("-n, --lines N", "Number of recent event lines to print (default: 30; 0 skips history when following)."),
            ("--raw", "Print raw JSONL lines from events.jsonl without formatting."),
            ("-f, --follow", "Follow an active run until it leaves active states (Ctrl-C to stop)."),
        ]),
        "queue" => ("<add|list|remove|cancel> [options]", "Deterministic DAG continuation queue: automatically dispatches the next step with zero LLM calls when upstream runs deliver and pass acceptance (plus review PASS when present), or pauses and emits queue_paused on failure/question/NEEDS_CONTROLLER.", &[
            ("add <name>", "Add a queued step: --after <run|name> (repeatable/comma-separated) --prompt-file <FILE> [{cli} start options...]."),
            ("list [--all] [--json]", "List queued, dispatched, and paused DAG items."),
            ("remove|cancel <name>", "Cancel queued item(s)."),
        ]),
        "sign" => ("[--check] [--json] [<run>]", "Record (or --check) the controller sign-off SHA-256 hash over a run's controllerReviewPaths diff. Any 1-byte change to matched paths invalidates the signature.", &[
            ("run", "Run id, name, or directory (default: last)."),
            ("--check", "Verify existing sign.json against the current diff without modifying (exit 0 valid/not required, 1 unsigned or invalidated)."),
            ("--json", "Print structured JSON output."),
        ]),
        "merge" => ("[--ready | <run>...] [--name NAME] [--json] | list [--all] [--json]", "Serially 3-way merge runs into an isolated integration worktree based on source HEAD. Regenerates generated.paths on generated.inputs hits, runs per-run accept and final mergeAccept through lane, preserves original commit titles with Delegate-Run trailers, skips & rolls back on conflict/red test/protected/unsigned or invalidated controllerReviewPaths, marks autoMerge eligibility, and writes merge-report.md.", &[
            ("--ready", "Select all unapplied delivered runs in this repository with passed acceptance and review PASS (or validly signed controllerReviewPaths)."),
            ("--name NAME", "Label for the integration merge run (default: merge)."),
            ("list [--all] [--json]", "List recorded merge runs and reports (--all across repositories)."),
            ("--json", "Print structured JSON output."),
        ]),
        "radar" => ("[run] [--force] [--dry-run] [--json] | list|board [--all] [--json] | pick <id> [--out PATH] [--json] | schedule [--repo PATH]", "Run deterministic radar.collect commands and fingerprint their output; exit with zero tokens when unchanged, or launch a read-only scout (scout tier) to add evidence-anchored candidates to <state>/radar/<repo>/board.md.", &[
            ("run [--force] [--dry-run]", "Collect and fingerprint; run read-only scout when changed (--force ignores unchanged fingerprint; --dry-run prints collected output without calling a model)."),
            ("list | board [--all] [--json]", "List candidates from <state>/radar/<repo>/board.md (--all across repositories)."),
            ("pick <id> [--out PATH]", "Generate a task brief draft for candidate <id> without auto-dispatching."),
            ("schedule [--repo PATH]", "Print systemd user timer and cron installation instructions (00:30-04:30 every 2h) without installing."),
        ]),
        "status" | "list" => ("[--all] [--all-repos] [--json] [--files] [runs ...]", "Show a counts line plus concise one-line status for runs needing action in the current Git repository by default (or machine-wide outside Git / with --all-repos) and a footer pointing to {cli} history. Passing run names looks up runs across repositories and appends indented path and todo details.", &[
            ("runs", "Run ids or directories (default: actionable runs and pending todos)."),
            ("--all", "List all runs including finished ones (within the current Git repository unless --all-repos is also given; human output collapses reply chains to one line; --json emits every round)."),
            ("--all-repos", "Show runs and work summary across all registered repositories instead of scoping to the current Git repository."),
            ("--json", "Print JSON status without the files array (pass --files to include files)."),
            ("--files", "With --json, include the full files array."),
        ]),
        "work" => ("[list|show|add|ask|wait|close|reopen|drop|defer|wake|claim|unclaim|ack-drop|probe|amend|import-md|import-dag] ...", "Machine-wide unified work table (<state>/work.jsonl) with 7 states (attention/ready/verify/active/blocked/deferred/done), value classes (feat|unblock|infra|docs), owner items (Q/D), long-running goal loops (--goal/probe/amend), structured wait_on (including run_applied/work_applied and owner:Qxx), 6-column table & card views, DAG import, and value-quota auto-fill.", &[
            ("[--owner] [--all] [--all-repos] [--state ST] [--repo NAME] [--rebuild] [--json]", "Show Layer-0 summary + 6-column table scoped to the current Git repository by default (--all-repos for machine-wide view; items missing class show 缺类别; --owner renders owner items grouped by 动手/点头/看卡/方向 with wait age and blocking downstream + folded 暂缓/已否; default folds blocked/deferred)."),
            ("show <Wxx|Qxx|Dxxx|R:id> [--json]", "Show Layer-2 work item card with class, files, wait_on status, owner details, linked runs, artifacts, followups, and Layer-3 original pointers."),
            ("ask [nod|act|card|direction] \"<question>\" [--kind K] [--title TEXT] --rec TEXT --if-undecided TEXT --cost TEXT [--blocks Wxx[,Wyy]] [--drop-path PATH] [--brief FILE] [--repo DIR] [--class C] [--qid Qxx|Dxxx] [--json]", "Create an owner desk item (Q/D; default kind: nod; direction exempts --rec/--if-undecided/--cost) and optionally atomically attach owner:Qxx to --blocks target work items (clearing their deferrals)."),
            ("add \"<title>\" [--repo DIR] [--kind feat|unblock|infra|docs] [--product TAG] [--ref REF...] [--private|--no-private] [--files PATHS] [--done-when TEXT] [--needs-verify] [--brief FILE] [--goal --target-probe CMD [--guard-probe CMD...] [--protect PATH...]] [--parent W_goal] [--needs-owner nod|act|card --ask TEXT --recommendation TEXT --if-undecided TEXT --cost TEXT [--drop-path PATH]] [--verify-on COND] [--after-applied RUN|Wxx] [--after-delivered RUN] [--after-work Wxx] [--wait-owner Qxx] [--after-time TIME] [--artifact PATH] [--owner-kind act|nod|card|direction] [--qid Qxx|Dxxx] [--ask TEXT] [--recommendation TEXT] [--if-undecided TEXT] [--cost TEXT] [--drop-path PATH] [--auto -- <start-args>]", "Create a persistent work item, long-running goal item (--goal), child card (--parent W_goal), or owner item (Q/D) (--class is accepted as a compatible alias for --kind)."),
            ("wait <Wxx|Qxx|Dxxx> [--title TEXT] [--repo DIR] [--kind feat|unblock|infra|docs] [--product TAG] [--ref REF...] [--clear-refs] [--private|--no-private] [--files PATHS] [--after-applied RUN|Wxx] [--after-delivered RUN] [--after-work Wxx] [--wait-owner Qxx] [--needs-owner nod|act|card] [--after-time TIME] [--needs-verify|--no-needs-verify] [--verify-on COND] [--brief FILE] [--ask TEXT] [--recommendation TEXT] [--if-undecided TEXT] [--cost TEXT] [--drop-path PATH] [--auto -- <start-args>] [--no-auto] [--clear]", "Attach or update title / repo / kind (--class alias) / product / externalRefs / private / files / wait_on / verify_on / needs_verify / brief, create a linked owner Q item (--needs-owner), update Q item fields (--title/--ask/--recommendation/--if-undecided/--cost/--drop-path), clear wait_on (--clear), or clear auto-dispatch (--no-auto)."),
            ("close <Wxx|Qxx|Dxxx|run> --evidence \"<text>\" [--reason \"<text>\"]", "Explicitly close a work item, owner item, or run (full run id, R:<ref>, or unique prefix) with evidence (--reason is accepted as an alias for --evidence; unlocks waiting work items and auto-acks matched ownerDrop files)."),
            ("reopen <Wxx|Qxx|Dxxx> --reason \"<text>\"", "Reopen a done/dropped work item with a recorded reason, clearing closure metadata and restoring its reconciled state (verify/attention/ready/blocked)."),
            ("drop <Wxx|Qxx|Dxxx> --reason \"<text>\"", "Explicitly drop/reject a work item or owner item with a recorded reason (auto-acks matched ownerDrop files)."),
            ("defer <Wxx|Qxx|Dxxx|run> --reason \"<text>\" [--until <4h|24h|YYYY-MM-DD|ISO>] [--wake-on <cond>[,<cond>]] [--kind external|yield] [--time-only]", "Defer a work item or run with a reason, expiry time (default 24h when --wake-on or --kind yield is set), optional structured early-wake conditions (auto-attaches open Wxx mentions unless --time-only), or idle yield."),
            ("wake <Wxx|Qxx|Dxxx|run> [--reason \"<text>\"] [--json]", "Wake a deferred work item or single-run deferral early, clearing defer metadata and restoring its reconciled state (idempotent when not deferred)."),
            ("claim <run|Wxx> --note \"<what you are doing>\" [--until <2h|4h|ISO>]", "Mark a run (full run id, R:<ref>, or unique prefix) or work item as currently being handled by the controller (default reminder expiry 2h, re-surfaces on expiry rather than capping). Displays 「主控处理中：<note>（已 N 分钟）」 across status/work/TUI/Stop hook, excludes it from pending counts and Stop hook nags, and auto-clears on apply, reply, stop, clean, work close/drop/defer."),
            ("unclaim <run|Wxx>", "Manually clear the controller-handling claim marker so the item returns to normal pending status."),
            ("ack-drop [<path>|--all] [--repo DIR] [--json]", "Mark pending ownerDrop files as acknowledged so the same (mtimeNs, size) stops alerting or waking deferred items."),
            ("probe <Wxx> [--note \"<失败假设>\"] [--record-rejected <run>] [--json]", "Run guard and target probes for a --goal work item, append the result to <state>/work-probes/Wxxx.jsonl, advance bestCommit on improvement, flag regression/3-round stagnation, or auto-close/verify when passed."),
            ("amend <Wxx> [--product TAG] [--ref REF...] [--clear-refs] [--private|--no-private] [--reason \"<理由>\" --target-probe CMD [--guard-probe CMD...] [--protect PATH...]] [--json]", "Amend a work item's product/externalRefs/private metadata (no --reason required) or explicitly amend a --goal item's probe/protect contract with an audit entry in <state>/work-probes/Wxxx.jsonl."),
            ("import-md <FILE> [--dry-run] [--include-stale] [--repo DIR] [--json]", "Parse a Markdown backlog, cross-check history.jsonl for already-applied/stale items, and preview (--dry-run) or import."),
            ("import-dag <FILE> [--dry-run] [--repo DIR] [--json]", "Import a JSON DAG of work items (key/title/class/brief/doneWhen/after/files/tier/model/thinking) with after-work edges and --auto dispatch parameters; rejects entire batch on duplicate keys, cycles, or missing brief files."),
        ]),
        "fill" => ("stats [--since 24h] [--repo PATH] [--all] [--json]", "Report auto-fill concurrency statistics for the current repo's fill.target: premerge conflict rate, rework rate, peak delivered-unmerged count, lane queue time share, agy weekly quota % per 10 deliveries, read-only run count & agy share, and advisory stop-line checks (never auto-downgrades).", &[
            ("stats", "Show fill metrics and stop-line status."),
            ("--since DURATION|all", "Time window to analyze (default: 24h)."),
            ("--repo PATH", "Repository to inspect (default: current git repository)."),
            ("--all", "Aggregate across all repositories."),
            ("--json", "Print structured JSON output."),
        ]),
        "quota-shadow" => ("[--since 72h|DURATION|all] [--window MINS] [--json]", "Reconcile shadow-mode quota_would_hold events emitted by fill/work/queue against subsequent real 429 RESOURCE_EXHAUSTED quota failures, reporting recall and false-positive rate.", &[
            ("--since DURATION|all", "Time window to reconcile (default: 72h)."),
            ("--window MINS", "Override per-event lookahead window in minutes (default: event requiredMinutes clamped to 30–240m, fallback 120m)."),
            ("--json", "Print structured JSON output."),
        ]),
        "hook" => ("<check|pre-tool-use|pending|stats> [options]", "Native Stop and PreToolUse hook kernels: single-item turn-end guard (hook check), zero-Python tool-call guard (hook pre-tool-use / pre-tool), full prioritized backlog (hook pending), and weekly statistics (hook stats).", &[
            ("check", "Evaluate Stop hook and emit at most one highest-priority item (--format claude|agy|codex|json, --cwd PATH)."),
            ("pre-tool-use", "Evaluate PreToolUse hook natively without Python (alias: pre-tool; --format claude|agy|codex|json, --cwd PATH)."),
            ("pending", "List all actionable pending items across categories in priority order (--json, --cwd PATH)."),
            ("stats", "Aggregate weekly Stop hook triggers and outcomes (--weeks N, --json)."),
            ("--format FORMAT", "Output format for `hook check` / `hook pre-tool-use`: claude (default), agy, codex, or json."),
            ("--cwd PATH", "Override working directory for `hook check` / `hook pre-tool-use` / `hook pending`."),
            ("--weeks N", "Show only the most recent N weeks for `hook stats`."),
            ("--json", "Print structured JSON output."),
        ]),
        "hosts" => ("[--json]", "Print the single-source controller host table: detection rules, caller env/payload keys, skill dirs, hook config paths, Stop/PreToolUse protocols, and capabilities for claude, agy, codex, pi, plus skill-only ignored hosts (cursor, kilo).", &[
            ("--json", "Print structured JSON host table."),
        ]),
        "install-hooks" => ("--host <claude|agy|codex|pi> [--path PATH] [--stop-only] [--uninstall]", "Idempotently install or uninstall {cli} Stop and PreToolUse hooks for a supported controller host, preserving unrelated user entries and writing a .bak backup before modifying an existing file.", &[
            ("--host NAME", "Target controller host: claude, agy, codex, or pi (skill-only no-op)."),
            ("--path PATH", "Override the host's default hook configuration file path."),
            ("--stop-only", "Only install or remove the Stop hook; leave PreToolUse untouched."),
            ("--uninstall", "Remove {cli} hook entries while keeping all other user entries."),
        ]),
        "note" => ("[<run> [text ... | --done [<index> ... | --all]]] [--all] [--json]", "Thin compatibility wrapper over the unified work table (<state>/work.jsonl) for attaching, listing, or completing post-merge todos on a run or reply chain.", &[
            ("run", "Run id, name, or unique fragment (works after clean while pending todos remain). Omit to list all chains with pending todos."),
            ("text", "Todo text to append (timestamped). Omit to list notes on this chain."),
            ("--done", "Mark note(s) done: specify 1-based index(es), --all, or omit when only one pending todo remains."),
            ("--all", "With --done, complete every pending todo on the chain; with no run, include completed chains."),
            ("--json", "Print structured JSON output."),
        ]),
        "handoff" => ("[--out PATH]", "Write a one-page Markdown summary of uncleaned, unmerged runs and post-merge todos (default: <runs>/HANDOFF.md) and print both the page and its path.", &[
            ("-o, --out PATH", "Write the Markdown handoff to PATH instead of <runs>/HANDOFF.md."),
        ]),
        "history" => ("[keywords ...] [--since DURATION] [--state STATE] [--limit N] [--json]", "Query this repository's permanent history.jsonl index, oldest first. Keywords match name, prompt and conclusion (Chinese unigrams + bigrams).", &[
            ("keywords", "Filter terms matched against run id, name, prompt and conclusion."),
            ("--since DURATION", "Only include runs finished within DURATION (e.g. 14d, 24h)."),
            ("--state STATE", "Filter by state (e.g. delivered, applied, answered, rejected; comma-separated)."),
            ("--limit N", "Show at most the last N matching entries."),
            ("--json", "Print folded JSON lines instead of human summaries."),
        ]),
        "show" => ("[--json] [run]", "Print Layer-2 summary for an active, finished, cleaned/archived, or archive-expired run.", &[
            ("run", "Run id, name, or directory (default: last)."),
            ("--json", "Print structured JSON summary."),
        ]),
        "board" => ("[--path] [--resume] [--all-repos] [--repo NAME] [--json]", "Refresh and print the per-workspace delegation board Markdown (BOARD.md), or print a read-only one-screen resume summary (--resume / --json, scoped to the current Git repository by default) of active cards, pending deliveries, owner decisions, and Colab status.", &[
            ("--path", "Print the resolved board file path instead of its contents (mutually exclusive with --resume/--json)."),
            ("--resume", "Print a read-only one-screen Board resume summary (active cards and phases, pending deliveries, owner decisions, and Colab status) for new or compacted sessions."),
            ("--all-repos", "With --resume/--json, show cards, runs, owner items, and external tables across all repositories."),
            ("--repo NAME", "With --resume/--json, filter the resume summary to a specific repository path or short label."),
            ("--json", "Emit structured JSON for the Board resume summary (combinable with --resume; mutually exclusive with --path)."),
        ]),
        "tui" => ("[{cli}-tui options ...]", "Launch the interactive read-only TUI dashboard by exec'ing `{cli}-tui`.", &[
            ("options", "Forwarded directly to {cli}-tui (run `{cli}-tui --help` for flags)."),
        ]),
        "result" => ("[--path] [--no-mark] [--round N|--all|--rounds] [--json] [run]", "Print a run's full answer (or inspect preserved per-round results across rework and reply chains).", &[
            ("run", "Run id or directory (default: last)."),
            ("--round N", "Print 1-based round N from the run/chain's preserved results (oldest to newest)."),
            ("--all", "Print all preserved rounds in chronological order with round headers and original file paths."),
            ("--rounds", "List the index of preserved rounds (number, kind, original path, lines/chars) without marking read."),
            ("--path", "Print the result file path(s) instead of contents."),
            ("--json", "Emit structured JSON with round metadata and paths."),
            ("--no-mark", "Read without marking resultReadAt or .delivered (used by read-only viewers)."),
        ]),
        "card" => ("[--json] [--round] [--no-mark] [run]", "Show a deterministic one-screen L1 merge review card (and mark finished deliveries read unless --no-mark is given): author summary + per-round result pointers, reviewer conclusion + verdict pointer, deduplicated risk items (built-in + .delegate.json riskRules + reviewer focus), test counts & tiered acceptance layers, directory-folded remaining changes, and next commands.", &[
            ("run", "Run id or directory (default: last)."),
            ("--json", "Emit structured JSON card."),
            ("--round", "Inspect only the last round instead of the chain's net total diff."),
            ("--no-mark", "Read the card without marking the run as read."),
        ]),
        "diff" => ("[--stat] [--total] [--risky] [--round] [run] [--] [paths...]", "Show a run's changes as a git diff (or L2 --risky for risk-matched hunks only).", &[
            ("run", "Run id or directory (default: last)."),
            ("paths", "Limit the diff to these paths."),
            ("--stat", "Show diff statistics."),
            ("--total", "Show the whole conversation, not only this run."),
            ("--risky", "L2 view: output only hunks matching deterministic risk rules or reviewer focus items, with surrounding context."),
            ("--round", "With --risky, inspect only the last round instead of the chain's net total diff."),
        ]),
        "files" => ("[--json] [run]", "Print repo-relative files changed by a run (one path per line for exact git add; works before apply, after apply, and after auto-clean archive).", &[
            ("run", "Run id or directory (default: last)."),
            ("--json", "Emit JSON {\"run\", \"count\", \"files\"} instead of one path per line."),
        ]),
        "patch" => ("run [-- paths...]", "Print retained applied.patch (or delivered changes.patch before apply), optionally limited to exact paths/directory prefixes. Suitable for git apply --3way.", &[]),
        "land" => ("[-m MSG | --message MSG | -F FILE] [--no-verify|--verify] [--merge] [--allow-dirty-overlap] [--resume-regenerate] [--dry-run] [--keep|--clean] [--keep-open] [--closes ID] [--json] [run ...]", "Apply worktree changes into the source workspace, run repository acceptance (.delegate.json mergeAccept, falling back to run accept; skips when acceptStillValid unless mergeAccept differs or --verify; ignores applyVerify: false), stage only the full-chain file set (same as `{cli} files`), commit with automatic `Delegate-Run:` trailer (preserving colleague titles when -m/-F is omitted), and clean the worktree on success. Human stdout starts and ends with `LAND OK <run>` or `LAND FAILED（<stage>） <run>`; on failure written files and staged index entries are kept intact with a resume command. Value options require space-separated form (`-m MSG`, `--message MSG`, `-F FILE`; attached `-mMSG` and `--message=MSG` are not supported).", &[
            ("run", "Run ids or directories (default: last)."),
            ("-m MSG, --message MSG", "Custom commit message (space-separated only; repeatable for paragraphs; Delegate-Run trailer is always appended; omit to reuse colleague commit title(s))."),
            ("-F FILE", "Read commit message from FILE (`-` for stdin; space-separated only; exclusive with -m/--message; Delegate-Run trailer is always appended)."),
            ("--no-verify", "Skip post-merge acceptance and report the skip in output."),
            ("--verify", "Force running acceptance even when acceptStillValid is true."),
            ("--merge", "Write conflict markers instead of stopping."),
            ("--allow-dirty-overlap", "Explicitly allow 3-way merging into target files that already have uncommitted changes in the source workspace."),
            ("--resume-regenerate", "Resume only the regeneration and `.applied` recording step after a previous apply already wrote files to the source workspace."),
            ("--dry-run", "Check the merge without writing or committing."),
            ("--keep", "Keep the run and worktree after successful land (exclusive with --clean)."),
            ("--clean", "Archive and reclaim the worktree after successful land even when worktree.cleanOnApply is false or the run was already applied (exclusive with --keep)."),
            ("--keep-open", "Keep the linked work item open in `verify` instead of auto-closing it on land."),
            ("--closes ID", "Explicitly close work item ID (e.g. W019) with this land's commit/run evidence."),
            ("--json", "Emit structured JSON conclusions instead of human output."),
        ]),
        "apply" => ("[--merge] [--allow-dirty-overlap] [--resume-regenerate] [--dry-run] [--verify|--no-verify] [--keep|--clean] [--keep-open] [--keep-commits|--commit [-m MSG | --message MSG | -F FILE]] [--closes ID] [--json] [run ...]", "Merge worktree conversations into the source working tree, in the order given; stops at the first that fails. Refuses when target files already have uncommitted changes in source (unless --allow-dirty-overlap). Human stdout starts and ends with `APPLY OK <run>` or `APPLY FAILED（<stage>） <run>`. Value options require space-separated form (`-m MSG`, `--message MSG`, `-F FILE`; attached `-mMSG` and `--message=MSG` are not supported).", &[
            ("run", "Run ids or directories (default: last)."),
            ("--keep", "Keep the run and worktree after successful apply (exclusive with --clean; default: retain lightweight run and patch, release worktree)."),
            ("--clean", "Archive and reclaim the worktree after successful apply even when worktree.cleanOnApply is false or the run was already applied (exclusive with --keep)."),
            ("--keep-open", "Keep the linked work item open in `verify` instead of auto-closing it on apply."),
            ("--json", "Keep the existing JSON conclusion without the human acceptance reminder."),
            ("--merge", "Write conflict markers instead of stopping."),
            ("--allow-dirty-overlap", "Explicitly allow 3-way merging into target files that already have uncommitted changes in the source workspace."),
            ("--resume-regenerate", "Resume only the regeneration and `.applied` recording step after a previous apply already wrote files to the source workspace."),
            ("--dry-run", "Check the merge without writing it."),
            ("--verify", "Rerun acceptance on the merged tree even when acceptStillValid is true. Without it, runs whose acceptance does not carry over rerun their own acceptance once, after the last merge (.delegate.json applyVerify: false turns this off, a command replaces it)."),
            ("--no-verify", "Skip the post-merge acceptance."),
            ("--keep-commits", "Cherry-pick the colleague's commits instead of applying the final tree; refuses uncommitted files (listed in commitsDiffer)."),
            ("--commit", "Stage only the full-chain changed paths (same as `{cli} files`) and create one squash commit using -m/--message/-F or the colleague's commit title(s) plus Delegate-Run trailer; refuses when the source index already has staged changes or a 3-way merged file had local uncommitted edits (unstages on git commit failure)."),
            ("-m MSG, --message MSG", "With --commit: custom commit message (space-separated only; repeatable for paragraphs; Delegate-Run trailer is always appended)."),
            ("-F FILE", "With --commit: read commit message from FILE (`-` for stdin; space-separated only; exclusive with -m/--message)."),
            ("--closes ID", "Explicitly close work item ID (e.g. W019) with this apply's commit/run evidence."),
        ]),
        "reaccept" => ("[--json] <run> [<new-accept-cmd>]", "Rerun acceptance in-place on a rejected (acceptFailed) write run whose worktree is still present. When <new-accept-cmd> is given, updates the run's acceptance command before running; otherwise reuses the original acceptance configuration. On pass, restores state to delivered, runs the normal auto-review funnel, regenerates card.json, and refreshes linked work items and board/index.", &[
            ("run", "Rejected write run id or directory."),
            ("new-accept-cmd", "Optional replacement acceptance command; omit to reuse the run's existing acceptance command."),
            ("--json", "Emit structured JSON outcome instead of human output."),
        ]),
        "config" => ("[migrate-models [--dry-run | --apply] [--config <path>] [--json]]", "Show merged effective configuration (including the remote host), or migrate legacy implicit model rules to explicit quotaPool / autoEscalate / review.highRiskModel fields.", &[
            ("migrate-models [--dry-run | --apply] [--config <path>] [--json]", "Scan user config.json (read-only --dry-run by default) and migrate legacy implicit model semantics to explicit fields; --apply creates a timestamped backup and writes atomically (idempotent)."),
        ]),
        "remote" => ("check", "Test SSH, rsync and remote program versions; never falls back locally.", &[]),
        "gpu" => ("[status|list|show|pick|exec|drain|disable|enable|check] [options]", "Machine-wide single-GPU compute node table backed by user config `gpus[]` (~/.config/delegate/config.json), `<state>/gpu/admin.json`, per-card flock lanes, and `~/.cache/delegate/gpu-status.json`. Unlisted GPUs are never exposed or routed; PCI Bus ID mismatches and systemd-run limit failures fail closed (exit 75); owned GPU exhaustion fails closed with a `colab pick` hint without silently crossing to paid cloud pools.", &[
            ("[status|list] [--all] [--tag T] [--min-vram GB] [--cached] [--json]", "Show L0 summary + 7-column GPU table (live concurrent probe by default, --cached reads gpu-status.json without subprocesses; folds disabled cards unless --all)."),
            ("show <id> [--cached] [--json]", "Show L2 single-GPU card with static spec, PCI check status, slice/MemoryMax/CPUQuota limits, live metrics, active/queued runs, NVML compute processes, and L3 file pointers."),
            ("pick [--gpu <id|tag|auto>] [--tag T] [--min-vram GB] [--prefer T] [--exclude a,b] [--allow-shared] [--cached] [--json]", "Deterministically select an available GPU (tie-break by config.json gpus[] order; avoids external heavy VRAM occupancy unless --allow-shared; prints KEY=VALUE env or fails closed exit 1 with per-card rejection reasons and colab pick hint)."),
            ("exec [--gpu <id|tag|auto>] [--tag T] [--min-vram GB] [--prefer T] [--exclude a,b] [--allow-shared] [--no-remote] [--stdin-inherit] -- <cmd...>", "Borrow a single managed GPU slot directly (like `lane <cmd>`): acquires the per-card flock queue, verifies normalized PCI Bus ID, injects CUDA_DEVICE_ORDER=PCI_BUS_ID + CUDA_VISIBLE_DEVICES, and runs locally or via remote rsync + systemd-run --slice/MemoryMax/CPUQuota (fail-closed exit 75)."),
            ("drain <id> --reason TEXT [--until 4h|ISO] [--json]", "Mark a GPU draining so active runs finish while new auto/tag/pick dispatches skip it (auto-restores on --until expiry)."),
            ("disable <id> --reason TEXT [--until 4h|ISO] [--json]", "Mark a GPU disabled (blocks all new routing; warns with stop command if runs are active without killing them)."),
            ("enable|undrain <id> [--json]", "Clear draining/disabled admin state and return the GPU to service."),
            ("check [<id>] [--json]", "Verify nvidia-smi reachability, normalized PCI Bus ID match, remote rsync/profile/programs, and systemd-run cgroup limits (exit 75 on any failure)."),
        ]),
        "lane" => ("[--label TEXT] [--measure] [--json] [--stdin-inherit] [command ...]", "Queue a heavy command with acceptance, evidence, worktree setup, and other machine checks. --measure uses the FIFO measurement reservation and reserved CPUs. Child stdin defaults to /dev/null so interactive prompts cannot hang under a PTY; pass --stdin-inherit for interactive commands. Local builds share a machine jobserver FIFO (<state>/jobserver.fifo, tokens = budget - maxHeavy where budget = max(1, available_threads - 2) and default maxHeavy = max(2, budget / 12)) via an in-process per-command proxy FIFO (MAKEFLAGS/CARGO_MAKEFLAGS/CARGO_BUILD_JOBS) with dynamic seniority-weighted fair sharing (weights 1, 1/2, 1/4…, floor 2; override with DELEGATE_MAX_HEAVY / maxHeavy and DELEGATE_HEAVY_JOBS / heavyJobs). One argument is a shell command; no command shows pool status, shares, and lists the lane.", &[
            ("--label TEXT", "Label shown in the lane listing."),
            ("--measure", "Run through the machine measurement reservation."),
            ("--json", "With no command, print lane occupancy and limits as JSON."),
            ("--stdin-inherit", "Inherit caller stdin instead of redirecting child stdin to /dev/null (for interactive commands)."),
            ("command", "Command and arguments to run; omit to list the lane."),
        ]),
        "stop" => ("runs ...", "Terminate one or more runs.", &[
            ("runs", "One or more run ids or directories."),
        ]),
        "snapshot" => ("--json [--redact] [--all] [--repo PATH ...] [--root DIR] [--events-limit N]", "Print one consistent JSON snapshot of runs (backed by <state>/index.json), work table, recent events, lane, DAG queue, merges, and radar candidates without acquiring locks or spawning subprocesses.", &[
            ("--json", "Emit JSON snapshot (default)."),
            ("--redact", "Whitelist-only redaction: output only generatedAt, seq, pulse counts, waitingOwnerCount, non-private work[], and activeRuns[] summaries with stripped paths/accounts/GPUs/ownerDrops/Q-D bodies."),
            ("--all", "Include historical dispatched DAG queue entries older than 24h."),
            ("--repo PATH", "Limit snapshot to explicit repository path(s); repeatable."),
            ("--root DIR", "Optional workspace root hint."),
            ("--events-limit N", "Maximum recent events to include (default: 200; 0 for all)."),
        ]),
        "clean" => ("[--finished] [--force] [--no-archive] [--sync] [--rescan-archive] [--json] [runs ...]", "Delete finished runs (staged to trash and reclaimed asynchronously by _gc-worker by default; pass --sync for synchronous GC) and their compose containers; reclaim containers whose delegate worktree directory is missing.", &[
            ("runs", "Run ids or directories to remove."),
            ("--no-archive", "Skip evidence archiving; by default keep ignored non-build outputs and final-answer references under cache/archive/<run>/."),
            ("--finished", "Select all finished runs that have been reported in full (answers shown truncated are kept until read with result)."),
            ("--force", "With --finished, also select unreported or truncated finished runs."),
            ("--sync", "Run trash/worktree/container garbage collection synchronously before returning."),
            ("--rescan-archive", "Rescan cache/archive on disk, rewrite stale manifest.json/record/archive.json to match remaining files, and refresh .usage.json (can be run alone or with runs/--finished)."),
            ("--json", "Print deletion counts, orphan container cleanup, and archive rescan results as JSON lines."),
        ]),
        "init" => ("[--auto] [--yes] [--preset agy] [--reset-preset] [--export-preset] [--no-probe] [--dry-run] [--import-agy-swap] [--agy-bin PATH] [--json]", "Initialize {cli} on a fresh machine: detect/import host agy credentials (disk ~/.gemini or desktop Keyring/Keychain/ADC), write the recommended agy strategy preset (config.json + fit.json) without overwriting existing user files, or export a strictly whitelisted preset (--export-preset).", &[]),
        "tiers" => ("[--preset agy] [--scout ALIAS] [--review ALIAS] [--write ALIAS] [--alias NAME=provider/id[,cost=low|main|high][,thinking=LEVEL]] [--thinking LEVEL] [--json]", "Print each purpose's rules (alias, full id, thinking), registered aliases with cost tier (low|main|high|—) and backend capabilities, and advisory hints when review/scout costs more than write or write lacks a build fit record. Pass --preset agy to apply the recommended agy preset, or --json for structured output including hints. Settings validate and atomically update user config; --alias is repeatable.", &[]),
        "fit" => ("[--json] | set CLASS ALIAS first|ok|avoid NOTE [--sample FILE] | bench review ALIAS [--since 30d] [-n 10] [--estimate] [--yes] [--json] | stats [--by context] [--class build|hard|review|design] [--days 30] [--json]", "Four fixed classes (build/hard/review/design) plus each alias's configured cost tier (low|main|high|—); user-local fit.json stores only the latest verdict per alias/class, with an 80-character one-line note. Setting first demotes the previous first to ok. Missing evaluations are listed; --json shows full notes, samples, and cost. `fit bench review` replays historical runs with known review outcomes (missed/caught) on a candidate alias using archived snapshots, estimates cost first (--estimate or requires --yes), and records a summary note in fit.json. `fit stats` is strictly read-only and aggregates objective history/usage ledger metrics grouped by (class, alias, model, thinking), or by delivered context source (`--by context`: write chains `reused-map`/`self-scout`/`no-scout` vs read-only chains `read-only/verify-fixes`, `read-only/reused-map`, `read-only/self-scout`, `read-only/image`, `read-only/in`, `read-only/no-context`, `read-only`, deduplicating pre-scout costs and omitting write first-pass rate on read-only groups) without modifying fit.json or config.json.", &[
            ("bench review ALIAS", "Replay historical write runs with known review outcomes against candidate ALIAS."),
            ("--since DURATION|all", "History window for bench sampling (default: 30d)."),
            ("-n N", "Maximum number of historical runs to sample (default: 10, balanced missed/caught)."),
            ("--estimate", "Estimate tokens and duration from original review usage without invoking any model."),
            ("--yes", "Confirm dispatching candidate model calls after printing the estimate."),
            ("stats [--by context] [--class CLASS] [--days N] [--json]", "Read-only aggregation of objective ledger metrics (default: by class/alias/model/thinking; `--by context`: by delivered context source with token breakdown, P50/P90 elapsed, and known/unknown cost counts, omitting write first-pass rate for read-only groups)."),
            ("--by context", "Group `fit stats` by delivered context source (`reused-map`, `self-scout`, `no-scout`, `read-only/*`)."),
            ("--class build|hard|review|design", "Filter `fit stats` to a single task class."),
            ("--days N", "Lookback window in days for `fit stats` (default: 30; must be a positive integer)."),
            ("--json", "Print structured JSON output."),
        ]),
        "probe" => ("[--tier scout|review|write] [--model ALIAS] [--timeout SECONDS]", "Probe only registered models, deduplicated by full id, through the same Pi binary/environment/providers as start. Show ok/FAIL, elapsed/first-token time, matching tier rules and Pi's first error. No worktree, run directory or capacity slot. Exit 1 if an inferred-purpose pick fails, 0 otherwise, 2 for usage.", &[
            ("--tier scout|review|write", "Probe only this tier's registered candidates, including inactive rules."),
            ("--model ALIAS", "Probe one registered model instead; exclusive with --tier."),
            ("--timeout SECONDS", "Limit per model (default: 60)."),
        ]),
        "agy" => ("login [<id>] [options] | account <list|status|pick|add|import|use|note|remove|import-agy-swap|restore-entry> [options] | quota-rate ack [<id>|--all] [--json]", "Manage local Antigravity CLI (agy) credential slots under ~/.config/delegate/agy-accounts/ (0700 dirs, 0600 files). Local ~/.gemini login (`agy login`) and delegate selection (`agy account use`) are completely decoupled.", &[
            ("login [<id>] [--reauth] [--force] [--cancel-pending] [--apply-pending] [--label TEXT] [--agy-bin PATH]", "Switch local ~/.gemini login only (no <id>: list slots with masked emails and highlight local/delegate). While bare agy runs without --force, schedules a pending switch applied on next agy launch; use --cancel-pending to cancel or --force to switch immediately."),
            ("quota-rate ack [<id>|--all] [--json]", "Acknowledge current quota rate drift(s) so the quota tab folds them; automatically re-surfaces if 24h rate changes >1.5x again."),
            ("account list [--json]", "List saved slots, delegate selection, local login, email, last used time, and 5h/7d local usage."),
            ("account status [--json]", "Show delegate selection, local login, local usage, running agy processes, and local token expiry."),
            ("account add [<id>] [--label TEXT] [--overwrite] [--agy-bin PATH]", "Run interactive agy login in an isolated temporary HOME and add to pool (auto-activates the first slot)."),
            ("account import [<id>] [--label TEXT] [--use] [--overwrite] [--dry-run] [--agy-bin PATH] [--json]", "Import existing host ~/.gemini credentials into a slot (or enable mode=host for keyring/ADC)."),
            ("account use [<id|auto|host>] [--force] [--json]", "Change delegate selection only (interactive selector on TTY when omitted); never modifies local ~/.gemini."),
            ("account note <id> [--weekly PCT] [--five-hour PCT] [--clear] [--json]", "Record manual remaining-% snapshot on a slot (advisory only)."),
            ("account remove <id> [--force] [--json]", "Delete a saved account slot without touching live ~/.gemini files."),
            ("account import-agy-swap [--dry-run] [--source DIR] [--overwrite] [--json]", "Import accounts from ~/.gemini/agy-swap/vault.json and accounts.json without printing tokens."),
            ("account restore-entry [--dry-run] [--mode wrapper|symlink] [--entry PATH] [--real-bin PATH]", "Replace the agy-swap ~/.local/bin/agy wrapper with a direct exec wrapper or symlink (backs up old file)."),
        ]),
        "completion" => ("bash", "Print a thin bash completion script powered by `{cli} __complete`. Add `eval \"$({cli} completion bash)\"` to ~/.bashrc to enable Tab completion for commands and agy account IDs.", &[
            ("bash", "Print the bash completion script to stdout."),
        ]),
        "usage" => ("[--since DURATION|all] [--by account|day|run|repo|cmd-out|scout|quota-rate] [--account ID] [--repo PATH] [--all] [--json]", "Summarize local token usage (default: agy runs over the last 24h) grouped by account slot id, local calendar day, run, repository, cmdOut A/B group, scout mode (`scout`: reused-map vs self-scout vs no-scout with rework rate and cost), or daily quota rate (`quota-rate`, weighted tokens per 1% quota drop with agyVersion, default --since 7d). Splits author and reviewer tokens, folds in live-reported agy cumulative usage, and lists running runs without live usage separately as 运行中未计.", &[
            ("--since DURATION|all", "Time window to include (default: 24h, or 7d with --by quota-rate; e.g. 5h, 24h, 7d, 30d, all)."),
            ("--by account|day|run|repo|cmd-out|scout|quota-rate", "Grouping key (default: account). `cmd-out` summarizes A/B metrics; `scout` separates write chains (`reused-map`, `self-scout`, `no-scout`) from read-only chains (`read-only/verify-fixes`, `read-only/reused-map`, `read-only/self-scout`, `read-only/image`, `read-only/in`, `read-only/no-context`, `read-only`) without leaking read-only runs into write-chain rework/accept comparisons or double-counting pre-scout costs; `quota-rate` shows daily weighted-token/1% rate per account and pool with agyVersion."),
            ("--account ID", "Filter to one agy account slot id."),
            ("--repo PATH", "Filter to one repository path or basename."),
            ("--all", "Include non-agy (Pi) runs in addition to agy runs."),
            ("--json", "Print structured JSON output."),
        ]),
        "lines" => ("[baseline [--allowance N|PCT] [--repo PATH] [--json] | [--since DURATION] [--by repo] [--json]]", "Count total tracked HEAD lines, production code (`prodCode`, stripping Rust inline `#[cfg(test)]` modules, non-code data/style/config files, tests, and tooling dirs, configurable via `.delegate.json` `lineStats` or `.iteration-speed.json` `size` `prodInclude`/`prodExclude`/`prodCommand`), optional `.iteration-speed.json` size budget (`size.prodBaseline` / `size.prodAllowance`), and added/deleted lines across registered repositories' default branches. Run `{cli} lines baseline` to set `size.prodBaseline` to the current HEAD `prodCode` line count (default allowance 10%).", &[
            ("baseline", "Write current HEAD `prodCode` line count to `<repo>/.iteration-speed.json` as `size.prodBaseline` and `size.prodAllowance` (preserves other fields; creates file if absent)."),
            ("--allowance N|PCT", "With `baseline`: allowance as an integer line count (e.g. 60000) or percentage of baseline (default: 10%)."),
            ("--repo PATH", "With `baseline`: target git repository path (default: current repository)."),
            ("--since DURATION", "Show a single custom window instead of the default 24h + 7d columns (e.g. 12h, 24h, 7d, 30d)."),
            ("--by repo", "Include a per-repository breakdown sorted by 7d (or window) churn descending plus per-repo total lines and size budget."),
            ("--json", "Print complete structured camelCase JSON output including totalLines (with prodCode, byRepo with prodCode/sizeBudget, dailyTotals) and daily7d."),
        ]),
        "escapes" => ("[--since DURATION|all] [--repo PATH] [--json]", "Scan git log for `Delegate-Run:` and `Fixes-Run:` trailers, resolve each referenced run's author model, reviewer model, and class (including archived runs), and report merged count, escaped count, and escape rate per reviewer/author model and class. Unresolvable `Fixes-Run:` targets are counted separately as unknown runs.", &[
            ("--since DURATION|all", "Time window to scan in git log (default: 30d; e.g. 7d, 30d, 90d, all)."),
            ("--repo PATH", "Target git repository path (default: current repository)."),
            ("--json", "Print structured camelCase JSON output."),
        ]),
        "speed" => ("[--since 7d|14d|all] [--repo PATH] [--backtest] [--json]", "Calibrate wall-clock estimation parameters (T_dev = max(D*t_crit, N*t_chain/P_eff) + T_merge) per repo from <state_dir>/events.jsonl, refresh <state_dir>/eta-model.json, and track >20% drift. Pass --backtest for a strictly causal rolling offline backtest (p75 coverage & p50 relative bias).", &[
            ("--since 7d|14d|all", "Time window to include (default: 7d, or 14d with --backtest; normal mode auto-expands <14d to 14d when <30 applied write chains)."),
            ("--repo PATH", "Filter to one repository path or basename."),
            ("--backtest", "Run strictly causal rolling offline backtest over past write runs (start & mid checkpoints) without modifying speed history."),
            ("--json", "Print all numeric metrics, backtest stats, and drift details as JSON."),
        ]),
        "step" => ("--name NAME [--include PATH]... [--exclude PATH]... [--key CMD]... [--force] [--repo PATH] [--json] -- COMMAND [ARG...]", "Record one verification step in `${ITERATION_SPEED_STATE_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}/iteration-speed}/steps.jsonl` and reuse the last pass when scoped git tree inputs and --key outputs match byte-for-byte. Failures are never reused; set ITERATION_SPEED_FORCE=1 or pass --force to rerun.", &[
            ("--name NAME", "Required step name (printable, no control characters)."),
            ("--include PATH", "Git pathspec in scope (repeatable; defaults to `.`)."),
            ("--exclude PATH", "Git pathspec excluded from scope (repeatable)."),
            ("--key CMD", "Shell command whose stdout joins the cache key (repeatable; 30s timeout)."),
            ("--force", "Always execute COMMAND even if the last pass matched."),
            ("--repo PATH", "Target repository path for hashing and identity (default: current directory)."),
            ("--json", "Print structured JSON summary to stdout (forwarding child stdout to stderr)."),
        ]),
        "steps" => ("[--repo PATH] [--json]", "List each recorded step for the current repository with its latest timestamp, exit code, duration, and median of the last 5 passes from steps.jsonl.", &[
            ("--repo PATH", "Target repository path (default: current directory)."),
            ("--json", "Print structured JSON output."),
        ]),
        "gate" => ("[--name NAME] [--budget DURATION] [--repo PATH] [--json] -- COMMAND [ARG...]", "Run COMMAND against a duration budget (precedence: --budget > .delegate.json gates.<name> > .iteration-speed.json gates.<name>), exit 3 if COMMAND succeeds over budget, warn on >30% slowdown vs recent 5-pass median, record 6-column numeric TSV history in `<state_dir>/<repo>.tsv`, and report child CPU ms on Unix.", &[
            ("--name NAME", "Gate name (default: default; printable, no control characters)."),
            ("--budget DURATION", "Duration budget such as 90, 500ms, 1m30s, or 10m."),
            ("--repo PATH", "Target repository path for config and history lookup (default: current directory)."),
            ("--json", "Print structured JSON summary (including cpuMs/userCpuMs/sysCpuMs) to stdout."),
        ]),
        "eta" => ("[<run>|<Wxx>] [--work] [--queue] [--repo PATH] [--all] [--json]", "Project remaining time (p50/p75) for a single run, a work item, the open work DAG (--work), or the continuation queue DAG (--queue) from <state_dir>/eta-model.json. Strictly lock-free and zero-token; stops the clock and names who is blocking whenever progress waits on a human, conflict, mainline block, owner, or stall warning.", &[
            ("<run>|<Wxx>", "Target one run (resolved to chain head) or one work item (with upstream critical path)."),
            ("--work", "Estimate open work items as a topological DAG (separating after_time EST and owner blockers from dev wall-clock)."),
            ("--queue", "Estimate pending/active dag-queue.json steps along the DAG critical path."),
            ("--repo PATH", "Filter overview/--work/--queue to one repository path or basename."),
            ("--all", "Include all repositories instead of scoping to the current repository."),
            ("--json", "Print structured ETA JSON."),
        ]),
        "adopt" => ("<run>... [--json]", "Transfer one or more runs (and every round in each run's reply/continuation chain) to the current caller session (DELEGATE_CALLER / ANTIGRAVITY_CONVERSATION_ID / CLAUDE_CODE_SESSION_ID / CODEX_THREAD_ID / CODEX_SESSION_ID / PI_SESSION_ID / RPI_SESSION_ID) and emit an `adopted` event. Useful after `/clear` in Claude Code or starting a new conversation in agy/Codex.", &[
            ("--json", "Print adopted chain metadata as JSON lines."),
        ]),
        "mark-applied" => ("<run> [--commit <sha>] [--check-files] [--json]", "Record a run (and unapplied same-worktree ancestors) as manually applied after resolving conflicts or committing outside `{cli} apply`. Verifies the commit exists in the source repository (defaulting to source HEAD).", &[
            ("--commit <sha>", "Source repository commit SHA containing the manual merge (default: HEAD)."),
            ("--check-files", "Fail if any of the run's net changed files are missing from the target commit."),
            ("--json", "Print structured JSON summary."),
        ]),
        "disk" => ("[status|prune] [--dry-run] [--json]", "Inspect primary/overflow build-cache disk watermarks, overflowed pool slots, and stale slot-holding runs (`disk status`), or run three-signal liveness-aware zero-cost cleanup and whole-disk global LRU pruning (`disk prune`, writing <state>/disk-health.json). Configured under `disk` in ~/.config/delegate/config.json.", &[
            ("status", "Show read-only disk watermarks, overflow slot count, and >24h/>10 GiB stale-slot reminders (default)."),
            ("prune", "Run zero-cost cleanup on all non-busy targets, then global atime LRU when above high watermark down to target watermark, plus cold-idle overflow migration only at >= migratePct."),
            ("--dry-run", "With `prune`: preview deletions and projected watermarks without deleting files or writing disk-health.json."),
            ("--json", "Print structured JSON output."),
        ]),
        "colab" => ("<status|stop|login|import|list|pick|use> [args] [--json]", "Inspect Google Colab compute-unit balance, rate, sessions, and idle alerts (`colab status`), terminate an active runtime (`colab stop`), or manage isolated concurrent multi-account slots (`colab login|import|list|pick|use`) under ~/.local/state/delegate/colab-accounts/<alias>/ with 0700/0600 permissions (`data/python_keyring/keyring_pass.cfg` + `sessions.json` + `meta.json`). Multi-account concurrency does NOT require switching the host default keyring with `use`: use `colab pick` or `run_on_colab.py --colab-account auto` directly (supports `DELEGATE_COLAB_STATUS_FILE`, `DELEGATE_COLAB_BIN`, `DELEGATE_COLAB_KEYRING_FILE`, `DELEGATE_COLAB_SESSIONS_FILE`).", &[
            ("status [--json]", "Concurrently probe all saved slots (via isolated `XDG_DATA_HOME` + `--config`, or host default if no slots exist) and show per-account & total balance, concurrency (`active/capacity`), sessions, and idle/auth alerts (5s timeout, graceful degradation if unconfigured)."),
            ("stop [session_name] [--json]", "Run `colab stop` (or `colab stop -s <session_name>`), refresh `colab usage`/`sessions`, update ~/.cache/delegate/colab-status.json, and print remaining compute units."),
            ("login <alias> [--json]", "Run interactive `colab --config <slot>/sessions.json usage` under isolated `XDG_DATA_HOME=<slot>/data` (inherited stdio, no 5s timeout) without touching host default `~/.local/share/python_keyring/keyring_pass.cfg`; writes `meta.json` (0600), clears slot `authFailed*`, and syncs colab-status.json."),
            ("import <alias> [--json]", "Zero-interruption snapshot of host default `keyring_pass.cfg` (and `~/.config/colab-cli/sessions.json` if present) into `<slot>` (0600) without touching running host GPUs, then immediately probes the isolated slot."),
            ("list [--json]", "Concurrently probe all saved slots, listing per-account balance, `active/maxConcurrent`, auth failures, sessions, total balance, and total concurrency capacity; atomically syncs `colab-status.json`."),
            ("pick [--exclude <a,b>] [--json]", "Auto load-balanced slot picker: skips auth-failed, full (`active >= maxConcurrent`), zero-balance, and excluded slots; picks fewest active assignments then highest balance (fails closed with per-slot reasons when none available)."),
            ("use <alias> [--force] [--json]", "Legacy host-default switcher: explicitly replaces host `keyring_pass.cfg` (0600) after verifying `Active assignments == 0` unless `--force`. Multi-account concurrent jobs do NOT need `use`—use `colab pick` / `run_on_colab.py --colab-account auto` instead."),
            ("--exclude <a,b>", "With `pick`: comma-separated (or repeatable) account aliases to skip."),
            ("--force", "With `use`: override the pre-switch active-assignment safety check."),
            ("--json", "Print structured JSON output."),
        ]),
        "table" => ("[<id> [<row_id>]] [--all] [--state <state>] [--refresh] [--json] | refresh [<id>] [--timeout SECS] [--json] | snooze <id>[:<alert_id>] --until <dur|ISO> --reason \"…\" [--json]", "Inspect repository-level read-only external tables declared under `tables` in `.delegate.json` (version 1 JSON snapshots, <=256 KiB, zero subprocess on read paths, stale snapshots auto-muted in Stop hook). Cooldown and time-bounded snooze live in `<state>/table-remind.json`; `{cli}` never writes back to `snapshotPath`.", &[
            ("<id>", "Show L1 6-column compact table for `<id>` (folds blocked/deferred/done by default)."),
            ("<id> <row_id>", "Show L2 row details including `detail` (<=1000 chars) and deterministic `原文：<detailPath>` pointer."),
            ("--all", "Include folded `blocked`, `deferred`, and `done` rows."),
            ("--state STATE", "Filter rows to one state (`attention|ready|active|verify|blocked|deferred|done`)."),
            ("--refresh", "Explicitly run configured `refreshCmd` in repository root (default 15s timeout) before reading."),
            ("refresh [<id>] [--timeout SECS]", "Run configured `refreshCmd` for one or all tables in current repo (default 15s timeout)."),
            ("snooze <id>[:<alert_id>] --until <4h|24h|ISO> --reason \"…\"", "Temporarily snooze a table or alert in `<state>/table-remind.json` (time-bounded only; no permanent ack)."),
            ("--json", "Print structured JSON output."),
        ]),
        "protocol" => ("", "Print one JSON line for harness adapters: protocol version, {cli} version, the caller session and its source variable, and each agent's tier, resolved binary, version and PATH entries it shadows.", &[]),
        "route" => ("<explain|promote|rollback> [options]", "Explain, audit, atomically promote, and rollback unified model routing decisions.\n  - `{cli} route explain [--class ...] [--tier ...] [--model ...] [--role ...] [--purpose ...] [--thinking ...] [--image] [--candidate ALIAS] [--json]`\n  - `{cli} route promote <role> <alias> [--config PATH] [--dry-run] [--json]`\n  - `{cli} route rollback [--config PATH] [--dry-run] [--json]`", &[
            ("explain", "Evaluate routing with the exact same pure resolver (`route::resolve`) and live availability snapshot as real launches; lists candidate evaluations, reference cost (`100k_in_10k_out_0_cache`), and `configDigest`."),
            ("promote <role> <alias>", "Preflight `<alias>` against all static constraints of `<role>` (including `autoEscalate=true` if referenced by `review.highRiskModel`/`reworkModel`), save a single rollback snapshot (`route-rollback.json`), and atomically move `<alias>` to `roles.<role>.candidates[0]`."),
            ("rollback", "Verify current `config.json` `configDigest` matches the rollback snapshot's `afterDigest` (refusing to overwrite concurrent edits), atomically restore `previousConfig`, and consume the snapshot."),
            ("--class build|hard|review|design", "[explain] Evaluate routing for a task class via `classModels.<class>` (string alias or `{\"role\": \"...\"}`)."),
            ("--tier scout|review|write", "[explain] Evaluate routing for a purpose tier (`tiers.<tier>`), including schedule windows and live `maxActive` / `overflow: next`."),
            ("--model ALIAS", "[explain] Evaluate an explicitly pinned model alias, `<backend>/<alias>`, or full `provider/id`."),
            ("--role NAME", "[explain] Evaluate a declarative role (`roles.<NAME>`) directly (mutually exclusive with --model/--class/--tier)."),
            ("--purpose PURPOSE", "[explain] Routing purpose: `launch` (default), `review`, `high-risk-review`, or `rework` (the latter two enforce `autoEscalate=true`)."),
            ("--thinking LEVEL", "[explain] Override thinking level (`off|minimal|low|medium|high|xhigh`)."),
            ("--image", "[explain] Require the `image` modality during candidate filtering."),
            ("--candidate ALIAS", "[explain] Evaluate ALIAS under the exact same policy constraints and compare eligibility and reference cost side-by-side with the production decision."),
            ("--config PATH", "[promote|rollback] Target user `config.json` path (defaults to `~/.config/delegate/config.json`)."),
            ("--dry-run", "[promote|rollback] Run full preflight/digest checks and preview the change without writing `config.json` or snapshot files."),
            ("--json", "Print structured camelCase JSON output."),
        ]),
        "help" => ("[--all | <command>]", "Show compact core help (12 core commands), full command list (`help --all`), or help for a specific subcommand (`help <command>`).", &[
            ("--all", "List all commands including ops, config, accounts, and compatibility aliases."),
            ("<command>", "Show detailed options for a specific subcommand."),
        ]),
        _ => return None,
    };
    Some(spec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brand_help_expands_cli_placeholder_for_all_commands() {
        let cli = crate::common::cli_name();
        for (name, desc) in COMMANDS {
            let rendered_name = brand_help(name);
            let rendered_desc = brand_help(desc);
            assert!(
                !rendered_name.contains("{cli}") && !rendered_desc.contains("{cli}"),
                "unexpanded {{cli}} in COMMANDS entry {name}"
            );
            if let Some((usage, summary, rows)) = command_spec(name) {
                assert!(!brand_help(usage).contains("{cli}"));
                assert!(!brand_help(summary).contains("{cli}"));
                for (opt, opt_desc) in rows {
                    assert!(!brand_help(opt).contains("{cli}"));
                    assert!(!brand_help(opt_desc).contains("{cli}"));
                }
            }
        }
        assert_eq!(brand_help("run `{cli} fit` and `{cli}-tui`"), format!("run `{cli} fit` and `{cli}-tui`"));
    }
}
