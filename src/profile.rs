use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::api::CredentialsFile;
use crate::auth_store::AuthStore;
use crate::config::{self, Paths};

/// Claude's account and, when known, the workspace of one OAuth login.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileIdentity {
    pub account_uuid: String,
    pub organization_uuid: Option<String>,
}

pub(crate) fn identity_field(value: &serde_json::Value) -> Option<&str> {
    value.as_str().filter(|s| {
        !s.is_empty() && s.len() <= 256 && s.trim() == *s && !s.chars().any(char::is_control)
    })
}

impl ProfileIdentity {
    pub fn from_oauth_account(account: &serde_json::Value) -> Option<Self> {
        let field = |key: &str| account.get(key).and_then(identity_field).map(str::to_owned);
        Some(Self {
            account_uuid: field("accountUuid")?,
            organization_uuid: field("organizationUuid"),
        })
    }

    /// Two logins for one account may share a grant unless both workspaces are known to differ.
    pub fn may_share_grant(&self, other: &Self) -> bool {
        self.account_uuid == other.account_uuid
            && self
                .organization_uuid
                .as_ref()
                .zip(other.organization_uuid.as_ref())
                .is_none_or(|(left, right)| left == right)
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct AccountMeta {
    pub alias: String,
    pub saved_at: String,
    /// `oauthAccount` blob from ~/.claude.json (None when login couldn't fetch identity).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oauth_account: Option<serde_json::Value>,
    /// Display name for the account. Display only: it need not be unique.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

impl AccountMeta {
    pub fn identity(&self) -> Option<ProfileIdentity> {
        ProfileIdentity::from_oauth_account(self.oauth_account.as_ref()?)
    }

    /// The identity required by exec and launchers, with the repair command for the requested alias.
    pub fn exec_identity(&self, alias: &str) -> Result<ProfileIdentity> {
        self.identity().with_context(|| {
            format!(
                "'{alias}' has no saved accountUuid; run `{}` again",
                crate::shell::login_command(alias)
            )
        })
    }

    pub fn email(&self) -> Option<&str> {
        self.oauth_account.as_ref()?.get("emailAddress")?.as_str()
    }

    pub fn account_uuid(&self) -> Option<&str> {
        self.oauth_account.as_ref()?.get("accountUuid")?.as_str()
    }
}

pub struct Profile {
    pub meta: AccountMeta,
    pub dir: PathBuf,
}

impl Profile {
    /// Older activations without identity metadata could leave the previous
    /// workspace in Claude's settings. It cannot identify this profile.
    pub fn live_account(&self, store: &AuthStore) -> Result<Option<serde_json::Value>> {
        if self.meta.oauth_account.is_none() {
            return Ok(None);
        }
        store.read_oauth_account()
    }

    /// A conflicting identity is a different login. When the identity is incomplete,
    /// require a credential in common, or leave the live login in place for recovery.
    pub fn matches_login(
        &self,
        live: Option<&serde_json::Value>,
        credentials: &CredentialsFile,
    ) -> Result<bool> {
        match (
            live.and_then(ProfileIdentity::from_oauth_account),
            self.meta.identity(),
        ) {
            (Some(live), Some(saved)) => {
                if !live.may_share_grant(&saved) {
                    return Ok(false);
                }
                if live.organization_uuid.is_some() && saved.organization_uuid.is_some() {
                    return Ok(true);
                }
            }
            _ if self
                .meta
                .email()
                .zip(live.and_then(|a| a["emailAddress"].as_str()))
                .is_some_and(|(saved, current)| {
                    !saved.is_empty() && !current.is_empty() && !saved.eq_ignore_ascii_case(current)
                }) =>
            {
                return Ok(false);
            }
            _ => {}
        }
        if !self.shares_credentials(credentials) {
            bail!(
                "The live login may hold the only current credentials for this workspace. Save it with claudectl save <distinct-alias> before switching."
            );
        }
        Ok(true)
    }

    pub fn shares_credentials(&self, credentials: &CredentialsFile) -> bool {
        self.read_credentials().is_ok_and(|saved| {
            let saved = saved.claude_ai_oauth;
            let live = &credentials.claude_ai_oauth;
            (!saved.access_token.is_empty() && saved.access_token == live.access_token)
                || saved.refresh_token.as_deref().is_some_and(|token| {
                    !token.is_empty() && Some(token) == live.refresh_token.as_deref()
                })
        })
    }

    fn ensure_local(&self) -> Result<()> {
        let root = self
            .dir
            .parent()
            .and_then(|p| p.parent())
            .context("invalid profile path")?;
        crate::central::ensure_local(root, &self.meta.alias)
    }
    pub fn credentials_path(&self) -> PathBuf {
        self.dir.join("credentials.json")
    }

    pub fn account_path(&self) -> PathBuf {
        self.dir.join("account.json")
    }

    pub fn read_credentials(&self) -> Result<CredentialsFile> {
        self.ensure_local()?;
        let path = self.credentials_path();
        let contents = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let creds = serde_json::from_str(&contents)
            .map_err(|_| anyhow::anyhow!("failed to parse saved credentials"))?;
        crate::central::ensure_local_grant(
            self.dir
                .parent()
                .and_then(|p| p.parent())
                .context("invalid profile path")?,
            &self.meta,
            &creds,
        )?;
        Ok(creds)
    }

    pub fn write_credentials(&self, creds: &CredentialsFile) -> Result<()> {
        self.ensure_local()?;
        crate::central::ensure_local_grant(
            self.dir
                .parent()
                .and_then(|p| p.parent())
                .context("invalid profile path")?,
            &self.meta,
            creds,
        )?;
        let json = serde_json::to_string(creds)?;
        let path = self.credentials_path();
        // Atomic: a failed write keeps the old file whole.
        let write = || -> Result<()> {
            let mut tmp = tempfile::NamedTempFile::new_in(&self.dir)?;
            std::io::Write::write_all(&mut tmp, json.as_bytes())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                tmp.as_file()
                    .set_permissions(std::fs::Permissions::from_mode(0o600))?;
            }
            tmp.as_file().sync_all()?;
            tmp.persist(&path)?;
            Ok(())
        };
        write().with_context(|| format!("failed to write {}", path.display()))
    }
}

pub fn validate_alias(alias: &str) -> Result<&str> {
    let alias = alias.trim();
    if alias.is_empty() {
        bail!("alias must not be empty");
    }
    if alias.contains('/') || alias.contains('\\') || alias == "." || alias == ".." {
        bail!("alias must not contain path separators");
    }
    Ok(alias)
}

// === Paths-accepting versions (testable) ===

pub fn list_profiles_from(paths: &Paths) -> Result<Vec<Profile>> {
    let profiles_dir = paths.profiles_dir();
    if !profiles_dir.exists() {
        return Ok(vec![]);
    }
    let mut profiles = Vec::new();
    for entry in std::fs::read_dir(&profiles_dir)
        .with_context(|| format!("failed to read {}", profiles_dir.display()))?
    {
        let path = entry?.path();
        if !path.is_dir() || !path.join("account.json").exists() {
            continue;
        }
        let meta = read_account_meta(&path)?;
        profiles.push(Profile { meta, dir: path });
    }
    profiles.sort_by(|a, b| a.meta.alias.cmp(&b.meta.alias));
    Ok(profiles)
}

pub fn get_profile_from(paths: &Paths, alias: &str) -> Result<Profile> {
    let dir = paths.profiles_dir().join(alias);
    if !dir.exists() {
        bail!("profile '{}' not found", alias);
    }
    let meta = read_account_meta(&dir)?;
    Ok(Profile { meta, dir })
}

pub fn save_profile_to(
    paths: &Paths,
    alias: &str,
    creds: &CredentialsFile,
    oauth_account: Option<serde_json::Value>,
) -> Result<Profile> {
    let alias = validate_alias(alias)?;
    crate::central::ensure_local(&paths.claudectl_dir(), alias)?;
    let dir = paths.profiles_dir().join(alias);
    std::fs::create_dir_all(&dir).with_context(|| format!("failed to create {}", dir.display()))?;

    // A re-save keeps the label the user gave the alias.
    let label = read_account_meta(&dir).ok().and_then(|meta| meta.label);
    let meta = AccountMeta {
        alias: alias.to_string(),
        saved_at: chrono::Utc::now().to_rfc3339(),
        oauth_account,
        label,
    };
    let profile = Profile { meta, dir };
    profile.write_credentials(creds)?;
    write_account_meta(&profile.dir, &profile.meta)?;
    Ok(profile)
}

/// Longest label accepted, in characters.
pub const MAX_LABEL_CHARS: usize = 40;

/// Set a profile's display label, or clear it when `label` is None or blank.
/// Returns the stored label.
pub fn set_label_from(
    paths: &Paths,
    store: &AuthStore,
    alias: &str,
    label: Option<&str>,
) -> Result<Option<String>> {
    let alias = validate_alias(alias)?;
    let label = normalize_label(label)?;
    let _auth_lock = store.lock_auth_state()?;
    let mut profile = get_profile_from(paths, alias)?;
    profile.meta.label = label.clone();
    write_account_meta(&profile.dir, &profile.meta)?;
    Ok(label)
}

fn normalize_label(label: Option<&str>) -> Result<Option<String>> {
    let Some(label) = label.map(str::trim).filter(|label| !label.is_empty()) else {
        return Ok(None);
    };
    if label.chars().count() > MAX_LABEL_CHARS {
        bail!("label must be at most {MAX_LABEL_CHARS} characters");
    }
    if label.chars().any(char::is_control) {
        bail!("label must not contain control characters");
    }
    Ok(Some(label.to_string()))
}

pub fn delete_profile_from(paths: &Paths, alias: &str) -> Result<()> {
    let dir = paths.profiles_dir().join(alias);
    if !dir.exists() {
        bail!("profile '{}' not found", alias);
    }
    std::fs::remove_dir_all(&dir).with_context(|| format!("failed to remove {}", dir.display()))?;
    Ok(())
}

pub fn get_active_from(paths: &Paths) -> Result<Option<String>> {
    let active_file = paths.active_file();
    if !active_file.exists() {
        return Ok(None);
    }
    let contents = std::fs::read_to_string(&active_file)?;
    let alias = contents.trim().to_string();
    if alias.is_empty() {
        return Ok(None);
    }
    Ok(Some(alias))
}

pub fn set_active_from(paths: &Paths, alias: &str) -> Result<()> {
    std::fs::write(paths.active_file(), alias)?;
    Ok(())
}

pub fn clear_active_from(paths: &Paths) -> Result<()> {
    let active_file = paths.active_file();
    if active_file.exists() {
        std::fs::remove_file(active_file)?;
    }
    Ok(())
}

/// Switch the live Claude Code auth to `alias`. Returns the profile's email
/// for display. Pure local operation — never contacts Anthropic.
pub fn switch_to(store: &AuthStore, paths: &Paths, alias: &str) -> Result<String> {
    let _auth_lock = store.lock_auth_state()?;
    let profile = get_profile_from(paths, alias)?;
    let creds = profile.read_credentials()?;
    store.ensure_keychain_ready()?;
    let target_account = profile.meta.oauth_account.as_ref();
    let live_account = store.oauth_account_before_switch(target_account.is_some())?;

    // Fold tokens Claude Code rotated back into the outgoing profile before we
    // overwrite the live auth; otherwise they're lost and the profile later
    // looks expired even though the seat is fine. Keep the capture in memory
    // until the target write succeeds, so a failed switch does not mutate the
    // outgoing saved profile.
    let outgoing = prepare_outgoing_capture(store, paths, live_account.clone())?;
    let clear_identity = target_account.is_none() && live_account.is_some();
    if clear_identity {
        // A failed clear must leave the previous workspace's credentials live.
        store.replace_oauth_account(None)?;
    }
    let mut committed = false;
    let write = store.write_credentials_after_live_commit(&creds, || {
        committed = true;
        persist_outgoing_capture(outgoing);
    });
    if let Err(error) = write {
        if clear_identity && !committed {
            store.replace_oauth_account(live_account.as_ref()).context(
                "could not restore the previous workspace after the credential write failed",
            )?;
        }
        return Err(error);
    }
    if let Some(account) = target_account {
        store.write_oauth_account(account)?;
    }
    set_active_from(paths, alias)?;
    Ok(profile.meta.email().unwrap_or("unknown").to_string())
}

struct OutgoingCapture {
    profile: Profile,
    live_creds: CredentialsFile,
    live_account: Option<serde_json::Value>,
}

/// Best-effort read of the live (possibly rotated) tokens for the active
/// profile. Skipped with a warning when the live identity no longer matches
/// the profile. Preserve the live login if a legacy workspace cannot be verified.
fn prepare_outgoing_capture(
    store: &AuthStore,
    paths: &Paths,
    live_account: Option<serde_json::Value>,
) -> Result<Option<OutgoingCapture>> {
    let Ok(Some(alias)) = get_active_from(paths) else {
        return Ok(None);
    };
    let Ok(profile) = get_profile_from(paths, &alias) else {
        return Ok(None);
    };
    let Ok(live_creds) = store.read_credentials() else {
        return Ok(None);
    };
    let live_account = profile.meta.oauth_account.as_ref().and(live_account);

    if !profile.matches_login(live_account.as_ref(), &live_creds)? {
        eprintln!(
            "warning: could not confirm the live workspace for active profile '{alias}'; skipping token capture"
        );
        return Ok(None);
    }

    Ok(Some(OutgoingCapture {
        profile,
        live_creds,
        live_account,
    }))
}

fn persist_outgoing_capture(capture: Option<OutgoingCapture>) {
    let Some(capture) = capture else {
        return;
    };
    let alias = capture.profile.meta.alias.as_str();
    if let Err(e) = capture.profile.write_credentials(&capture.live_creds) {
        eprintln!("warning: failed to capture tokens for profile '{alias}': {e}");
        return;
    }
    if let Some(account) = capture.live_account
        && let Some(live) = ProfileIdentity::from_oauth_account(&account)
        && (live.organization_uuid.is_some()
            || capture
                .profile
                .meta
                .identity()
                .is_none_or(|saved| saved.organization_uuid.is_none()))
    {
        let meta = AccountMeta {
            oauth_account: Some(account),
            ..capture.profile.meta.clone()
        };
        if let Err(e) = write_account_meta(&capture.profile.dir, &meta) {
            eprintln!("warning: failed to update identity for profile '{alias}': {e}");
        }
    }
}

fn read_account_meta(dir: &std::path::Path) -> Result<AccountMeta> {
    let path = dir.join("account.json");
    let contents = std::fs::read_to_string(&path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    serde_json::from_str(&contents).with_context(|| format!("failed to parse {}", path.display()))
}

/// Replace account.json atomically, so a reader never sees a partial file.
fn write_account_meta(dir: &std::path::Path, meta: &AccountMeta) -> Result<()> {
    let mut record = serde_json::to_value(meta)?;
    // Derive the marker on every write so a repaired profile clears it.
    if meta.identity().is_none() {
        record["recovery_only"] = true.into();
    }
    let json = serde_json::to_string_pretty(&record)?;
    let tmp = dir.join(".account.json.tmp");
    std::fs::write(&tmp, json).with_context(|| format!("failed to write {}", tmp.display()))?;
    let path = dir.join("account.json");
    std::fs::rename(&tmp, &path)
        .with_context(|| format!("failed to replace {}", path.display()))?;
    Ok(())
}

// === Default-paths wrappers (used by commands) ===

pub fn list_profiles() -> Result<Vec<Profile>> {
    list_profiles_from(&config::default_paths()?)
}
pub fn get_active() -> Result<Option<String>> {
    get_active_from(&config::default_paths()?)
}

/// Save a rotated grant into its profile and every non-active sibling that held the same
/// refresh grant (the rotation invalidated their copy too).
pub fn persist_rotated_grant(
    paths: &Paths,
    active: Option<&str>,
    origin: &Profile,
    rotated: &CredentialsFile,
    original_grant_key: &str,
) -> Result<()> {
    // The provider already invalidated the old refresh token: save the origin before any
    // fallible listing, then every matching holder even when another write fails. Each write
    // is atomic, so a failed one keeps its old file whole.
    let mut failures = Vec::new();
    if origin.write_credentials(rotated).is_err() {
        failures.push(origin.meta.alias.clone());
    }
    // Rotation changes the grant for every saved copy, including unexpired
    // aliases and aliases excluded by a focused status request.
    for sibling in list_profiles_from(paths)? {
        if sibling.meta.alias == origin.meta.alias || active == Some(sibling.meta.alias.as_str()) {
            continue;
        }
        let mut creds = match sibling.read_credentials() {
            Ok(creds) => creds,
            // An unreadable profile cannot be identified as a matching grant.
            // Its status row reports that error independently.
            Err(_) => continue,
        };
        if creds
            .claude_ai_oauth
            .refresh_token
            .as_deref()
            .map(crate::usage_cache::UsageCache::key)
            .as_deref()
            != Some(original_grant_key)
        {
            continue;
        }
        creds.claude_ai_oauth.access_token = rotated.claude_ai_oauth.access_token.clone();
        creds.claude_ai_oauth.refresh_token = rotated.claude_ai_oauth.refresh_token.clone();
        creds.claude_ai_oauth.expires_at = rotated.claude_ai_oauth.expires_at;
        if sibling.write_credentials(&creds).is_err() {
            failures.push(sibling.meta.alias.clone());
        }
    }
    anyhow::ensure!(
        failures.is_empty(),
        "could not update saved aliases: {}",
        failures.join(", ")
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::OauthCreds;

    #[test]
    fn label_is_set_trimmed_kept_on_resave_and_cleared() {
        let (_tmp, paths, store) = setup();
        save_profile_to(&paths, "work", &creds("a"), Some(account("w@x", "u1"))).unwrap();
        assert_eq!(
            set_label_from(&paths, &store, "work", Some("  Team seat ")).unwrap(),
            Some("Team seat".to_string())
        );
        assert_eq!(
            get_profile_from(&paths, "work")
                .unwrap()
                .meta
                .label
                .as_deref(),
            Some("Team seat")
        );
        save_profile_to(&paths, "work", &creds("b"), Some(account("w@x", "u1"))).unwrap();
        assert_eq!(
            get_profile_from(&paths, "work")
                .unwrap()
                .meta
                .label
                .as_deref(),
            Some("Team seat")
        );
        assert_eq!(
            set_label_from(&paths, &store, "work", Some("  ")).unwrap(),
            None
        );
        assert_eq!(get_profile_from(&paths, "work").unwrap().meta.label, None);
        let json = std::fs::read_to_string(paths.profiles_dir().join("work/account.json")).unwrap();
        assert!(
            !json.contains("label"),
            "a cleared label is not written: {json}"
        );
    }

    #[test]
    fn label_rejects_long_or_control_text_and_unknown_profiles() {
        let (_tmp, paths, store) = setup();
        save_profile_to(&paths, "work", &creds("a"), None).unwrap();
        let long = "x".repeat(MAX_LABEL_CHARS + 1);
        assert!(set_label_from(&paths, &store, "work", Some(&long)).is_err());
        assert!(set_label_from(&paths, &store, "work", Some("a\nb")).is_err());
        assert!(set_label_from(&paths, &store, "missing", Some("x")).is_err());
        assert!(set_label_from(&paths, &store, "../work", Some("x")).is_err());
        assert_eq!(get_profile_from(&paths, "work").unwrap().meta.label, None);
    }

    #[test]
    fn account_meta_without_a_label_still_loads() {
        let meta: AccountMeta =
            serde_json::from_str(r#"{"alias":"a","saved_at":"2026-01-01T00:00:00Z"}"#).unwrap();
        assert_eq!(meta.label, None);
    }

    fn creds(token: &str) -> CredentialsFile {
        CredentialsFile {
            claude_ai_oauth: OauthCreds {
                access_token: token.to_string(),
                refresh_token: Some("rt".to_string()),
                expires_at: Some(1781087528419),
                scopes: vec![],
                subscription_type: Some("team".to_string()),
                rate_limit_tier: None,
                extra: serde_json::Map::new(),
            },
            extra: serde_json::Map::new(),
        }
    }

    fn account(email: &str, uuid: &str) -> serde_json::Value {
        serde_json::json!({"emailAddress": email, "accountUuid": uuid})
    }

    fn setup() -> (tempfile::TempDir, Paths, AuthStore) {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(tmp.path().to_path_buf());
        paths.ensure_dirs().unwrap();
        let store = AuthStore::file_only(paths.clone());
        (tmp, paths, store)
    }

    #[test]
    fn save_list_get_delete_round_trip() {
        let (_tmp, paths, _store) = setup();
        save_profile_to(&paths, "a@x", &creds("t1"), Some(account("a@x", "u1"))).unwrap();
        save_profile_to(&paths, "b@x", &creds("t2"), None).unwrap();

        let listed = list_profiles_from(&paths).unwrap();
        assert_eq!(
            listed
                .iter()
                .map(|p| p.meta.alias.as_str())
                .collect::<Vec<_>>(),
            vec!["a@x", "b@x"]
        );

        let p = get_profile_from(&paths, "a@x").unwrap();
        assert_eq!(p.meta.email(), Some("a@x"));
        assert_eq!(
            p.read_credentials().unwrap().claude_ai_oauth.access_token,
            "t1"
        );

        delete_profile_from(&paths, "a@x").unwrap();
        assert!(get_profile_from(&paths, "a@x").is_err());
        assert_eq!(list_profiles_from(&paths).unwrap().len(), 1);
    }

    #[test]
    fn alias_validation() {
        assert_eq!(validate_alias("  a@x ").unwrap(), "a@x");
        assert!(validate_alias("").is_err());
        assert!(validate_alias("a/b").is_err());
        assert!(validate_alias("..").is_err());
    }

    #[test]
    fn active_tracking() {
        let (_tmp, paths, _store) = setup();
        assert_eq!(get_active_from(&paths).unwrap(), None);
        set_active_from(&paths, "a@x").unwrap();
        assert_eq!(get_active_from(&paths).unwrap(), Some("a@x".to_string()));
        clear_active_from(&paths).unwrap();
        assert_eq!(get_active_from(&paths).unwrap(), None);
    }

    #[test]
    fn switch_writes_credentials_and_oauth_account() {
        let (_tmp, paths, store) = setup();
        save_profile_to(&paths, "a@x", &creds("t1"), Some(account("a@x", "u1"))).unwrap();

        let email = switch_to(&store, &paths, "a@x").unwrap();

        assert_eq!(email, "a@x");
        assert_eq!(
            store
                .read_credentials()
                .unwrap()
                .claude_ai_oauth
                .access_token,
            "t1"
        );
        let live = store.read_oauth_account().unwrap().unwrap();
        assert_eq!(live["accountUuid"], "u1");
        assert_eq!(get_active_from(&paths).unwrap(), Some("a@x".to_string()));
    }

    #[test]
    fn switch_captures_rotated_tokens_into_outgoing_profile() {
        let (_tmp, paths, store) = setup();
        save_profile_to(&paths, "a@x", &creds("t1"), Some(account("a@x", "u1"))).unwrap();
        save_profile_to(&paths, "b@x", &creds("t2"), Some(account("b@x", "u2"))).unwrap();
        switch_to(&store, &paths, "a@x").unwrap();

        // Simulate Claude Code rotating the live tokens while a@x was active.
        store.write_credentials(&creds("t1-rotated")).unwrap();

        switch_to(&store, &paths, "b@x").unwrap();

        let a = get_profile_from(&paths, "a@x").unwrap();
        assert_eq!(
            a.read_credentials().unwrap().claude_ai_oauth.access_token,
            "t1-rotated"
        );
        assert_eq!(
            store
                .read_credentials()
                .unwrap()
                .claude_ai_oauth
                .access_token,
            "t2"
        );
    }

    #[test]
    fn switching_to_an_unidentified_profile_does_not_adopt_the_previous_workspace() {
        let (_tmp, paths, store) = setup();
        let previous = serde_json::json!({"accountUuid":"member","organizationUuid":"work"});
        save_profile_to(&paths, "known", &creds("known"), Some(previous.clone())).unwrap();
        save_profile_to(&paths, "unknown", &creds("unknown"), None).unwrap();
        switch_to(&store, &paths, "known").unwrap();
        switch_to(&store, &paths, "unknown").unwrap();
        assert!(store.read_oauth_account().unwrap().is_none());
        // An older claudectl could have left this field behind on activation.
        store.write_oauth_account(&previous).unwrap();
        switch_to(&store, &paths, "known").unwrap();
        assert!(
            get_profile_from(&paths, "unknown")
                .unwrap()
                .meta
                .oauth_account
                .is_none()
        );
    }

    #[test]
    fn switching_preserves_known_workspace_when_live_settings_are_partial() {
        let (_tmp, paths, store) = setup();
        let known = serde_json::json!({"accountUuid":"member", "organizationUuid":"work"});
        save_profile_to(&paths, "known", &creds("before"), Some(known.clone())).unwrap();
        save_profile_to(&paths, "next", &creds("next"), None).unwrap();
        switch_to(&store, &paths, "known").unwrap();
        store.write_credentials(&creds("rotated")).unwrap();
        store.write_oauth_account(&serde_json::json!({})).unwrap();
        switch_to(&store, &paths, "next").unwrap();
        let saved = get_profile_from(&paths, "known").unwrap();
        assert!(saved.meta.oauth_account.as_ref() == Some(&known));
        assert!(
            saved
                .read_credentials()
                .unwrap()
                .claude_ai_oauth
                .access_token
                == "rotated"
        );
    }

    #[test]
    fn an_ambiguous_legacy_rotation_preserves_the_only_live_copy() {
        let (_tmp, paths, store) = setup();
        let mut live = account("member@example.org", "member");
        save_profile_to(&paths, "old", &creds("before"), Some(live.clone())).unwrap();
        save_profile_to(&paths, "next", &creds("next"), None).unwrap();
        switch_to(&store, &paths, "old").unwrap();
        live["organizationUuid"] = serde_json::json!("work");
        store.write_oauth_account(&live).unwrap();
        let mut rotated = creds("after");
        rotated.claude_ai_oauth.refresh_token = Some("rotated".into());
        store.write_credentials(&rotated).unwrap();
        assert!(switch_to(&store, &paths, "next").is_err());
        assert!(
            store
                .read_credentials()
                .unwrap()
                .claude_ai_oauth
                .access_token
                == "after"
        );
        assert_eq!(get_active_from(&paths).unwrap().as_deref(), Some("old"));
    }

    #[test]
    fn switching_never_captures_another_workspace_under_the_same_email() {
        for live_workspace in [Some("personal"), None] {
            let (_tmp, paths, store) = setup();
            let mut work = account("member@example.org", "member");
            work["organizationUuid"] = serde_json::json!("work");
            let mut personal = account("member@example.org", "member");
            personal["organizationUuid"] = serde_json::json!(live_workspace);
            let saved = save_profile_to(&paths, "work", &creds("original"), Some(work)).unwrap();
            save_profile_to(&paths, "next", &creds("next"), None).unwrap();
            switch_to(&store, &paths, "work").unwrap();

            let mut other_grant = creds("other");
            other_grant.claude_ai_oauth.refresh_token = Some("other-refresh".into());
            store.write_credentials(&other_grant).unwrap();
            store.write_oauth_account(&personal).unwrap();
            let switched = switch_to(&store, &paths, "next");
            assert_eq!(switched.is_ok(), live_workspace.is_some());

            assert!(
                saved
                    .read_credentials()
                    .unwrap()
                    .claude_ai_oauth
                    .access_token
                    == "original"
            );
        }
    }

    #[test]
    fn switch_skips_capture_when_live_identity_differs() {
        let (_tmp, paths, store) = setup();
        save_profile_to(&paths, "a@x", &creds("t1"), Some(account("a@x", "u1"))).unwrap();
        save_profile_to(&paths, "b@x", &creds("t2"), Some(account("b@x", "u2"))).unwrap();
        switch_to(&store, &paths, "a@x").unwrap();

        // User logged in manually over a@x with a different account.
        store.write_credentials(&creds("other-token")).unwrap();
        store
            .write_oauth_account(&account("other@x", "u-other"))
            .unwrap();

        switch_to(&store, &paths, "b@x").unwrap();

        // a@x's stored tokens must be untouched.
        let a = get_profile_from(&paths, "a@x").unwrap();
        assert_eq!(
            a.read_credentials().unwrap().claude_ai_oauth.access_token,
            "t1"
        );
    }

    #[test]
    #[cfg(unix)]
    fn switch_does_not_capture_outgoing_when_live_write_fails() {
        use std::os::unix::fs::PermissionsExt;

        let (_tmp, paths, store) = setup();
        save_profile_to(&paths, "a@x", &creds("t1"), Some(account("a@x", "u1"))).unwrap();
        save_profile_to(&paths, "b@x", &creds("t2"), Some(account("b@x", "u2"))).unwrap();
        switch_to(&store, &paths, "a@x").unwrap();

        // Simulate Claude Code rotating the live token, then make the live
        // auth directory unwritable so the switch fails at the final auth write.
        store.write_credentials(&creds("t1-rotated")).unwrap();
        let claude_dir = paths.home.join(".claude");
        let original_mode = std::fs::metadata(&claude_dir).unwrap().permissions().mode();
        std::fs::set_permissions(&claude_dir, std::fs::Permissions::from_mode(0o500)).unwrap();

        let result = switch_to(&store, &paths, "b@x");
        std::fs::set_permissions(
            &claude_dir,
            std::fs::Permissions::from_mode(original_mode & 0o777),
        )
        .unwrap();

        let err = result.unwrap_err().to_string();
        assert!(err.contains("failed to write"), "got: {err}");
        let a = get_profile_from(&paths, "a@x").unwrap();
        assert_eq!(
            a.read_credentials().unwrap().claude_ai_oauth.access_token,
            "t1"
        );
        assert_eq!(get_active_from(&paths).unwrap(), Some("a@x".to_string()));
    }

    #[test]
    #[cfg(unix)]
    fn switch_captures_outgoing_when_oauth_write_fails_after_live_write() {
        use std::os::unix::fs::PermissionsExt;

        let (_tmp, paths, store) = setup();
        save_profile_to(&paths, "a@x", &creds("t1"), Some(account("a@x", "u1"))).unwrap();
        save_profile_to(&paths, "b@x", &creds("t2"), Some(account("b@x", "u2"))).unwrap();
        switch_to(&store, &paths, "a@x").unwrap();

        store.write_credentials(&creds("t1-rotated")).unwrap();
        let original_mode = std::fs::metadata(&paths.home).unwrap().permissions().mode();
        std::fs::set_permissions(&paths.home, std::fs::Permissions::from_mode(0o500)).unwrap();

        let result = switch_to(&store, &paths, "b@x");
        std::fs::set_permissions(
            &paths.home,
            std::fs::Permissions::from_mode(original_mode & 0o777),
        )
        .unwrap();

        let err = result.unwrap_err().to_string();
        assert!(err.contains("failed to write"), "got: {err}");
        let a = get_profile_from(&paths, "a@x").unwrap();
        assert_eq!(
            a.read_credentials().unwrap().claude_ai_oauth.access_token,
            "t1-rotated"
        );
        assert_eq!(get_active_from(&paths).unwrap(), Some("a@x".to_string()));
    }

    #[test]
    #[cfg(unix)]
    fn retrying_an_unidentified_switch_preserves_the_outgoing_grant() {
        use std::os::unix::fs::PermissionsExt;
        let (_tmp, paths, store) = setup();
        let known = serde_json::json!({"accountUuid":"member","organizationUuid":"work"});
        save_profile_to(&paths, "work", &creds("work"), Some(known)).unwrap();
        save_profile_to(&paths, "personal", &creds("personal"), None).unwrap();
        switch_to(&store, &paths, "work").unwrap();
        store.write_credentials(&creds("rotated")).unwrap();
        let permissions = std::fs::metadata(&paths.home).unwrap().permissions();
        std::fs::set_permissions(&paths.home, std::fs::Permissions::from_mode(0o500)).unwrap();
        let failed = switch_to(&store, &paths, "personal");
        std::fs::set_permissions(&paths.home, permissions).unwrap();
        assert!(failed.is_err());
        switch_to(&store, &paths, "personal").unwrap();
        let work = get_profile_from(&paths, "work")
            .unwrap()
            .read_credentials()
            .unwrap();
        assert!(work.claude_ai_oauth.access_token == "rotated");
    }

    #[test]
    fn switch_fails_before_live_write_when_oauth_account_is_unreadable() {
        let (_tmp, paths, store) = setup();
        save_profile_to(&paths, "a@x", &creds("t1"), Some(account("a@x", "u1"))).unwrap();
        save_profile_to(&paths, "b@x", &creds("t2"), Some(account("b@x", "u2"))).unwrap();
        switch_to(&store, &paths, "a@x").unwrap();

        store.write_credentials(&creds("t1-rotated")).unwrap();
        std::fs::write(paths.claude_json(), "{not json").unwrap();

        let err = switch_to(&store, &paths, "b@x").unwrap_err().to_string();

        assert!(err.contains("failed to parse"), "got: {err}");
        assert_eq!(
            store
                .read_credentials()
                .unwrap()
                .claude_ai_oauth
                .access_token,
            "t1-rotated"
        );
        assert_eq!(get_active_from(&paths).unwrap(), Some("a@x".to_string()));
    }

    #[test]
    fn switch_fails_before_live_write_when_target_oauth_write_would_fail_without_active_profile() {
        let (_tmp, paths, store) = setup();
        save_profile_to(&paths, "b@x", &creds("t2"), Some(account("b@x", "u2"))).unwrap();
        store.write_credentials(&creds("live-old")).unwrap();
        std::fs::write(paths.claude_json(), "{not json").unwrap();

        let err = switch_to(&store, &paths, "b@x").unwrap_err().to_string();

        assert!(err.contains("failed to parse"), "got: {err}");
        assert_eq!(
            store
                .read_credentials()
                .unwrap()
                .claude_ai_oauth
                .access_token,
            "live-old"
        );
        assert_eq!(get_active_from(&paths).unwrap(), None);
    }

    #[test]
    fn switch_fails_before_live_write_when_claude_json_is_not_an_object() {
        let (_tmp, paths, store) = setup();
        save_profile_to(&paths, "b@x", &creds("t2"), Some(account("b@x", "u2"))).unwrap();
        store.write_credentials(&creds("live-old")).unwrap();
        std::fs::write(paths.claude_json(), "[]").unwrap();

        let err = switch_to(&store, &paths, "b@x").unwrap_err().to_string();

        assert!(err.contains("not a JSON object"), "got: {err}");
        assert_eq!(
            store
                .read_credentials()
                .unwrap()
                .claude_ai_oauth
                .access_token,
            "live-old"
        );
        assert_eq!(get_active_from(&paths).unwrap(), None);
    }

    #[test]
    fn switch_to_identityless_profile_allows_unreadable_oauth_account_file() {
        let (_tmp, paths, store) = setup();
        save_profile_to(&paths, "a@x", &creds("t1"), Some(account("a@x", "u1"))).unwrap();
        save_profile_to(&paths, "b@x", &creds("t2"), None).unwrap();
        switch_to(&store, &paths, "a@x").unwrap();

        store.write_credentials(&creds("t1-rotated")).unwrap();
        std::fs::write(paths.claude_json(), "{not json").unwrap();

        let switched = switch_to(&store, &paths, "b@x").unwrap();

        assert_eq!(switched, "unknown");
        assert_eq!(
            store
                .read_credentials()
                .unwrap()
                .claude_ai_oauth
                .access_token,
            "t2"
        );
        assert_eq!(get_active_from(&paths).unwrap(), Some("b@x".to_string()));
        assert_eq!(
            std::fs::read_to_string(paths.claude_json()).unwrap(),
            "{not json"
        );
    }

    #[test]
    fn switch_fails_before_writing_when_target_missing() {
        let (_tmp, paths, store) = setup();
        save_profile_to(&paths, "a@x", &creds("t1"), Some(account("a@x", "u1"))).unwrap();
        switch_to(&store, &paths, "a@x").unwrap();

        assert!(switch_to(&store, &paths, "nope").is_err());
        // Live auth unchanged.
        assert_eq!(
            store
                .read_credentials()
                .unwrap()
                .claude_ai_oauth
                .access_token,
            "t1"
        );
        assert_eq!(get_active_from(&paths).unwrap(), Some("a@x".to_string()));
    }

    #[test]
    fn a_rotated_grant_reaches_its_origin_even_when_profiles_cannot_be_listed() {
        let (_tmp, paths, _store) = setup();
        let origin = save_profile_to(&paths, "a@x", &creds("t-a"), None).unwrap();
        // A damaged profile makes the listing fail.
        let broken = paths.profiles_dir().join("broken");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join("account.json"), "not json").unwrap();
        let mut rotated = creds("rotated");
        rotated.claude_ai_oauth.refresh_token = Some("rt-2".into());
        let key = crate::usage_cache::UsageCache::key("rt");
        assert!(persist_rotated_grant(&paths, None, &origin, &rotated, &key).is_err());
        let saved = origin.read_credentials().unwrap();
        assert_eq!(saved.claude_ai_oauth.refresh_token.as_deref(), Some("rt-2"));
    }

    #[cfg(unix)]
    #[test]
    fn a_rotated_grant_that_cannot_be_saved_to_its_origin_still_reaches_matching_siblings() {
        use std::os::unix::fs::PermissionsExt;
        let (_tmp, paths, _store) = setup();
        let origin = save_profile_to(&paths, "a@x", &creds("t-a"), None).unwrap();
        save_profile_to(&paths, "b@x", &creds("t-b"), None).unwrap();
        let key = crate::usage_cache::UsageCache::key("rt");
        let mut rotated = creds("rotated");
        rotated.claude_ai_oauth.refresh_token = Some("rt-2".into());
        let file = origin.credentials_path();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o400)).unwrap();
        std::fs::set_permissions(&origin.dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let result = persist_rotated_grant(&paths, None, &origin, &rotated, &key);
        std::fs::set_permissions(&origin.dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        // The rotated refresh token survives in the matching sibling; the error names the origin.
        assert!(result.unwrap_err().to_string().contains("a@x"));
        let sibling = get_profile_from(&paths, "b@x")
            .unwrap()
            .read_credentials()
            .unwrap();
        assert_eq!(sibling.claude_ai_oauth.access_token, "rotated");
        assert_eq!(
            sibling.claude_ai_oauth.refresh_token.as_deref(),
            Some("rt-2")
        );
    }
}
