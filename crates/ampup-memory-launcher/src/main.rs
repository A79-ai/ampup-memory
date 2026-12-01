//! The AmpUp Memory plugin's MCP server on Windows, committed to the plugin as `bin/ampup-memory-client.exe`.
//!
//! Claude Code starts a plugin's MCP server itself, with no shell, and on Windows a command with no extension
//! (`.mcp.json` names `bin/ampup-memory-client`, the launcher script the hooks run) runs the `.exe` beside it. That
//! is this program, which runs the launcher script with Git Bash, as Claude Code runs the hooks, passing its arguments
//! and its stdin and stdout on: the script installs the client where it isn't installed yet and runs it. So the MCP
//! server works from a session's start, before any hook has run, as it does on macOS and Linux.
//!
//! The hooks never run this: Git Bash runs the script, whose name matches exactly.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

fn main() -> ExitCode {
    let Ok(me) = std::env::current_exe() else {
        return fail("can't tell where it is installed".into());
    };
    let script = me.with_file_name("ampup-memory-client");
    let Some(bash) = git_bash() else {
        return fail(
            "it needs Git for Windows (Git Bash), which Claude Code also runs the plugin's hooks with: \
             install it from https://git-scm.com/download/win, or set CLAUDE_CODE_GIT_BASH_PATH to its bash.exe"
                .into(),
        );
    };
    match Command::new(&bash)
        .arg(posix(&script))
        .args(std::env::args_os().skip(1))
        .status()
    {
        Ok(s) => ExitCode::from(s.code().map_or(1, |c| c.clamp(0, 255) as u8)),
        Err(e) => fail(format!("couldn't run {}: {e}", bash.display())),
    }
}

fn fail(why: String) -> ExitCode {
    eprintln!("AmpUp Memory's MCP server didn't start: {why}");
    ExitCode::FAILURE
}

/// The script's path as Claude Code hands it to Git Bash for the hooks (`C:/Users/...`): forward slashes, and no
/// `\\?\` prefix.
fn posix(p: &Path) -> OsString {
    let s = p.to_string_lossy();
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
    s.replace('\\', "/").into()
}

/// Git for Windows' bash, as Claude Code finds it: `CLAUDE_CODE_GIT_BASH_PATH`, else beside the `git.exe` on the
/// PATH (its `cmd\`, `bin\` or `mingw64\bin\`), else where its installer puts it, for everyone or for this user.
/// Never a `bash.exe` from the PATH itself, which may be WSL's (`System32\bash.exe`), and never a relative path.
fn git_bash() -> Option<PathBuf> {
    // Absolute paths alone: a relative one (a `.` on the PATH) is the project's directory, which the MCP server runs
    // in, and a checkout must not put a bash there that this would run.
    let file = |p: PathBuf| (p.is_absolute() && p.is_file()).then_some(p);
    let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
    if let Some(b) = var("CLAUDE_CODE_GIT_BASH_PATH")
        .map(PathBuf::from)
        .and_then(file)
    {
        return Some(b);
    }
    if let Some(path) = var("PATH") {
        for dir in std::env::split_paths(&path) {
            if dir.is_absolute()
                && dir.join("git.exe").is_file()
                && let Some(b) = dir
                    .ancestors()
                    .take(3)
                    .find_map(|d| file(d.join("bin").join("bash.exe")))
            {
                return Some(b);
            }
        }
    }
    [
        ("ProgramW6432", &["Git"][..]),
        ("ProgramFiles", &["Git"][..]),
        ("LOCALAPPDATA", &["Programs", "Git"][..]),
    ]
    .iter()
    .find_map(|(root, parts)| {
        let mut p = PathBuf::from(var(root)?);
        p.extend(parts.iter());
        file(p.join("bin").join("bash.exe"))
    })
}
