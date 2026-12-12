//! Bash accident guard, not a shell parser or a permissions sandbox.
use crate::common::*;
use serde_json::Value;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

fn inside(path: &Path, source: &Path) -> bool {
    path.starts_with(source) && !path.starts_with(source.join(".local"))
}
fn absolute(cwd: &Path, word: &str) -> PathBuf {
    let mut out = PathBuf::new();
    for part in cwd.join(word).components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out.canonicalize().unwrap_or(out)
}

fn destination<'a>(program: &str, words: &[&'a str]) -> Option<&'a str> {
    let mut target = None;
    let mut last = None;
    let mut positional = false;
    let mut i = 0;
    while i < words.len() {
        let word = words[i];
        if word == ">"
            || (word.bytes().all(|b| b.is_ascii_digit()) && words.get(i + 1) == Some(&">"))
        {
            // Ignore a simple > / >> / fd> output and its target as operands.
            while i < words.len()
                && (words[i] == ">" || words[i].bytes().all(|b| b.is_ascii_digit()))
            {
                i += 1;
            }
            i += 1;
            continue;
        }
        if !positional && word == "--" {
            positional = true;
        } else if !positional
            && program != "rsync"
            && (word == "-t" || word == "--target-directory")
        {
            i += 1;
            target = words.get(i).copied();
        } else if !positional && program != "rsync" && word.starts_with("--target-directory=") {
            target = word.strip_prefix("--target-directory=");
        } else if !positional && program != "rsync" && word.starts_with("-t") && word.len() > 2 {
            target = Some(&word[2..]);
        } else if positional || !word.starts_with('-') {
            last = Some(word);
        }
        i += 1;
    }
    // rsync -t preserves times, unlike cp/install/ln's target-directory option.
    target.or(last).filter(|path| !path.is_empty())
}

fn refused_ln(words: &[&str], cwd: &Path, source: &Path) -> Option<PathBuf> {
    let mut target_dir: Option<&str> = None;
    let mut symbolic = false;
    let mut operands: Vec<&str> = Vec::new();
    let mut positional = false;
    let mut i = 0;
    while i < words.len() {
        let word = words[i];
        if word == ">"
            || (word.bytes().all(|b| b.is_ascii_digit()) && words.get(i + 1) == Some(&">"))
        {
            while i < words.len()
                && (words[i] == ">" || words[i].bytes().all(|b| b.is_ascii_digit()))
            {
                i += 1;
            }
            i += 1;
            continue;
        }
        if !positional && word == "--" {
            positional = true;
        } else if !positional && (word == "-t" || word == "--target-directory") {
            i += 1;
            target_dir = words.get(i).copied();
        } else if !positional && word.starts_with("--target-directory=") {
            target_dir = word.strip_prefix("--target-directory=");
        } else if !positional && (word == "-S" || word == "--suffix") {
            i += 1;
        } else if !positional && word.starts_with("--suffix=") {
        } else if !positional && word.starts_with("--") {
            if word == "--symbolic" {
                symbolic = true;
            }
        } else if !positional && word.starts_with('-') && word.len() > 1 {
            let flags = &word[1..];
            for (idx, ch) in flags.chars().enumerate() {
                match ch {
                    's' => symbolic = true,
                    't' => {
                        let rest = &flags[idx + 1..];
                        if rest.is_empty() {
                            i += 1;
                            target_dir = words.get(i).copied();
                        } else {
                            target_dir = Some(rest);
                        }
                        break;
                    }
                    'S' => {
                        if flags[idx + 1..].is_empty() {
                            i += 1;
                        }
                        break;
                    }
                    _ => {}
                }
            }
        } else {
            operands.push(word);
        }
        i += 1;
    }
    if let Some(dir) = target_dir {
        let path = absolute(cwd, dir);
        if inside(&path, source) {
            return Some(path);
        }
    }
    let link_dir = if let Some(dir) = target_dir {
        absolute(cwd, dir)
    } else if operands.len() >= 2 {
        let dest = absolute(cwd, operands[operands.len() - 1]);
        if inside(&dest, source) {
            return Some(dest);
        }
        if operands.len() > 2 || dest.is_dir() {
            dest
        } else {
            dest.parent().unwrap_or(cwd).to_path_buf()
        }
    } else {
        if inside(cwd, source) {
            return Some(cwd.to_path_buf());
        }
        cwd.to_path_buf()
    };
    // Both hard links and symlinks into the source checkout create a writable alias
    // that later tools (e.g. pnpm following apps/web/node_modules) mutate in place.
    let targets = if target_dir.is_some() || operands.len() <= 1 {
        &operands[..]
    } else {
        &operands[..operands.len() - 1]
    };
    for target in targets {
        let from_cwd = absolute(cwd, target);
        if inside(&from_cwd, source) {
            return Some(from_cwd);
        }
        if symbolic {
            let from_link = absolute(&link_dir, target);
            if inside(&from_link, source) {
                return Some(from_link);
            }
        }
    }
    if operands.is_empty() && inside(cwd, source) {
        return Some(cwd.to_path_buf());
    }
    None
}

