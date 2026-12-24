use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::core::config::Config;
use crate::core::paths;
use crate::net::download::Downloader;

/// Xbox Title ID（Minecraft Java 官方客户端，MinecraftAuth 库同款）。
/// 注意：这是 Xbox LIVE Title 认证体系（login.live.com），不是 Azure AD 应用。
const CLIENT_ID: &str = "00000000402b5328";
const SCOPE: &str = "service::user.auth.xboxlive.com::MBI_SSL";
const DEVICE_CODE_URL: &str = "https://login.live.com/oauth20_connect.srf";
const TOKEN_URL: &str = "https://login.live.com/oauth20_token.srf";
const XBL_URL: &str = "https://user.auth.xboxlive.com/user/authenticate";
const XSTS_URL: &str = "https://xsts.auth.xboxlive.com/xsts/authorize";
const MC_LOGIN_URL: &str = "https://api.minecraftservices.com/authentication/login_with_xbox";
const MC_PROFILE_URL: &str = "https://api.minecraftservices.com/minecraft/profile";

#[derive(Serialize, Deserialize, Clone)]
pub struct Account {
    pub username: String,
    pub uuid: String,
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: i64,
    pub last_used: i64,
}

#[derive(Serialize, Deserialize, Default)]
pub struct Auth {
    #[serde(default)]
    pub accounts: BTreeMap<String, Account>,
    #[serde(default)]
    pub active: Option<String>,
}

#[derive(Deserialize)]
struct DeviceCodeResp {
    device_code: String,
    user_code: String,
    verification_uri: String,
    expires_in: i64,
    interval: i64,
    #[serde(default)]
    message: Option<String>,
}

#[derive(Deserialize)]
struct TokenResp {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
}

#[derive(Deserialize)]
struct XblResp {
    #[serde(rename = "Token")]
    token: String,
    #[serde(rename = "DisplayClaims")]
    display_claims: XblClaims,
}

#[derive(Deserialize)]
struct XblClaims {
    xui: Vec<XblXui>,
}

#[derive(Deserialize)]
struct XblXui {
    uhs: String,
}

#[derive(Deserialize)]
struct McTokenResp {
    access_token: String,
    expires_in: i64,
}

#[derive(Deserialize)]
struct ProfileResp {
    id: String,
    name: String,
}

// ---------- 存取 ----------

pub fn load_auth() -> Auth {
    let path = paths::auth_file();
    match std::fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str(&text) {
            Ok(auth) => auth,
            Err(e) => {
                // Do not masquerade as "no accounts": the next save would overwrite every
                // token in a file we failed to understand.
                crate::util::warn(format!(
                    "{} is unreadable ({e}); leaving it untouched. Run 'mcv logout --all' to reset it.",
                    path.display()
                ));
                Auth::default()
            }
        },
        Err(_) => Auth::default(),
    }
}

pub fn save_auth(auth: &Auth) -> Result<()> {
    let path = paths::auth_file();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let text = serde_json::to_string_pretty(auth)?;
    // Atomic: a crash mid-write must not truncate the file we depend on for every account
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text).context("failed to write auth.json")?;
    std::fs::rename(&tmp, &path).context("failed to replace auth.json")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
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
        .context("no account logged in. Run 'mcv login' first or use '--offline'")?;
    Ok(newest)
}

// ---------- Login Flow ----------

pub async fn login() -> Result<String> {
    let cfg = Config::load()?;
    let dl = Downloader::new(&cfg);

    // 1. device code (Title auth: login.live.com + response_type=device_code)
    let resp: DeviceCodeResp = dl
        .client
        .post(DEVICE_CODE_URL)
        .form(&[
            ("client_id", CLIENT_ID),
            ("scope", SCOPE),
            ("response_type", "device_code"),
        ])
        .send()
        .await
        .context("failed to request device code")?
        .error_for_status()?
        .json()
        .await?;
    if let Some(msg) = &resp.message {
        crate::util::info(msg);
    }
    crate::util::info(format!("open browser: {}", resp.verification_uri));
    crate::util::info(format!("enter code: {}", resp.user_code));

    // 2. Poll Microsoft token
    let token = poll_token(&dl, &resp).await?;
    let refresh_token = token
        .refresh_token
        .context("Microsoft did not return refresh_token")?;

    // 3. XBL -> XSTS -> Minecraft token -> profile
    let (xbl_token, _uhs1) = xbl_authenticate(&dl, &token.access_token).await?;
    let (xsts_token, uhs) = xsts_authorize(&dl, &xbl_token).await?;
    let mc = mc_login(&dl, &uhs, &xsts_token).await?;
    let profile = mc_profile(&dl, &mc.access_token).await?;

    // 4. Save
    let mut auth = load_auth();
    let name = profile.name.clone();
    auth.accounts.insert(
        name.clone(),
        Account {
            username: profile.name,
            uuid: profile.id,
            access_token: mc.access_token,
            refresh_token,
            expires_at: SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0)
                + mc.expires_in,
            last_used: now_secs(),
        },
    );
    auth.active = Some(name.clone());
    save_auth(&auth)?;
    Ok(name)
}

