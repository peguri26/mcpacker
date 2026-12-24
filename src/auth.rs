use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::core::config::Config;
use crate::core::paths;

// Microsoft Entra registration gives a public application its own client ID.
// Minecraft Services additionally requires app authorization. No third-party Title
// identity, client secret, or unverified authentication fallback is bundled here.
const ONLINE_AUTH_PENDING: &str = "online Minecraft authentication is unavailable until mcv has an approved Microsoft application and Minecraft Services access";
const OFFLINE_AUTH_PENDING: &str = "offline Minecraft launch is unavailable until mcv has an approved Microsoft application and verified Minecraft Services access; local account data alone cannot verify ownership";

#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Account {
    pub username: String,
    pub uuid: String,
    pub access_token: String,
    pub refresh_token: String,
    /// Application which issued the Microsoft refresh token. Older accounts have no
    /// such provenance; they must not be silently migrated to a new application's credentials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub microsoft_client_id: Option<String>,
    /// Reserved local metadata for a future authorized entitlement flow. This
    /// user-editable timestamp is not proof of entitlement and cannot authorize
    /// launch in this build. Preserve existing values without trusting them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entitlement_verified_at: Option<i64>,
    pub expires_at: i64,
    pub last_used: i64,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Auth {
    #[serde(default)]
    pub accounts: BTreeMap<String, Account>,
    #[serde(default)]
    pub active: Option<String>,
}

// ---------- 存取 ----------

pub fn load_auth() -> Result<Auth> {
    load_auth_at(&paths::auth_file())
}

fn load_auth_at(path: &Path) -> Result<Auth> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.file_type().is_file() => {
            bail!("auth.json is not a regular file; it has been left untouched")
        }
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Auth::default()),
        Err(_) => bail!("failed to access auth.json; it has been left untouched"),
    }
    let text = fs::read_to_string(path)
        .map_err(|_| anyhow::anyhow!("failed to read auth.json; it has been left untouched"))?;
    serde_json::from_str(&text).map_err(|_| {
        // Serde's diagnostics can contain field values. Never show token-bearing input.
        anyhow::anyhow!("auth.json is invalid; it has been left untouched. Repair or move the file before continuing.")
    })
}

pub fn save_auth(auth: &Auth) -> Result<()> {
    save_auth_at(&paths::auth_file(), auth)
}

fn save_auth_at(path: &Path, auth: &Auth) -> Result<()> {
    // Refuse to overwrite any unreadable account data, even when called independently.
    load_auth_at(path)?;
    let parent = path.parent().context("auth.json has no parent directory")?;
    fs::create_dir_all(parent)?;
    let text = serde_json::to_vec_pretty(auth).context("failed to serialize account data")?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent).context("failed to stage auth.json")?;
    // The temp file must be private *before* any account tokens are written to it.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .context("failed to protect account data")?;
    }
    tmp.write_all(&text).context("failed to write auth.json")?;
    tmp.as_file()
        .sync_all()
        .context("failed to sync auth.json")?;
    tmp.persist(path)
        .map_err(|_| anyhow::anyhow!("failed to replace auth.json"))?;
    Ok(())
}

/// Remove selected local credentials. This does not contact Microsoft or revoke upstream sessions.
pub fn remove_accounts(auth: &mut Auth, all: bool, name: Option<&str>) -> Result<()> {
    match (all, name) {
        (true, _) => {
            auth.accounts.clear();
            auth.active = None;
        }
        (false, Some(name)) => {
            if auth.accounts.remove(name).is_none() {
                bail!("account '{name}' not found");
            }
            if auth.active.as_deref() == Some(name) {
                auth.active = auth
                    .accounts
                    .iter()
                    .max_by_key(|(_, acc)| acc.last_used)
                    .map(|(name, _)| name.clone());
            }
        }
        (false, None) => bail!("usage: mcv logout <username> or mcv logout --all"),
    }
    Ok(())
}

/// Pick account: specified name -> active -> most recently used
pub fn pick_account<'a>(auth: &'a Auth, name: Option<&str>) -> Result<&'a Account> {
    if let Some(n) = name {
        return auth
            .accounts
            .get(n)
            .with_context(|| format!("account '{n}' not found (run 'mcv accounts' to view)"));
    }
    if let Some(active) = &auth.active
        && let Some(acc) = auth.accounts.get(active)
    {
        return Ok(acc);
    }
    let newest = auth
        .accounts
        .values()
        .max_by_key(|a| a.last_used)
        .context("no account logged in; an approved application and a verified Minecraft account are required")?;
    Ok(newest)
}

/// Obtain the configured application ID without ever falling back to another publisher's app.
fn require_application(cfg: &Config) -> Result<String> {
    cfg.effective_microsoft_client_id()?.context(
        "configure your own approved Microsoft application with 'mcv config set microsoft-client-id <UUID>' or MCV_MICROSOFT_CLIENT_ID",
    )
}