fn git_subcommand<'a>(args: &[&'a str]) -> Option<&'a str> {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i];
        if matches!(
            arg,
            "-C" | "-c"
                | "--git-dir"
                | "--work-tree"
                | "--namespace"
                | "--super-prefix"
                | "--config-env"
                | "--attr-source"
        ) {
            i += 2;
            continue;
        }
        if matches!(
            arg,
            "-p" | "-P"
                | "--paginate"
                | "--no-pager"
                | "--no-optional-locks"
                | "--literal-pathspecs"
                | "--glob-pathspecs"
                | "--noglob-pathspecs"
                | "--icase-pathspecs"
                | "--bare"
                | "--no-replace-objects"
                | "--no-lazy-fetch"
                | "--no-advice"
                | "-v"
                | "--version"
                | "-h"
                | "--help"
        ) {
            i += 1;
            continue;
        }
        if arg.starts_with("--git-dir=")
            || arg.starts_with("--work-tree=")
            || arg.starts_with("--namespace=")
            || arg.starts_with("--super-prefix=")
            || arg.starts_with("--exec-path=")
            || arg.starts_with("--config-env=")
            || arg.starts_with("--attr-source=")
            || arg.starts_with("--list-cmds=")
            || (arg.starts_with("-C") && arg.len() > 2)
            || (arg.starts_with("-c") && arg.len() > 2)
        {
            i += 1;
            continue;
        }
        if arg.starts_with('-') {
            return None;
        }
        return Some(arg);
    }
    None
}

