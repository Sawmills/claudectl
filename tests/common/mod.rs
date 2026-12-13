//! Keeps a live `claudectl run` session out of the commands under test: its token, run
//! marker, config, service account and shim `PATH` entry.
#![allow(dead_code)] // Each test binary uses only some of these.
use claudectl::central::shim;
use std::ffi::{OsStr, OsString};
use std::process::Command as StdCommand;

/// A command that inherits the test environment without the live session.
pub fn command(program: impl AsRef<OsStr>) -> StdCommand {
    let mut command = StdCommand::new(program);
    scrub(&mut command, std::env::vars_os());
    command
}

/// Stands in for `assert_cmd::Command` in a test file, so each `cargo_bin` there is isolated.
pub struct Command;
impl Command {
    pub fn cargo_bin(name: &str) -> Result<assert_cmd::Command, assert_cmd::cargo::CargoError> {
        // With a Cargo target runner, the program is the runner and the binary an argument.
        let bin = assert_cmd::Command::cargo_bin(name)?;
        let mut isolated = command(bin.get_program());
        isolated.args(bin.get_args());
        Ok(isolated.into())
    }
}

/// Remove the session variables in `inherited` from `command`. Variables the command
/// already sets stay, and so do the `CLAUDECTL_TEST_*` test settings.
pub fn scrub(command: &mut StdCommand, inherited: impl IntoIterator<Item = (OsString, OsString)>) {
    for (name, value) in inherited {
        if command.get_envs().any(|(set, _)| set == name) {
            continue;
        }
        if name == "PATH" {
            command.env("PATH", without_shims(&value));
        } else if name.to_str().is_some_and(|name| {
            (name.starts_with("CLAUDE") || name.starts_with("ANTHROPIC_"))
                && !name.starts_with("CLAUDECTL_TEST_")
        }) {
            command.env_remove(name);
        }
    }
}

/// The inherited `PATH` without the directories that hold a claudectl shim.
pub fn path() -> String {
    let path = without_shims(&std::env::var_os("PATH").unwrap());
    path.into_string().unwrap()
}

fn without_shims(path: &OsStr) -> OsString {
    let dirs = std::env::split_paths(path).filter(|dir| !shim::is_shim(&dir.join("claude")));
    std::env::join_paths(dirs).unwrap()
}

/// Run `test` again in its own process, without the live session and with `env`, for code
/// that reads the process environment. Returns false in that process: run the test body.
pub fn rerun(test: &str, env: &[(&str, &str)]) -> bool {
    const CHILD: &str = "CLAUDECTL_TEST_RERUN";
    if std::env::var(CHILD).as_deref() == Ok(test) {
        return false;
    }
    let output = command(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .envs(env.iter().copied())
        .env(CHILD, test)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    true
}
