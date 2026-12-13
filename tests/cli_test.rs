use assert_cmd::Command;

#[test]
fn status_reports_missing_token_separately_from_expiry() {
    let home = tempfile::tempdir().unwrap();
    let profile = home.path().join(".claudectl/profiles/missing");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("account.json"),
        r#"{"alias":"missing","saved_at":"2026-09-04T00:00:00Z"}"#,
    )
    .unwrap();
    std::fs::write(
        profile.join("credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":""}}"#,
    )
    .unwrap();
    let output = Command::cargo_bin("claudectl")
        .unwrap()
        .env("HOME", home.path())
        .args(["status", "--details"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("Usage checked at"));
    assert!(stdout.contains("Token expiry"));
    assert!(stdout.contains("Usage fetch"));
    assert!(stdout.contains("unknown"));
    assert!(stdout.contains("missing access token; log in again"));

    std::fs::write(
        profile.join("credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"","expiresAt":1}}"#,
    )
    .unwrap();
    let output = Command::cargo_bin("claudectl")
        .unwrap()
        .env("HOME", home.path())
        .args(["status", "--details"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("expired"));
    assert!(stdout.contains("missing access token; log in again"));
}

#[test]
fn version_flag_prints_package_version() {
    let expected = format!("claudectl {}\n", env!("CARGO_PKG_VERSION"));
    for flag in ["--version", "-V"] {
        let output = Command::cargo_bin("claudectl")
            .unwrap()
            .arg(flag)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
    }
}

#[test]
fn version_and_help_do_not_need_writable_home() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("not-a-dir");
    std::fs::write(&home, "").unwrap();
    for flag in ["--version", "--help"] {
        Command::cargo_bin("claudectl")
            .unwrap()
            .env("HOME", &home)
            .arg(flag)
            .assert()
            .success();
    }
}

#[test]
fn help_shows_all_subcommands() {
    let mut cmd = Command::cargo_bin("claudectl").unwrap();
    let output = cmd.arg("--help").output().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    // The local-profile commands are hidden since SAW-12696 C and keep working
    // (`ux_cli_test::local_profile_commands_are_hidden_but_still_work`).
    for subcommand in [
        "run",
        "status",
        "resets",
        "reset",
        "add",
        "renew",
        "rm",
        "rate",
        "exec",
        "claude",
        "completions",
    ] {
        assert!(stdout.contains(subcommand), "missing {subcommand}");
    }
}

#[test]
fn unknown_subcommand_fails() {
    let mut cmd = Command::cargo_bin("claudectl").unwrap();
    cmd.arg("nonexistent").assert().failure();
}

#[test]
fn completions_emit_profile_completer_for_each_shell() {
    for shell in ["zsh", "bash", "fish"] {
        let mut cmd = Command::cargo_bin("claudectl").unwrap();
        let output = cmd.args(["completions", shell]).output().unwrap();
        assert!(output.status.success(), "{shell} completions failed");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(
            stdout.contains(".claudectl/profiles"),
            "{shell} completions missing profile completer"
        );
    }
}

#[test]
fn zsh_completions_wire_alias_args_to_profile_completer() {
    let mut cmd = Command::cargo_bin("claudectl").unwrap();
    let output = cmd.args(["completions", "zsh"]).output().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(stdout.matches("_claudectl_profiles'").count(), 4);
    assert!(stdout.contains("':alias -- Profile alias to label:_claudectl_profiles'"));
}

#[test]
fn fish_completions_offer_aliases_for_the_label_alias_only() {
    let output = |shell: &str| {
        let output = Command::cargo_bin("claudectl")
            .unwrap()
            .args(["completions", shell])
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap()
    };
    assert!(
        output("fish").contains(
            "__fish_seen_subcommand_from label; and test (count (commandline -opc)) -eq 2"
        )
    );
}

#[test]
fn cached_status_needs_no_network_or_saved_profiles() {
    let home = tempfile::tempdir().unwrap();
    let output = Command::cargo_bin("claudectl")
        .unwrap()
        .env("HOME", home.path())
        .args(["status", "--cached"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(
        String::from_utf8(output.stdout)
            .unwrap()
            .contains("No accounts yet")
    );
}

fn saved_profile(home: &std::path::Path, alias: &str) {
    let paths = claudectl::config::Paths::from_home(home.to_path_buf());
    let creds =
        serde_json::from_str(r#"{"claudeAiOauth":{"accessToken":"test-only-cli"}}"#).unwrap();
    claudectl::profile::save_profile_to(&paths, alias, &creds, None).unwrap();
}

#[cfg(target_os = "linux")]
fn local_store() -> (
    tempfile::TempDir,
    claudectl::config::Paths,
    claudectl::auth_store::AuthStore,
) {
    let home = tempfile::tempdir().unwrap();
    let paths = claudectl::config::Paths::from_home(home.path().to_owned());
    let store = claudectl::auth_store::AuthStore::file_only(paths.clone());
    (home, paths, store)
}

#[cfg(target_os = "linux")]
fn local_cli(home: &std::path::Path) -> Command {
    let mut command = Command::cargo_bin("claudectl").unwrap();
    command.env_clear().env("HOME", home).current_dir(home);
    command
}

#[cfg(target_os = "linux")]
#[test]
fn unnamed_save_requires_both_identity_and_email() {
    let (home, paths, store) = local_store();
    let creds = serde_json::from_value(serde_json::json!({
        "claudeAiOauth": {"accessToken": "fixture"}
    }))
    .unwrap();
    store.write_credentials(&creds).unwrap();

    for (settings, reason) in [
        (
            r#"{"oauthAccount":{"emailAddress":"member@example.org"}}"#,
            "accountUuid",
        ),
        (r#"{"oauthAccount":{"accountUuid":"member"}}"#, "email"),
        ("{}", "email"),
        ("{broken", "failed to parse"),
    ] {
        std::fs::write(paths.claude_json(), settings).unwrap();
        let failure = local_cli(home.path()).arg("save").assert().failure();
        let error = String::from_utf8_lossy(&failure.get_output().stderr);
        assert!(error.contains(reason), "{error}");
        assert!(
            claudectl::profile::get_active_from(&paths)
                .unwrap()
                .is_none()
        );
        assert!(
            claudectl::profile::list_profiles_from(&paths)
                .unwrap()
                .is_empty()
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn save_reports_the_recovery_copy_even_if_marking_it_active_fails() {
    let (home, paths, store) = local_store();
    let creds = serde_json::from_value(serde_json::json!({
        "claudeAiOauth": {"accessToken": "fixture"}
    }))
    .unwrap();
    store.write_credentials(&creds).unwrap();
    std::os::unix::fs::symlink(home.path().join("missing/active"), paths.active_file()).unwrap();

    let failure = local_cli(home.path())
        .args(["save", "work"])
        .assert()
        .failure();
    let error = String::from_utf8_lossy(&failure.get_output().stderr);
    for detail in [
        "recovery-only",
        "claudectl login work",
        "could not mark it active",
    ] {
        assert!(error.contains(detail), "{error}");
    }
    let saved = claudectl::profile::get_profile_from(&paths, "work").unwrap();
    assert!(
        saved
            .read_credentials()
            .unwrap()
            .claude_ai_oauth
            .access_token
            == creds.claude_ai_oauth.access_token
    );
}

// The local CLI uses the file-backed live store on Linux.
#[cfg(target_os = "linux")]
#[test]
fn save_prompts_for_a_distinct_alias_when_the_default_email_has_another_workspace() {
    let (home, paths, store) = local_store();
    let email = "member@example.org";
    let login = |workspace| {
        store
            .write_oauth_account(&serde_json::json!({
                "accountUuid":"member", "emailAddress":email, "organizationUuid":workspace
            }))
            .unwrap();
        let creds =
            serde_json::from_value(serde_json::json!({"claudeAiOauth":{"accessToken":workspace}}))
                .unwrap();
        store.write_credentials(&creds).unwrap();
    };
    let save = |alias: Option<&str>| {
        local_cli(home.path())
            .arg("save")
            .args(alias)
            .output()
            .unwrap()
    };
    login("work");
    assert!(save(None).status.success());
    login("personal");
    let collision = save(None);
    assert!(!collision.status.success());
    assert!(
        String::from_utf8(collision.stderr)
            .unwrap()
            .contains("claudectl save <distinct-alias>")
    );
    let named = save(Some("personal"));
    assert!(named.status.success());
    assert_eq!(
        String::from_utf8(named.stdout).unwrap(),
        "saved profile 'personal' (member@example.org)\n"
    );
    assert!(named.stderr.is_empty());
    for (alias, workspace) in [(email, "work"), ("personal", "personal")] {
        let saved = claudectl::profile::get_profile_from(&paths, alias).unwrap();
        assert_eq!(
            saved.meta.identity().unwrap().organization_uuid.as_deref(),
            Some(workspace)
        );
        assert!(
            saved
                .read_credentials()
                .unwrap()
                .claude_ai_oauth
                .access_token
                == workspace
        );
    }
}

#[test]
fn cached_status_filters_before_loading_other_profiles() {
    let home = tempfile::tempdir().unwrap();
    saved_profile(home.path(), "chosen");
    saved_profile(home.path(), "other");
    let output = Command::cargo_bin("claudectl")
        .unwrap()
        .env("HOME", home.path())
        .args(["status", "chosen", "--cached"])
        .output()
        .unwrap();

    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success());
    assert!(stdout.contains("chosen"));
    assert!(!stdout.contains("other"));
}

#[cfg(target_os = "linux")]
#[test]
fn recovery_save_keeps_rotated_credentials_without_a_stale_workspace() {
    let (home, paths, store) = local_store();
    saved_profile(home.path(), "legacy");
    claudectl::profile::set_active_from(&paths, "legacy").unwrap();
    store
        .write_oauth_account(&serde_json::json!({
            "emailAddress": "member@example.org", "accountUuid": "member", "organizationUuid": "old"
        }))
        .unwrap();
    let rotated = serde_json::from_value(serde_json::json!({
        "claudeAiOauth": {"accessToken": "rotated-fixture"}
    }))
    .unwrap();
    store.write_credentials(&rotated).unwrap();

    let save = local_cli(home.path())
        .args(["save", "recovered"])
        .assert()
        .success();
    assert!(String::from_utf8_lossy(&save.get_output().stderr).contains("recovery-only"));
    let saved = claudectl::profile::get_profile_from(&paths, "recovered").unwrap();
    assert!(
        saved.meta.oauth_account.is_none(),
        "the previous workspace cannot identify these credentials"
    );
    assert!(
        saved
            .read_credentials()
            .unwrap()
            .claude_ai_oauth
            .access_token
            == rotated.claude_ai_oauth.access_token
    );
}

#[cfg(target_os = "linux")]
#[test]
fn named_save_preserves_recovery_credentials_and_explains_exec_repair() {
    for settings in [
        None,
        Some("{broken"),
        Some(r#"{"oauthAccount":{"emailAddress":"member@example.org","accountUuid":" "}}"#),
    ] {
        let (home, paths, store) = local_store();
        let identified =
            serde_json::json!({"accountUuid":"other", "emailAddress":"other@example.org"});
        let other = serde_json::from_value(serde_json::json!({
            "claudeAiOauth":{"accessToken":"other-fixture", "refreshToken":"other-refresh-fixture"}
        }))
        .unwrap();
        claudectl::profile::save_profile_to(&paths, "other", &other, Some(identified)).unwrap();
        let credentials = serde_json::json!({
            "claudeAiOauth": {"accessToken":"fixture", "refreshToken":"rotated-fixture", "expiresAt":4102444800000_i64},
            "extraField":"preserved"
        });
        store
            .write_credentials(&serde_json::from_value(credentials.clone()).unwrap())
            .unwrap();
        if let Some(settings) = settings {
            std::fs::write(paths.claude_json(), settings).unwrap();
        }

        let alias = "-recovery copy";
        let repair = "claudectl login -- '-recovery copy'";
        let save = local_cli(home.path())
            .args(["save", "--", alias])
            .assert()
            .success()
            .stdout("");
        let warning = String::from_utf8_lossy(&save.get_output().stderr);
        for detail in [
            "recovery-only",
            "cannot be used with `claudectl exec`",
            "another profile active",
            repair,
        ] {
            assert!(warning.contains(detail), "{warning}");
        }
        let saved = claudectl::profile::get_profile_from(&paths, alias).unwrap();
        let metadata = || {
            serde_json::from_slice::<serde_json::Value>(
                &std::fs::read(saved.account_path()).unwrap(),
            )
            .unwrap()
        };
        assert_eq!(metadata()["recovery_only"], true);
        assert!(saved.meta.oauth_account.is_none());
        assert!(serde_json::to_value(saved.read_credentials().unwrap()).unwrap() == credentials);

        // A different live login lets exec reach the saved profile's identity check.
        std::fs::write(paths.claude_json(), "{}").unwrap();
        local_cli(home.path())
            .args(["use", "other"])
            .assert()
            .success();
        let exec = local_cli(home.path())
            .args(["exec", "--profile=-recovery copy", "--", "/bin/true"])
            .assert()
            .code(3);
        let error = String::from_utf8_lossy(&exec.get_output().stderr);
        assert!(
            error.contains("no saved accountUuid") && error.contains(repair),
            "{error}"
        );

        let launcher = local_cli(home.path())
            .args([
                "launcher",
                "--profile=-recovery copy",
                "--claude",
                "/bin/true",
                "--out",
                "launcher",
            ])
            .assert()
            .failure();
        assert!(String::from_utf8_lossy(&launcher.get_output().stderr).contains(repair));

        // Replay login's save and activation after a fresh OAuth grant is returned.
        let identified = serde_json::json!({"accountUuid":"recovered-user", "organizationUuid":"recovered-workspace"});
        let renewed = serde_json::from_value(serde_json::json!({
            "claudeAiOauth":{"accessToken":"renewed-fixture", "refreshToken":"renewed-refresh-fixture"}
        })).unwrap();
        claudectl::profile::save_profile_to(&paths, alias, &renewed, Some(identified)).unwrap();
        local_cli(home.path())
            .args(["use", "--", alias])
            .assert()
            .success();
        assert!(metadata().get("recovery_only").is_none());
        assert!(
            store
                .read_credentials()
                .unwrap()
                .claude_ai_oauth
                .access_token
                == renewed.claude_ai_oauth.access_token
        );
    }
}

#[test]
fn concurrent_cli_fails_without_starting_another_check() {
    let home = tempfile::tempdir().unwrap();
    saved_profile(home.path(), "chosen");
    let _lock = claudectl::usage_cache::UsageCache::open(&home.path().join(".claudectl")).unwrap();

    let output = Command::cargo_bin("claudectl")
        .unwrap()
        .env("HOME", home.path())
        .arg("status")
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("usage check already in progress")
    );
}

#[test]
fn cached_and_refresh_flags_conflict() {
    let home = tempfile::tempdir().unwrap();

    Command::cargo_bin("claudectl")
        .unwrap()
        .env("HOME", home.path())
        .args(["status", "--cached", "--refresh"])
        .assert()
        .failure();
}

/// FLT-2518: a reader that closes its end of stdout (`claudectl status | head -n1`) ends
/// the output early. That is success, not a panic.
#[test]
fn status_treats_a_closed_reader_as_early_completion() {
    for args in [
        &["status", "--cached"][..],
        &["status", "--cached", "--json"],
        &["status", "--cached", "--details"],
    ] {
        let home = tempfile::tempdir().unwrap();
        let (reader, writer) = std::io::pipe().unwrap();
        // The reader is gone before claudectl writes its first line.
        drop(reader);
        let output = std::process::Command::new(assert_cmd::cargo::cargo_bin("claudectl"))
            .env("HOME", home.path())
            .args(args)
            .stdout(writer)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains("panicked"), "{args:?}: {stderr}");
        assert_eq!(output.status.code(), Some(0), "{args:?}: {stderr}");
    }
}

/// FLT-2518: other stdout write failures stay errors, without a panic.
#[cfg(target_os = "linux")]
#[test]
fn status_reports_other_stdout_write_failures() {
    let home = tempfile::tempdir().unwrap();
    let full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let output = std::process::Command::new(assert_cmd::cargo::cargo_bin("claudectl"))
        .env("HOME", home.path())
        .args(["status", "--cached"])
        .stdout(full)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.starts_with("error: "), "{stderr}");
}

#[test]
fn status_default_explains_login_without_token_columns() {
    let home = tempfile::tempdir().unwrap();
    saved_profile(home.path(), "missing");
    std::fs::write(
        home.path()
            .join(".claudectl/profiles/missing/credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":""}}"#,
    )
    .unwrap();
    let output = Command::cargo_bin("claudectl")
        .unwrap()
        .env("HOME", home.path())
        .args(["status", "--cached"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    // The compact view (SAW-12677): the state, and the fix as the Next line.
    assert!(text.contains("login needed"), "{text}");
    assert!(text.contains("Next: claudectl login 'missing'"), "{text}");
    assert!(!text.contains("Token expiry"), "{text}");
    assert!(!text.contains("Usage fetch"), "{text}");
}

#[test]
fn exec_refuses_the_active_profile_before_any_network_or_child() {
    let home = tempfile::tempdir().unwrap();
    let profile = home.path().join(".claudectl/profiles/work");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("account.json"),
        r#"{"alias":"work","saved_at":"2026-09-30T00:00:00Z","oauth_account":{"accountUuid":"uuid-work"}}"#,
    )
    .unwrap();
    std::fs::write(
        profile.join("credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"placeholder","refreshToken":"placeholder-r","expiresAt":99999999999999}}"#,
    )
    .unwrap();
    std::fs::write(home.path().join(".claudectl/active"), "work").unwrap();
    let marker = home.path().join("child-ran");
    let output = Command::cargo_bin("claudectl")
        .unwrap()
        .env("HOME", home.path())
        .args(["exec", "--profile", "work", "--", "/usr/bin/touch"])
        .arg(&marker)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(5));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("is the active profile"), "{stderr}");
    assert!(!marker.exists(), "no child may run for the active profile");
}

#[test]
fn exec_requires_a_command_after_the_separator() {
    let home = tempfile::tempdir().unwrap();
    let output = Command::cargo_bin("claudectl")
        .unwrap()
        .env("HOME", home.path())
        .args(["exec", "--profile", "work"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn label_shows_in_list_and_clears() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".claudectl/profiles/work");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("account.json"),
        r#"{"alias":"work","saved_at":"2026-01-01T00:00:00Z","oauth_account":{"emailAddress":"w@x.io"}}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"t"}}"#,
    )
    .unwrap();
    let run = |args: &[&str]| {
        let output = Command::cargo_bin("claudectl")
            .unwrap()
            .args(args)
            .env("HOME", home.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    assert!(run(&["label", "work", "Team seat"]).contains("labelled 'work' as 'Team seat'"));
    assert!(run(&["list"]).contains("work [Team seat] (w@x.io)"));
    assert!(run(&["label", "work"]).contains("cleared the label of 'work'"));
    assert!(run(&["list"]).contains("  work (w@x.io)"));
}

#[test]
fn bash_completions_offer_aliases_only_for_the_alias_argument() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".claudectl/profiles/work")).unwrap();
    let output = Command::cargo_bin("claudectl")
        .unwrap()
        .args(["completions", "bash"])
        .output()
        .unwrap();
    let script = home.path().join("claudectl.bash");
    std::fs::write(&script, output.stdout).unwrap();
    let complete = |words: &str, cword: usize| {
        let output = std::process::Command::new("bash")
            .arg("-c")
            .arg(format!(
                "source '{}'; COMP_WORDS=({words}); COMP_CWORD={cword}; \
                 _claudectl_with_profiles claudectl \"${{COMP_WORDS[COMP_CWORD]}}\"; \
                 printf '%s\\n' \"${{COMPREPLY[@]}}\"",
                script.display()
            ))
            .env("HOME", home.path())
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap()
    };
    assert!(
        complete("claudectl label ''", 2)
            .lines()
            .any(|w| w == "work")
    );
    assert!(complete("claudectl use ''", 2).lines().any(|w| w == "work"));
    assert!(
        !complete("claudectl label work ''", 3)
            .lines()
            .any(|w| w == "work")
    );
}

#[test]
fn rate_without_lanes_reports_no_activity() {
    let home = tempfile::tempdir().unwrap();
    let output = Command::cargo_bin("claudectl")
        .unwrap()
        .args(["rate", "--json"])
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert!(output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["version"], 1);
    assert_eq!(report["window_minutes"], 10);
    assert_eq!(report["accounts"], serde_json::json!([]));
    assert_eq!(report["skipped"], 0);
}

#[test]
fn run_help_discloses_quiet_window_and_residual_race() {
    for args in [vec!["run", "--help"], vec!["server", "run", "--help"]] {
        let output = Command::cargo_bin("claudectl")
            .unwrap()
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success());
        let help = String::from_utf8(output.stdout).unwrap();
        assert!(help.contains("this session's own authentication failure"));
        assert!(help.contains("same session and account"));
        assert!(help.contains("Token expiry alone follows renewal"));
        assert!(help.contains("A new revision alone does not restart a healthy session"));
        assert!(help.contains("five minutes of the held token's expiry"));
        assert!(help.contains("running turns and the quiet window"));
        assert!(
            help.contains("Authentication recovery skips the quiet window and post-cron cooldown")
        );
        assert!(help.contains("CLAUDECTL_RESTART_MAX_WAIT_SECS (600 seconds by default)"));
        assert!(help.contains("post-cron cooldown"));
        assert!(!help.contains("restarts immediately"));
        assert!(help.contains("Request failover when the account reaches a usage limit"));
        assert!(help.contains("Ordinary failover requires ten minutes of observed quiet"));
        assert!(help.contains("full weekly account window"));
        assert!(!help.contains("currently deferred"));
        assert!(help.contains("Forced restarts can discard background work and draft input"));
        assert!(help.contains("a late prompt can be cut off at SIGTERM"));
        assert!(help.contains("No prompt collection or replay"));
    }
}