pub fn refused(command: &str, cwd: &Path, source: &Path) -> Option<PathBuf> {
    // Only literal words and redirections; expansions, scripts and nested shells
    // cannot be classified reliably without executing/parsing them.
    let separated = command.replace('>', " > ");
    let raw_words: Vec<&str> = separated.split_whitespace().collect();
    let words = raw_words
        .iter()
        .map(|w| w.trim_matches(['\'', '"', ';', '&', '|', '(', ')']))
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>();
    let program = words.first()?;
    for pair in raw_words.windows(2) {
        if pair[0] == ">" {
            // Preserve leading `&` before trimming shell punctuation so fd duplications/closes
            // (`2>&1`, `>&2`, `2>&-`, `2>&1;`, `2>&1|head`) are not mistaken for writing `<cwd>/1`.
            if pair[1].starts_with('&') {
                continue;
            }
            let target = pair[1].trim_matches(['\'', '"', ';', '&', '|', '(', ')']);
            if !target.is_empty() && target != ">" && inside(&absolute(cwd, target), source) {
                return Some(absolute(cwd, target));
            }
        }
    }
    let name = Path::new(program)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(program);
    if name == "cd" {
        return None;
    } // Reads after cd remain usable.
    if matches!(name, "cp" | "rsync" | "install") {
        if let Some(destination) = destination(name, &words[1..]) {
            let path = absolute(cwd, destination);
            return inside(&path, source).then_some(path);
        }
        // An unrecognized/missing destination keeps the conservative fallback.
    }
    if name == "ln" {
        return refused_ln(&words[1..], cwd, source);
    }
    let read = matches!(
        name,
        "cat"
            | "head"
            | "tail"
            | "less"
            | "more"
            | "ls"
            | "pwd"
            | "rg"
            | "grep"
            | "wc"
            | "stat"
            | "du"
            | "file"
            | "diff"
            | "test"
            | "["
            | "echo"
            | "printf"
            | "true"
            | "false"
    );
    let simple_read = (name == "sed" && !words.iter().skip(1).any(|w| w.starts_with("-i")))
        || (name == "find"
            && !words.iter().any(|w| {
                matches!(
                    *w,
                    "-delete"
                        | "-exec"
                        | "-execdir"
                        | "-ok"
                        | "-okdir"
                        | "-fprint"
                        | "-fprint0"
                        | "-fprintf"
                        | "-fls"
                )
            }));
    let git_read = name == "git"
        && git_subcommand(&words[1..]).is_some_and(|sub| {
            matches!(
                sub,
                "status"
                    | "diff"
                    | "log"
                    | "show"
                    | "ls-files"
                    | "rev-parse"
                    | "grep"
                    | "cat-file"
                    | "for-each-ref"
                    | "merge-base"
                    | "ls-tree"
                    | "blame"
                    | "describe"
                    | "rev-list"
                    | "show-ref"
                    | "shortlog"
            )
        });
    // find -delete/-exec, sed -i and arbitrary helpers are intentionally not
    // classified as reads. A helper in the source may build/write there.
    if read || simple_read || git_read {
        return None;
    }
    if inside(cwd, source) {
        // Simple writes explicitly confined to .local are allowed.
        if matches!(name, "touch" | "mkdir" | "rm" | "rmdir") {
            let targets = words
                .iter()
                .skip(1)
                .filter(|w| !w.starts_with('-'))
                .collect::<Vec<_>>();
            if !targets.is_empty()
                && targets
                    .iter()
                    .all(|w| absolute(cwd, w).starts_with(source.join(".local")))
            {
                return None;
            }
        }
        return Some(
            words
                .iter()
                .skip(1)
                .filter(|word| !word.starts_with('-'))
                .map(|word| absolute(cwd, word))
                .find(|path| inside(path, source))
                .unwrap_or_else(|| cwd.to_path_buf()),
        );
    }
    words
        .iter()
        .filter_map(|word| {
            if word.starts_with('/') {
                Some(*word)
            } else if name == "git" {
                if let Some(p) = word.strip_prefix("-C").filter(|p| p.starts_with('/')) {
                    Some(p)
                } else {
                    word.split_once('=')
                        .map(|(_, v)| v)
                        .filter(|v| v.starts_with('/'))
                }
            } else {
                None
            }
        })
        .map(|word| absolute(cwd, word))
        .find(|path| inside(path, source))
}

pub fn command(args: &[String]) -> Res<i32> {
    if args.len() != 3 {
        return Err("source check requires run, command, cwd".into());
    }
    let meta = json(Path::new(&args[0]).join("meta.json"));
    let source = Path::new(s(&meta["worktree"], "source"));
    let tree = s(&meta["worktree"], "path");
    if source.is_absolute() && !tree.is_empty() && tree != source.to_string_lossy() {
        if let Some(path) = refused(&args[1], Path::new(&args[2]), source) {
            let path = path.to_string_lossy().replace(['\n', '\r'], " ");
            let tree = tree.replace(['\n', '\r'], " ");
            eprintln!("source checkout is read-only for this task (write to {path} refused); work in {tree}");
            return Ok(77);
        }
    }
    Ok(0)
}

