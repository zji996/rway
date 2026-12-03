use crate::common::Res;
use std::env;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const PRIMARY_BIN_NAME: &str = "rway-tui";
const LEGACY_BIN_NAME: &str = "delegate-tui";

fn is_executable_file(path: &Path) -> bool {
    path.is_file()
        && path
            .metadata()
            .is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let paths = env::var_os("PATH")?;
    for dir in env::split_paths(&paths) {
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn find_tui_binary() -> Option<PathBuf> {
    for env_key in ["RWAY_TUI_BIN", "DELEGATE_TUI_BIN"] {
        if let Ok(explicit) = env::var(env_key) {
            let trimmed = explicit.trim();
            if !trimmed.is_empty() {
                let p = PathBuf::from(trimmed);
                if is_executable_file(&p) {
                    return Some(p);
                }
                // Explicit override points to a missing/non-executable path: do not silently fall back.
                return None;
            }
        }
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            for name in [PRIMARY_BIN_NAME, LEGACY_BIN_NAME] {
                let sibling = dir.join(name);
                if is_executable_file(&sibling) {
                    return Some(sibling);
                }
            }
        }
    }
    find_in_path(PRIMARY_BIN_NAME).or_else(|| find_in_path(LEGACY_BIN_NAME))
}

pub fn command(args: &[String]) -> Res<i32> {
    let Some(bin) = find_tui_binary() else {
        let cli = crate::common::cli_name();
        eprintln!(
            "{cli} tui: 未找到 `{PRIMARY_BIN_NAME}`（或兼容 `{LEGACY_BIN_NAME}`）二进制。\n\
             安装方法：\n\
             \x20 1. 在 rway 仓库运行: ./scripts/fetch-binary.sh rway  （或 ./scripts/install.sh）\n\
             \x20 2. 或从源码编译: cargo build --release -p rway-tui\n\
             \x20    并将 target/release/{PRIMARY_BIN_NAME} 放到 {cli} 同目录或 PATH 中（或设 RWAY_TUI_BIN / DELEGATE_TUI_BIN）。"
        );
        return Ok(1);
    };

    let mut cmd = Command::new(&bin);
    cmd.args(args);
    let exe = crate::common::script();
    if env::var_os("RWAY_BIN").is_none() {
        cmd.env("RWAY_BIN", &exe);
    }
    if env::var_os("DELEGATE_BIN").is_none() {
        cmd.env("DELEGATE_BIN", &exe);
    }
    let err = cmd.exec();
    Err(format!("failed to exec {}: {err}", bin.display()))
}
