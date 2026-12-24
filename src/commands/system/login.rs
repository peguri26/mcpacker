use anyhow::Result;

use crate::auth;

pub async fn login() -> Result<()> {
    let name = auth::login().await?;
    crate::util::info(format!("successfully logged in: {name}"));
    Ok(())
}

pub async fn logout(all: bool, name: Option<&str>) -> Result<()> {
    let mut auth = auth::load_auth()?;
    auth::remove_accounts(&mut auth, all, name)?;
    auth::save_auth(&auth)?;
    if all {
        crate::util::info("logged out from all accounts locally");
    } else if let Some(name) = name {
        crate::util::info(format!("logged out from: {name}"));
    }
    Ok(())
}

pub async fn accounts(json: bool) -> Result<()> {
    let auth = auth::load_auth()?;
    if json {
        let v: Vec<serde_json::Value> = auth
            .accounts
            .iter()
            .map(|(name, acc)| {
                serde_json::json!({
                    "name": name,
                    "username": acc.username,
                    "uuid": acc.uuid,
                    "expires_at": acc.expires_at,
                    "last_used": acc.last_used,
                    "microsoft_client_id": acc.microsoft_client_id.as_deref()
                        .and_then(|id| crate::core::config::parse_microsoft_client_id(id).ok().flatten()),
                    "entitlement_verified_at": acc.entitlement_verified_at,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    if auth.accounts.is_empty() {
        crate::util::info(
            "no accounts logged in; an approved Microsoft application and a verified Minecraft account are required",
        );
        return Ok(());
    }
    for (name, acc) in &auth.accounts {
        let active = if auth.active.as_deref() == Some(name) {
            " (active)"
        } else {
            ""
        };
        let origin = if acc.microsoft_client_id.is_none() || acc.entitlement_verified_at.is_none() {
            ", legacy: re-login required"
        } else {
            ""
        };
        println!("{name} [{}{}{}]", acc.username, active, origin);
    }
    Ok(())
}