pub fn inject(command: &mut Command, meta: &Value, run: &Path) -> Res<()> {
    let source = s(&meta["worktree"], "source");
    let guard_source = Path::new(source).is_absolute() && source != s(&meta["worktree"], "path");
    let shims = crate::deny::shim_dirs(run);
    if !guard_source && shims.is_empty() {
        return Ok(());
    }
    let env = run.join("bash-env");
    let previous = meta["env"]["BASH_ENV"]
        .as_str()
        .map(str::to_string)
        .or_else(|| std::env::var("BASH_ENV").ok());
    let mut body = String::new();
    if let Some(previous) = previous.filter(|p| Path::new(p) != env) {
        body.push_str(&format!("[ ! -f {0} ] || . {0}\n", shell_quote(&previous)));
    }
    if !shims.is_empty() {
        let prefix = shims
            .iter()
            .map(|d| d.to_string_lossy())
            .collect::<Vec<_>>()
            .join(":");
        body.push_str(&format!(
            "export PATH={}\"${{PATH:+:$PATH}}\"\n",
            shell_quote(&prefix)
        ));
    }
    if guard_source {
        body.push_str(&format!(
            "__delegate_source_check() {{\n case \"$PWD/\" in {source}/*) ;; *) case \"$1\" in *{source}*|ln\\ *|*/ln\\ *|*\\ ln\\ *) ;; *) return 0;; esac;; esac\n {binary} _source-check {run} \"$1\" \"$PWD\" || exit 77\n}}\ntrap '__delegate_source_check \"$BASH_COMMAND\"' DEBUG\n",
            source=shell_quote(source), binary=shell_quote(&script().to_string_lossy()), run=shell_quote(&run.to_string_lossy())
        ));
    }
    write(&env, body)?;
    command.env("BASH_ENV", env);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transfer_commands_check_only_the_destination() {
        let root = std::env::current_dir().unwrap();
        let source = root.join("guard-source");
        let tree = root.join("guard-worktree");
        for program in ["cp", "rsync", "install"] {
            let from_source = format!("{program} {}/a copied", source.display());
            assert_eq!(refused(&from_source, &tree, &source), None, "{from_source}");
            let to_source = format!("{program} a {}/b", source.display());
            assert_eq!(
                refused(&to_source, &tree, &source),
                Some(source.join("b")),
                "{to_source}"
            );
            assert_eq!(
                refused(&format!("{program} a b"), &source, &source),
                Some(source.join("b"))
            );
            let local = format!("{program} a {}/.local/log", source.display());
            assert_eq!(refused(&local, &tree, &source), None);
            if program == "rsync" {
                let times = format!("rsync -t {}/a copied", source.display());
                assert_eq!(refused(&times, &tree, &source), None);
                continue;
            }
            for option in ["-t ", "-t", "--target-directory ", "--target-directory="] {
                let to_source = format!("{program} {option}{} a", source.display());
                assert_eq!(
                    refused(&to_source, &tree, &source),
                    Some(source.clone()),
                    "{to_source}"
                );
                let from_source = format!("{program} {option}. {}/a", source.display());
                assert_eq!(refused(&from_source, &tree, &source), None, "{from_source}");
            }
        }
        let redirected = format!("cp a {}/b 2>/dev/null", source.display());
        assert_eq!(refused(&redirected, &tree, &source), Some(source.join("b")));
    }

    #[test]
    fn ln_into_source_is_refused_in_both_directions() {
        let root = std::env::current_dir().unwrap();
        let source = root.join("guard-source");
        let tree = root.join("guard-worktree");
        for cmd in [
            format!("ln {}/a copied", source.display()),
            format!("ln -s {}/apps/web/node_modules apps/web/node_modules", source.display()),
            format!("ln -sfn {}/apps/web/node_modules apps/web/node_modules", source.display()),
            format!("ln -s -t . {}/apps/web/node_modules", source.display()),
            format!("ln -st. {}/apps/web/node_modules", source.display()),
            "ln -s ../guard-source/apps/web/node_modules linked".to_string(),
            "ln -s ../../../guard-source/apps/web/node_modules apps/web/node_modules".to_string(),
        ] {
            assert!(refused(&cmd, &tree, &source).is_some(), "{cmd}");
        }
        assert_eq!(
            refused(&format!("ln -s a {}/b", source.display()), &tree, &source),
            Some(source.join("b"))
        );
        assert_eq!(
            refused("ln -s a b", &source, &source),
            Some(source.join("b"))
        );
        // Links confined to the worktree or source/.local remain allowed.
        for cmd in [
            "ln -s report .local/report-link".to_string(),
            "ln -s /dev/null .local/external".to_string(),
            format!("ln -s {}/.local/log log", source.display()),
            format!("ln -s a {}/.local/log", source.display()),
        ] {
            assert_eq!(refused(&cmd, &tree, &source), None, "{cmd}");
        }
    }

    #[test]
    fn fd_duplication_redirects_are_not_misread_as_file_writes() {
        let root = std::env::current_dir().unwrap();
        let source = root.join("guard-source");
        // Read-only commands with `2>&1`, `>&2`, `2>&-` inside source must NOT be refused as `<source>/1`.
        for cmd in [
            "ls 2>&1",
            "git status 2>&1",
            "rg foo 2>&1; echo ok",
            "cat a.txt 2>&1|head",
            "echo hi >&2",
            "ls 2>&-",
            "cat a.txt 2>&1 >/dev/null",
        ] {
            assert_eq!(refused(cmd, &source, &source), None, "{cmd}");
        }
        // Real file redirections (including `&>`, `>>`, backgrounded `> file&`, and quoted `'&file'`) remain refused.
        for (cmd, expected) in [
            ("ls > out.txt", source.join("out.txt")),
            ("ls >> out.txt", source.join("out.txt")),
            ("ls &> out.txt", source.join("out.txt")),
            ("ls &>> out.txt", source.join("out.txt")),
            ("ls 2>&1 > out.txt", source.join("out.txt")),
            ("ls > out.txt&", source.join("out.txt")),
            ("ls > '&1'", source.join("1")),
        ] {
            assert_eq!(refused(cmd, &source, &source), Some(expected), "{cmd}");
        }
    }

    #[test]
    fn git_global_options_and_readonly_subcommands_are_allowed_while_writes_refused() {
        let root = std::env::current_dir().unwrap();
        let source = root.join("guard-source");
        let tree = root.join("guard-worktree");

        // Read-only git commands with global options (-C, --no-optional-locks, --no-pager, -c, --git-dir, --work-tree)
        for cmd in [
            format!("git -C {} rev-parse HEAD", source.display()),
            format!("git -C{} rev-parse HEAD", source.display()),
            "git --no-optional-locks status".to_string(),
            "git --no-pager log -n 5".to_string(),
            format!("git --no-optional-locks -C {} status --short", source.display()),
            format!("git -c color.ui=never -C {} log -1", source.display()),
            format!("git --git-dir={}/.git rev-parse HEAD", source.display()),
            format!("git --git-dir {}/.git --work-tree {} status", source.display(), source.display()),
            format!("git --literal-pathspecs -C {} diff HEAD", source.display()),
            format!("git -C {} cat-file -t HEAD", source.display()),
            format!("git -C {} for-each-ref refs/heads", source.display()),
            format!("git -C {} merge-base HEAD main", source.display()),
            format!("git -C {} ls-tree HEAD", source.display()),
            format!("git -C {} blame Cargo.toml", source.display()),
            format!("git -C {} describe --always", source.display()),
            format!("git -C {} rev-list --count HEAD", source.display()),
            format!("git -C {} show-ref --heads", source.display()),
            format!("git -C {} shortlog -sn", source.display()),
        ] {
            assert_eq!(refused(&cmd, &tree, &source), None, "expected allow from worktree: {cmd}");
            assert_eq!(refused(&cmd, &source, &source), None, "expected allow inside source: {cmd}");
        }

        // Write git subcommands with -C / -c / --git-dir must remain strictly refused.
        for cmd in [
            format!("git -C {} commit -m test", source.display()),
            format!("git -C{} commit -m test", source.display()),
            format!("git -C {} checkout -- a.txt", source.display()),
            format!("git -C {} reset --hard HEAD", source.display()),
            format!("git -C {} clean -fd", source.display()),
            format!("git -C {} add a.txt", source.display()),
            format!("git -C {} rm a.txt", source.display()),
            format!("git -C {} apply patch.diff", source.display()),
            format!("git -C {} gc", source.display()),
            format!("git -C {} prune", source.display()),
            format!("git -c user.name=x -C {} commit -m test", source.display()),
            format!("git --git-dir={}/.git gc", source.display()),
            // Read-only git with file redirection into source must still be refused!
            format!("git -C {} rev-parse HEAD > {}/head.txt", source.display(), source.display()),
        ] {
            assert!(refused(&cmd, &tree, &source).is_some(), "expected refuse from worktree: {cmd}");
            assert!(refused(&cmd, &source, &source).is_some(), "expected refuse inside source: {cmd}");
        }
    }

    #[test]
    fn bash_env_repins_agent_shims_ahead_of_login_profile_local_bin() {
        use std::os::unix::fs::PermissionsExt;
        if !Path::new("/bin/bash").is_file() {
            return;
        }
        let base = std::env::temp_dir().join(format!(
            "delegate-bash-env-pin-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let fake_home = base.join("home");
        let local_bin = fake_home.join(".local/bin");
        let run = base.join("run");
        let shims = run.join("agent-shims");
        std::fs::create_dir_all(&local_bin).unwrap();
        std::fs::create_dir_all(&shims).unwrap();

        // Simulate ~/.profile prepending ~/.local/bin onto PATH on login shells.
        std::fs::write(
            fake_home.join(".profile"),
            "export PATH=\"$HOME/.local/bin:$PATH\"\n",
        )
        .unwrap();
        let real_tool = local_bin.join("deniedtool");
        std::fs::write(&real_tool, "#!/bin/sh\necho REAL_TOOL\nexit 0\n").unwrap();
        std::fs::set_permissions(&real_tool, std::fs::Permissions::from_mode(0o755)).unwrap();

        let shim_tool = shims.join("deniedtool");
        std::fs::write(&shim_tool, "#!/bin/sh\necho SHIM_BLOCKED >&2\nexit 77\n").unwrap();
        std::fs::set_permissions(&shim_tool, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Even without a worktree (guard_source == false), shim_dirs must inject bash-env.
        let meta = serde_json::json!({"env": {}});
        let mut cmd = Command::new("/bin/bash");
        cmd.args(["-lc", "deniedtool"]);
        cmd.env("HOME", &fake_home);
        crate::deny::inject(&mut cmd, &meta, &run).unwrap();
        inject(&mut cmd, &meta, &run).unwrap();

        let out = cmd.output().unwrap();
        assert_eq!(out.status.code(), Some(77), "stdout={:?} stderr={:?}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(String::from_utf8_lossy(&out.stderr).contains("SHIM_BLOCKED"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn bash_env_repins_shims_after_existing_external_bash_env() {
        use std::os::unix::fs::PermissionsExt;
        if !Path::new("/bin/bash").is_file() {
            return;
        }
        let base = std::env::temp_dir().join(format!(
            "delegate-bash-env-prev-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let user_bin = base.join("user-bin");
        let run = base.join("run");
        let shims = run.join("agent-shims");
        std::fs::create_dir_all(&user_bin).unwrap();
        std::fs::create_dir_all(&shims).unwrap();

        let user_tool = user_bin.join("deniedtool");
        std::fs::write(&user_tool, "#!/bin/sh\necho USER_TOOL\nexit 0\n").unwrap();
        std::fs::set_permissions(&user_tool, std::fs::Permissions::from_mode(0o755)).unwrap();

        let shim_tool = shims.join("deniedtool");
        std::fs::write(&shim_tool, "#!/bin/sh\necho SHIM_WINS >&2\nexit 77\n").unwrap();
        std::fs::set_permissions(&shim_tool, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Simulate a user's existing BASH_ENV that prepends user_bin onto PATH.
        let prev_env = base.join("user-bash-env.sh");
        std::fs::write(
            &prev_env,
            format!("export PATH=\"{}:$PATH\"\n", user_bin.display()),
        )
        .unwrap();

        let meta = serde_json::json!({
            "env": {
                "BASH_ENV": prev_env.to_string_lossy(),
            }
        });
        let mut cmd = Command::new("/bin/bash");
        cmd.args(["-lc", "deniedtool"]);
        crate::deny::inject(&mut cmd, &meta, &run).unwrap();
        inject(&mut cmd, &meta, &run).unwrap();

        let generated = std::fs::read_to_string(run.join("bash-env")).unwrap();
        let prev_pos = generated.find("user-bash-env.sh").expect("sources previous BASH_ENV");
        let export_pos = generated.find("export PATH=").expect("pins shim PATH");
        assert!(
            prev_pos < export_pos,
            "export PATH must come AFTER sourcing previous BASH_ENV:\n{generated}"
        );

        let out = cmd.output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(77),
            "stdout={:?} stderr={:?}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stderr).contains("SHIM_WINS"));

        let _ = std::fs::remove_dir_all(&base);
    }
}