async fn poll_token(dl: &Downloader, device: &DeviceCodeResp) -> Result<TokenResp> {
    let deadline = SystemTime::now() + Duration::from_secs(device.expires_in.max(0) as u64);
    loop {
        let wait = Duration::from_secs(device.interval.max(5) as u64);
        tokio::time::sleep(wait).await;
        let resp = dl
            .client
            .post(TOKEN_URL)
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("client_id", CLIENT_ID),
                ("device_code", &device.device_code),
            ])
            .send()
            .await?;
        let status = resp.status();
        let text = resp.text().await?;
        if status.is_success() {
            return Ok(serde_json::from_str(&text)?);
        }
        if text.contains("authorization_pending") {
            if SystemTime::now() > deadline {
                bail!("authorization timed out, please try again");
            }
            continue;
        }
        bail!("failed to acquire token: {text}");
    }
}

async fn xbl_authenticate(dl: &Downloader, ms_token: &str) -> Result<(String, String)> {
    let body = serde_json::json!({
        "Properties": {
            "AuthMethod": "RPS",
            "SiteName": "user.auth.xboxlive.com",
            "RpsTicket": format!("t={ms_token}"),
        },
        "RelyingParty": "http://auth.xboxlive.com",
        "TokenType": "JWT",
    });
    let resp: XblResp = dl
        .client
        .post(XBL_URL)
        .header("x-xbl-contract-version", "1")
        .json(&body)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let uhs = resp
        .display_claims
        .xui
        .first()
        .context("XBL response missing uhs claim")?
        .uhs
        .clone();
    Ok((resp.token, uhs))
}

async fn xsts_authorize(dl: &Downloader, xbl_token: &str) -> Result<(String, String)> {
    let body = serde_json::json!({
        "Properties": {
            "SandboxId": "RETAIL",
            "UserTokens": [xbl_token],
        },
        "RelyingParty": "rp://api.minecraftservices.com/",
        "TokenType": "JWT",
    });
    let resp = dl
        .client
        .post(XSTS_URL)
        .header("x-xbl-contract-version", "1")
        .json(&body)
        .send()
        .await?;
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        if text.contains("2148916233") {
            bail!("account is under age (requires parental consent) and cannot log in");
        }
        bail!("XSTS authorization failed: {text}");
    }
    let resp: XblResp = serde_json::from_str(&text)?;
    let uhs = resp
        .display_claims
        .xui
        .first()
        .context("XSTS response missing uhs claim")?
        .uhs
        .clone();
    Ok((resp.token, uhs))
}

async fn mc_login(dl: &Downloader, uhs: &str, xsts_token: &str) -> Result<McTokenResp> {
    let body = serde_json::json!({
        "identityToken": format!("XBL3.0 x={uhs};{xsts_token}"),
    });
    let resp: McTokenResp = dl
        .client
        .post(MC_LOGIN_URL)
        .json(&body)
        .send()
        .await?
        .error_for_status()
        .context("Minecraft authentication failed (account might not own Minecraft Java Edition)")?
        .json()
        .await?;
    Ok(resp)
}

async fn mc_profile(dl: &Downloader, mc_token: &str) -> Result<ProfileResp> {
    let resp = dl
        .client
        .get(MC_PROFILE_URL)
        .bearer_auth(mc_token)
        .send()
        .await?;
    let status = resp.status();
    let text = resp.text().await?;
    if status == 404 {
        bail!("this account does not own Minecraft Java Edition (profile not found)");
    }
    if !status.is_success() {
        bail!("failed to fetch profile: {text}");
    }
    Ok(serde_json::from_str(&text)?)
}

// ---------- Refresh ----------

/// Refresh access token using refresh_token
pub async fn refresh(acc: &Account) -> Result<Account> {
    let cfg = Config::load()?;
    let dl = Downloader::new(&cfg);

    let resp = dl
        .client
        .post(TOKEN_URL)
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", CLIENT_ID),
            ("refresh_token", &acc.refresh_token),
            ("scope", SCOPE),
        ])
        .send()
        .await?
        .error_for_status()?
        .json::<TokenResp>()
        .await?;
    let refresh_token = resp
        .refresh_token
        .unwrap_or_else(|| acc.refresh_token.clone());

    let (xbl_token, _) = xbl_authenticate(&dl, &resp.access_token).await?;
    let (xsts_token, uhs) = xsts_authorize(&dl, &xbl_token).await?;
    let mc = mc_login(&dl, &uhs, &xsts_token).await?;
    let profile = mc_profile(&dl, &mc.access_token).await?;

    Ok(Account {
        username: profile.name,
        uuid: profile.id,
        access_token: mc.access_token,
        refresh_token,
        expires_at: now_secs() + mc.expires_in,
        last_used: now_secs(),
    })
}

/// Retrieve valid account, automatically refreshing token if expired
pub async fn valid_account(auth: &mut Auth, name: Option<&str>) -> Result<Account> {
    let acc = pick_account(auth, name)?.clone();
    let expired = acc.expires_at > 0 && acc.expires_at <= now_secs();
    if !expired {
        return Ok(acc);
    }
    crate::util::info(format!(
        "account token for '{}' expired, refreshing...",
        acc.username
    ));
    let new = refresh(&acc).await?;
    let uname = new.username.clone();
    auth.accounts.insert(uname.clone(), new);
    auth.active = Some(uname.clone());
    save_auth(auth)?;
    Ok(auth.accounts[&uname].clone())
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