fn check_account_application(acc: &Account, client_id: Option<&str>) -> Result<()> {
    let origin = acc.microsoft_client_id.as_deref().context(
        "account was saved by an older launcher identity; re-login with an approved Microsoft application",
    )?;
    let origin = crate::core::config::parse_microsoft_client_id(origin)
        .ok()
        .flatten()
        .context("account has an invalid application identity; re-login required")?;
    let client_id = client_id.context(
        "no Microsoft application configured; configure your own approved application and re-login",
    )?;
    if origin != client_id {
        bail!("account belongs to a different Microsoft application; re-login required");
    }
    Ok(())
}

/// Check local record shape and application consistency for diagnostics only.
/// A record satisfying these checks is still not proof of Minecraft entitlement.
fn check_account_metadata(acc: &Account, client_id: Option<&str>) -> Result<()> {
    check_account_application(acc, client_id)?;
    if !acc
        .entitlement_verified_at
        .is_some_and(|time| time > 0 && time <= now_secs())
    {
        bail!(
            "account has no recorded Minecraft entitlement verification; re-login after application approval"
        );
    }
    let profile_is_valid = uuid::Uuid::parse_str(&acc.uuid).is_ok_and(|id| !id.is_nil())
        && !acc.username.is_empty()
        && acc.username.len() <= 16
        && acc
            .username
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if !profile_is_valid {
        bail!("stored Minecraft profile is invalid; re-login required");
    }
    Ok(())
}

/// No approved entitlement flow exists in this build. Even a well-formed local
/// account record, matching GUID and recorded timestamp can be fabricated; they
/// may be listed or removed, but cannot authorize an offline game launch.
pub fn offline_account<'a>(_auth: &'a Auth, _name: Option<&str>) -> Result<&'a Account> {
    bail!(OFFLINE_AUTH_PENDING)
}

/// The Microsoft device-code protocol alone does not authorize this launcher
/// for Minecraft. Fail before opening a browser, requesting a token, or
/// writing accounts until approved Minecraft access is available.
pub async fn login() -> Result<String> {
    let cfg = Config::load()?;
    require_application(&cfg)?;
    bail!(ONLINE_AUTH_PENDING)
}

