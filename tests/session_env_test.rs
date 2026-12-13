#![cfg(unix)]
//! The shared command helper keeps a live `claudectl run` session out of the tests.
mod common;

use claudectl::central::shim;

#[test]
fn a_test_command_drops_the_live_session_and_keeps_explicit_values() {
    const LIVE: &str = "CLAUDECTL_TEST_LIVE_SESSION";
    let session = [
        "CLAUDECTL_SERVER_RUN",
        "CLAUDECTL_SERVICE_TOKEN",
        "CLAUDECTL_SERVER_URL",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDE_CONFIG_DIR",
    ];
    if std::env::var_os(LIVE).is_none() {
        // Run this test again in a process that really inherits a session and its shim.
        let root = tempfile::tempdir().unwrap();
        let script = format!("#!/bin/sh\n{}\n", shim::MARKER);
        std::fs::write(root.path().join("claude"), script).unwrap();
        let name = "a_test_command_drops_the_live_session_and_keeps_explicit_values";
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .envs(session.map(|name| (name, "live")))
            .env("PATH", format!("{}:/usr/bin:/bin", root.path().display()))
            .env(LIVE, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{output:?}");
        assert!(stdout.contains("1 passed"), "{stdout}");
        return;
    }
    let env_of = |command: &mut std::process::Command| {
        let output = command.output().unwrap();
        assert!(output.status.success());
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let raw = env_of(&mut std::process::Command::new("env"));
    let clean = env_of(&mut common::command("env"));
    for name in session {
        let live = format!("{name}=live");
        assert!(raw.lines().any(|line| line == live), "fixture lacks {name}");
        let prefix = format!("{name}=");
        let inherited = clean.lines().any(|line| line.starts_with(&prefix));
        assert!(!inherited, "{name} was inherited");
        let mut explicit = common::command("env");
        let kept = env_of(explicit.env(name, "explicit"));
        assert!(kept.lines().any(|line| line == format!("{name}=explicit")));
    }
    assert!(!raw.lines().any(|line| line == "PATH=/usr/bin:/bin"));
    assert!(clean.lines().any(|line| line == "PATH=/usr/bin:/bin"));
    let kept = env_of(common::command("/usr/bin/env").env("PATH", "/explicit"));
    assert!(kept.lines().any(|line| line == "PATH=/explicit"));
}
