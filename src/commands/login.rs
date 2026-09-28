use anyhow::Result;

use crate::auth;

pub async fn login() -> Result<()> {
    let name = auth::login().await?;
    crate::util::info(format!("successfully logged in: {name}"));
    Ok(())
}

pub async fn logout(all: bool, name: Option<&str>) -> Result<()> {
    let mut auth = auth::load_auth();
    match (all, name) {
        (true, _) => {
            auth.accounts.clear();
            auth.active = None;
            crate::util::info("logged out from all accounts");
        }
        (false, Some(n)) => {
            if auth.accounts.remove(n).is_none() {
                anyhow::bail!("account '{n}' not found");
            }
            if auth.active.as_deref() == Some(n) {
                auth.active = None;
            }
            crate::util::info(format!("logged out from: {n}"));
        }
        (false, None) => {
            anyhow::bail!("usage: mcv logout <username> or mcv logout --all");
        }
    }
    auth::save_auth(&auth)?;
    Ok(())
}

pub async fn accounts(json: bool) -> Result<()> {
    let auth = auth::load_auth();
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
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    if auth.accounts.is_empty() {
        crate::util::info("no accounts logged in (run 'mcv login' or use 'mcv run --offline')");
        return Ok(());
    }
    for (name, acc) in &auth.accounts {
        let active = if auth.active.as_deref() == Some(name) {
            " (active)"
        } else {
            ""
        };
        println!("{name} [{}{}]", acc.username, active);
    }
    Ok(())
}
