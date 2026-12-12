//! API-ключи: список, выдача, отзыв — через API; первый ключ — прямо в базу (§10).
//!
//! По умолчанию всё идёт через API с ключом из `~/.config/mnemo/config.toml`: база
//! прикладному пользователю не нужна. Прямой путь в базу остаётся один — первый
//! админский ключ, и только когда `--db` передан явно (§10: у сервиса нет
//! ни bootstrap-токена, ни ключа по умолчанию).

use crate::{cli, db, render, Opts};

/// `mnemo key list | create | revoke`.
pub async fn cmd(o: &Opts) -> anyhow::Result<()> {
    if o.positional.is_empty() {
        crate::cli::help::help("key");
        return Ok(());
    }
    // Явный --db важнее конфига: иначе «первый ключ» уходит в чужой сервис, а
    // молча — ровно та ошибка, из-за которой ключей в базе не оказывается.
    let cred = cli::resolve(o.url.clone(), o.key.clone(), None);
    if !o.db_explicit && cred.base_url.is_some() {
        return via_api(&cred, o).await;
    }
    if !o.db_explicit {
        anyhow::bail!(
            "нужен адрес сервиса: base_url и api_key в {} (или MNEMO_BASE_URL/MNEMO_API_KEY);\n\
             прямой доступ к базе — только для первого ключа: добавьте --db URL",
            cli::config_path().display()
        );
    }
    via_db(o).await
}

/// Разбор и проверка запроса на ключ: одна валидация на оба пути (API и первый ключ).
/// Админ-ключ выдаётся только явным `--scope admin`: дефолт «admin» раздавал
/// админ-ключи тем, кто просто забыл `--bank`.
fn key_request(o: &Opts) -> anyhow::Result<(String, Option<String>, String, bool)> {
    let bank = o.bank.clone();
    let scope = match (o.scope.as_deref(), &bank) {
        (Some("admin"), None) => "admin",
        (Some("bank") | None, Some(_)) => "bank",
        (Some("admin"), Some(b)) => {
            anyhow::bail!("админскому ключу банк не нужен: уберите --bank {b}")
        }
        (Some("bank"), None) => anyhow::bail!("для scope=bank нужен --bank B"),
        (Some(other), _) => anyhow::bail!("scope должен быть admin или bank, получен {other}"),
        (None, None) => anyhow::bail!("укажите --bank B (банковский ключ) или --scope admin"),
    };
    Ok((
        scope.to_string(),
        bank,
        o.label.clone().unwrap_or_default(),
        scope == "admin",
    ))
}

/// Выдача, список и отзыв через API: тот же HTTP, что и у расширения pi.
async fn via_api(cred: &cli::Credentials, o: &Opts) -> anyhow::Result<()> {
    let (base, key) = cred.service()?;
    let base = base.trim_end_matches('/');
    let color = render::decide(o.color);
    match o.positional.first().map(String::as_str).unwrap_or("") {
        "create" => {
            let (scope, bank, label, _) = key_request(o)?;
            let body = serde_json::json!({ "scope": scope, "bank": bank, "label": label });
            let res = cli::call(
                "POST",
                &format!("{base}/v1/admin/keys"),
                key,
                Some(("application/json", body.to_string())),
            )?;
            // Полный ключ печатается один раз и больше нигде не появляется.
            println!("{}", res["key"].as_str().unwrap_or_default());
            eprintln!(
                "{}",
                render::ok(
                    &issued(res["key_id"].as_str().unwrap_or("-"), &scope, bank, &label),
                    color
                )
            );
        }
        "list" => {
            let res = cli::call("GET", &format!("{base}/v1/admin/keys"), key, None)?;
            if o.json {
                println!("{}", serde_json::to_string(&res)?);
                return Ok(());
            }
            let rows = res["keys"].as_array().cloned().unwrap_or_default();
            if rows.is_empty() {
                eprintln!("ключей нет; выдайте первый: mnemo key create --db URL --scope admin");
                return Ok(());
            }
            println!(
                "{}",
                render::meta(
                    &format!(
                        "{:<36}  {:<5}  {:<12}  {:<14}  {:<10}  {:<10}  {}",
                        "key_id", "scope", "банк", "label", "создан", "последний", "статус"
                    ),
                    color
                )
            );
            for k in &rows {
                let g = |f: &str| k[f].as_str().unwrap_or("-");
                // Дата без времени: полный штамп есть в --json.
                let date = |f: &str| g(f).get(..10).unwrap_or("-");
                println!(
                    "{:<36}  {:<5}  {:<12}  {:<14}  {:<10}  {:<10}  {}",
                    g("key_id"),
                    g("scope"),
                    g("bank"),
                    g("label"),
                    date("created_at"),
                    date("last_used_at"),
                    if k["revoked_at"].is_null() {
                        "активен"
                    } else {
                        "отозван"
                    }
                );
            }
        }
        "revoke" => {
            let id = o
                .positional
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("нужен UUID: mnemo key revoke <UUID>"))?;
            id.parse::<uuid::Uuid>()?;
            cli::call("DELETE", &format!("{base}/v1/admin/keys/{id}"), key, None)?;
            eprintln!("{}", render::ok(&format!("ключ {id} отозван"), color));
        }
        other => anyhow::bail!("неизвестная подкоманда key: {other}"),
    }
    Ok(())
}

/// Первый ключ: прямо в базу, адрес берётся только из `--db` (§10).
async fn via_db(o: &Opts) -> anyhow::Result<()> {
    let sub = o.positional.first().map(String::as_str).unwrap_or("");
    if sub != "create" {
        anyhow::bail!("прямой доступ к базе есть только у key create (первый ключ)");
    }
    let (scope, bank, label, admin) = key_request(o)?;
    let mut client = db::connect_migrated(&o.db).await?;
    let (id, key) = crate::auth::create(&mut client, admin, bank.as_deref(), &label).await?;
    // Полный ключ печатается один раз и больше нигде не появляется.
    println!("{key}");
    eprintln!(
        "{}",
        render::ok(
            &issued(&id.to_string(), &scope, bank, &label),
            render::decide(o.color)
        )
    );
    Ok(())
}

/// Строка о выданном ключе — одна на оба пути; сам ключ в stderr не повторяется.
fn issued(key_id: &str, scope: &str, bank: Option<String>, label: &str) -> String {
    format!(
        "key_id {key_id}  scope {scope}  банк {}  label {label}",
        bank.unwrap_or_else(|| "-".into())
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn key_request_derives_scope_from_bank() {
        let o = Opts::parse("key", &args(&["create", "--bank", "demo"])).unwrap();
        let (scope, bank, _, admin) = key_request(&o).unwrap();
        assert_eq!(
            (scope.as_str(), bank.as_deref(), admin),
            ("bank", Some("demo"), false)
        );
        let o = Opts::parse("key", &args(&["create", "--scope", "admin"])).unwrap();
        assert!(
            key_request(&o).unwrap().3,
            "явный --scope admin — админ-ключ"
        );
        // Админ-ключ выдаётся только явно: без --bank и без --scope — отказ.
        for bad in [
            vec!["create"],
            vec!["create", "--scope", "bank"],
            vec!["create", "--scope", "admin", "--bank", "demo"],
            vec!["create", "--scope", "root"],
        ] {
            let o = Opts::parse("key", &args(&bad)).unwrap();
            assert!(key_request(&o).is_err(), "ожидался отказ: {bad:?}");
        }
    }
}