/// Online launch is also gated pending authorization. An apparently unexpired
/// access token is not proof of current entitlement or application provenance.
/// Do not refresh anything until the issuing application is approved; even then,
/// only tokens belonging to that application may be refreshed.
pub async fn valid_account(auth: &mut Auth, name: Option<&str>) -> Result<Account> {
    let acc = pick_account(auth, name)?;
    let cfg = Config::load()?;
    let client_id = cfg.effective_microsoft_client_id()?;
    check_account_metadata(acc, client_id.as_deref())?;
    bail!(ONLINE_AUTH_PENDING)
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const APPLICATION: &str = "12345678-1234-4234-8234-123456789abc";
    const OTHER_APPLICATION: &str = "12345678-1234-4234-8234-123456789abd";
    const DUMMY_ACCESS: &str = "dummy-fixture-access";
    const DUMMY_REFRESH: &str = "dummy-fixture-refresh";

    fn account(name: &str, last_used: i64) -> Account {
        Account {
            username: name.to_owned(),
            uuid: "12345678123442348234123456789abc".to_owned(),
            access_token: DUMMY_ACCESS.to_owned(),
            refresh_token: DUMMY_REFRESH.to_owned(),
            microsoft_client_id: Some(APPLICATION.to_owned()),
            entitlement_verified_at: Some(1),
            expires_at: 1, // Synthetic fixture only; no ownership is inferred.
            last_used,
        }
    }

    fn two_accounts() -> Auth {
        Auth {
            accounts: BTreeMap::from([
                ("Older".to_owned(), account("Older", 1)),
                ("Newer".to_owned(), account("Newer", 2)),
            ]),
            active: Some("Older".to_owned()),
        }
    }

    fn error_text<T>(result: Result<T>) -> String {
        result.err().expect("expected a refusal").to_string()
    }

    #[test]
    fn legacy_credentials_are_loaded_without_claiming_application_or_entitlement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let legacy = serde_json::json!({
            "accounts": {
                "Legacy": {
                    "username": "Legacy",
                    "uuid": "12345678123442348234123456789abc",
                    "access_token": DUMMY_ACCESS,
                    "refresh_token": DUMMY_REFRESH,
                    "expires_at": 10,
                    "last_used": 1
                }
            },
            "active": "Legacy"
        })
        .to_string();
        fs::write(&path, &legacy).unwrap();

        let auth = load_auth_at(&path).unwrap();
        let saved = &auth.accounts["Legacy"];
        assert_eq!(saved.access_token, DUMMY_ACCESS);
        assert_eq!(saved.refresh_token, DUMMY_REFRESH);
        assert!(saved.microsoft_client_id.is_none());
        assert!(saved.entitlement_verified_at.is_none());
        assert!(
            error_text(offline_account(&auth, None))
                .contains("offline Minecraft launch is unavailable")
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), legacy);
    }

    #[test]
    fn malformed_credentials_are_never_overwritten_or_exposed_in_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        // Serde normally reports invalid field values in its diagnostics.
        let malformed = format!(r#"{{"accounts":"{DUMMY_REFRESH}"}}"#);
        fs::write(&path, &malformed).unwrap();
        let load_error = error_text(load_auth_at(&path));
        assert!(load_error.contains("left untouched"));
        assert!(!load_error.contains(DUMMY_REFRESH));
        let save_error = error_text(save_auth_at(&path, &two_accounts()));
        assert!(!save_error.contains(DUMMY_REFRESH));
        assert_eq!(fs::read_to_string(&path).unwrap(), malformed);
    }

    #[test]
    fn missing_file_is_empty_but_read_failure_is_not() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            load_auth_at(&dir.path().join("missing.json"))
                .unwrap()
                .accounts
                .is_empty()
        );
        assert!(load_auth_at(dir.path()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn symbolic_link_account_file_is_never_replaced() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("external.json");
        let path = dir.path().join("auth.json");
        fs::write(&target, "{}").unwrap();
        symlink(&target, &path).unwrap();
        assert!(load_auth_at(&path).is_err());
        assert!(save_auth_at(&path, &two_accounts()).is_err());
        assert!(fs::symlink_metadata(path).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(target).unwrap(), "{}");
    }

    #[test]
    fn persistence_is_private_atomic_and_keeps_origin_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".mcv").join("auth.json");
        save_auth_at(&path, &two_accounts()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        // A fixed-name temp file from an interrupted older client is not used or overwritten.
        let stale = path.with_extension("json.tmp");
        fs::write(&stale, "sentinel").unwrap();
        let mut auth = load_auth_at(&path).unwrap();
        assert_eq!(
            auth.accounts["Older"].microsoft_client_id.as_deref(),
            Some(APPLICATION)
        );
        assert_eq!(auth.accounts["Older"].entitlement_verified_at, Some(1));
        remove_accounts(&mut auth, false, Some("Older")).unwrap();
        save_auth_at(&path, &auth).unwrap();
        let restored = load_auth_at(&path).unwrap();
        assert_eq!(restored.active.as_deref(), Some("Newer"));
        assert_eq!(restored.accounts.len(), 1);
        assert_eq!(restored.accounts["Newer"].refresh_token, DUMMY_REFRESH);
        assert_eq!(fs::read_to_string(stale).unwrap(), "sentinel");
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 2);
    }

    #[test]
    fn selection_and_local_logout_keep_a_coherent_active_account() {
        let mut auth = two_accounts();
        assert_eq!(pick_account(&auth, None).unwrap().username, "Older");
        assert_eq!(
            pick_account(&auth, Some("Newer")).unwrap().username,
            "Newer"
        );
        assert!(pick_account(&auth, Some("Unknown")).is_err());
        assert!(remove_accounts(&mut auth, false, None).is_err());
        assert!(remove_accounts(&mut auth, false, Some("Unknown")).is_err());
        assert_eq!(auth.accounts.len(), 2);
        auth.active = None;
        assert_eq!(pick_account(&auth, None).unwrap().username, "Newer");
        auth.active = Some("Older".to_owned());
        remove_accounts(&mut auth, false, Some("Older")).unwrap();
        assert_eq!(auth.active.as_deref(), Some("Newer"));
        remove_accounts(&mut auth, true, None).unwrap();
        assert!(auth.accounts.is_empty());
        assert!(auth.active.is_none());
    }

    #[test]
    fn locally_fabricated_entitlement_record_cannot_authorize_offline_launch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        save_auth_at(&path, &two_accounts()).unwrap();
        let original = fs::read(&path).unwrap();
        let auth = load_auth_at(&path).unwrap();

        // The fake record is intentionally well-formed, matches the application
        // and has a past entitlement timestamp. These are metadata, not proof.
        for account in auth.accounts.values() {
            assert!(check_account_metadata(account, Some(APPLICATION)).is_ok());
        }
        for name in [None, Some("Older"), Some("Newer"), Some("Arbitrary")] {
            let error = error_text(offline_account(&auth, name));
            assert!(
                error.contains("offline Minecraft launch is unavailable"),
                "{error}"
            );
            assert!(!error.contains(DUMMY_ACCESS));
            assert!(!error.contains(DUMMY_REFRESH));
        }
        assert_eq!(fs::read(&path).unwrap(), original);
    }

    #[test]
    fn metadata_diagnostics_reject_wrong_application_missing_marker_and_invalid_profile() {
        let mut acc = account("Older", 1);
        assert!(check_account_metadata(&acc, Some(APPLICATION)).is_ok());
        assert!(
            error_text(check_account_metadata(&acc, None)).contains("no Microsoft application")
        );
        assert!(
            error_text(check_account_metadata(&acc, Some(OTHER_APPLICATION)))
                .contains("different Microsoft application")
        );
        acc.entitlement_verified_at = None;
        assert!(
            error_text(check_account_metadata(&acc, Some(APPLICATION)))
                .contains("no recorded Minecraft entitlement")
        );
        acc.entitlement_verified_at = Some(now_secs() + 600);
        assert!(check_account_metadata(&acc, Some(APPLICATION)).is_err());
        acc.entitlement_verified_at = Some(1);
        acc.uuid = "not-a-profile".to_owned();
        assert!(check_account_metadata(&acc, Some(APPLICATION)).is_err());
    }
}
