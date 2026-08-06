use anyhow::Result;

use crate::auth;

pub async fn login() -> Result<()> {
    let name = auth::login().await?;
    println!("登录成功: {name}");
    Ok(())
}

pub async fn logout(all: bool, name: Option<&str>) -> Result<()> {
    let mut auth = auth::load_auth();
    match (all, name) {
        (true, _) => {
            auth.accounts.clear();
            auth.active = None;
            println!("已退出全部账号");
        }
        (false, Some(n)) => {
            if auth.accounts.remove(n).is_none() {
                anyhow::bail!("账号 {n} 不存在");
            }
            if auth.active.as_deref() == Some(n) {
                auth.active = None;
            }
            println!("已退出: {n}");
        }
        (false, None) => {
            anyhow::bail!("用法: mcv logout <账号名> 或 mcv logout --all");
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
        println!("未登录任何账号（mcv login 登录，或 mcv run --offline 离线启动）");
        return Ok(());
    }
    for (name, acc) in &auth.accounts {
        let active = if auth.active.as_deref() == Some(name) {
            "（当前）"
        } else {
            ""
        };
        println!("{name} [{}{}]", acc.username, active);
    }
    Ok(())
}
