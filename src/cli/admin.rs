//! Банки и ключи доступа: через API; первый админский ключ — прямо в базу (§10).

use crate::{cli, db, render, Opts};

/// `mnemo admin create-bank | list-banks | delete-bank | create-key | list-keys | revoke-key`.
///
/// По умолчанию всё идёт через API с ключом из `~/.config/mnemo/config.toml`: база
/// прикладному пользователю не нужна. Прямой путь в базу остаётся один — первый
/// админский ключ, и только когда `--db` передан явно (§10: у сервиса нет
/// ни bootstrap-токена, ни ключа по умолчанию).
pub async fn cmd(o: &Opts) -> anyhow::Result<()> {
    if o.positional.is_empty() {
        crate::cli::help::help("admin");
        return Ok(());
    }
    if o.json
        && !matches!(
            o.positional.first().map(String::as_str),
            Some("list-keys") | Some("list-banks")
        )
    {
        eprintln!(
            "{}",
            render::err(
                "--json поддерживает только admin list-keys и list-banks",
                render::decide(None)
            )
        );
        std::process::exit(2);
    }
    // Явный --db важнее конфига: иначе «первый ключ» уходит в чужой сервис, а
    // молча — ровно та ошибка, из-за которой ключей в базе не оказывается.
    let cred = cli::resolve(o.url.clone(), o.key.clone(), None);
    if !o.db_explicit && cred.base_url.is_some() {
        return admin_via_api(&cred, o).await;
    }
    if !o.db_explicit {
        anyhow::bail!(
            "нужен адрес сервиса: base_url и api_key в {} (или MNEMO_BASE_URL/MNEMO_API_KEY);\n\
             прямой доступ к базе — только для первого ключа: добавьте --db URL",
            cli::config_path().display()
        );
    }
    admin_via_db(o).await
}

/// Разбор и проверка запроса на ключ: одна валидация на оба пути (API и первый ключ).
fn key_request(o: &Opts) -> anyhow::Result<(String, Option<String>, String, bool)> {
    let scope = o.scope.clone().unwrap_or_else(|| "admin".to_string());
    let admin = match scope.as_str() {
        "admin" => true,
        "bank" => false,
        other => anyhow::bail!("scope должен быть admin или bank, получен {other}"),
    };
    let bank = o.bank.clone();
    if admin && bank.is_some() {
        anyhow::bail!("админскому ключу банк не нужен");
    }
    if !admin && bank.is_none() {
        anyhow::bail!("для scope=bank нужен --bank B");
    }
    Ok((scope, bank, o.label.clone().unwrap_or_default(), admin))
}

/// Выдача и отзыв через API: тот же HTTP, что и у расширения pi.
async fn admin_via_api(cred: &cli::Credentials, o: &Opts) -> anyhow::Result<()> {
    let (base, key) = cred.service()?;
    let color = render::decide(o.color);
    match o.positional.first().map(String::as_str).unwrap_or("") {
        "create-key" => {
            let (scope, bank, label, _) = key_request(o)?;
            let body = serde_json::json!({ "scope": scope, "bank": bank, "label": label });
            let res = cli::call(
                "POST",
                &format!("{}/v1/admin/keys", base.trim_end_matches('/')),
                key,
                Some(("application/json", body.to_string())),
            )?;
            // Полный ключ печатается один раз и больше нигде не появляется.
            println!("{}", res["key"].as_str().unwrap_or_default());
            eprintln!(
                "{}",
                render::ok(
                    &format!(
                        "key_id {}  scope {scope}  банк {}  label {label}",
                        res["key_id"].as_str().unwrap_or("-"),
                        bank.unwrap_or_else(|| "-".into())
                    ),
                    color
                )
            );
        }
        "list-keys" => {
            let res = cli::call(
                "GET",
                &format!("{}/v1/admin/keys", base.trim_end_matches('/')),
                key,
                None,
            )?;
            if o.json {
                println!("{}", serde_json::to_string(&res)?);
                return Ok(());
            }
            let rows = res["keys"].as_array().cloned().unwrap_or_default();
            if rows.is_empty() {
                eprintln!(
                    "ключей нет; выдайте первый: mnemo admin create-key --db URL --scope admin"
                );
            }
            for k in &rows {
                let g = |f: &str| k[f].as_str().unwrap_or("-").to_string();
                println!(
                    "{}  {:<7}  банк {:<16}  {:<12}  создан {}  последний {}  {}",
                    g("key_id"),
                    g("scope"),
                    g("bank"),
                    g("label"),
                    g("created_at"),
                    g("last_used_at"),
                    if k["revoked_at"].is_null() {
                        ""
                    } else {
                        "ОТОЗВАН"
                    }
                );
            }
        }
        "revoke-key" => {
            let id = o
                .positional
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("нужен UUID: mnemo admin revoke-key <UUID>"))?;
            id.parse::<uuid::Uuid>()?;
            cli::call(
                "DELETE",
                &format!("{}/v1/admin/keys/{id}", base.trim_end_matches('/')),
                key,
                None,
            )?;
            eprintln!("{}", render::ok(&format!("ключ {id} отозван"), color));
        }
        "create-bank" => {
            let bank = o.positional.get(1).ok_or_else(|| {
                anyhow::anyhow!("нужен ключ банка: mnemo admin create-bank <key>")
            })?;
            let body = serde_json::json!({ "key": bank });
            let (status, _) = cli::call_status(
                "POST",
                &format!("{}/v1/banks", base.trim_end_matches('/')),
                key,
                Some(("application/json", body.to_string())),
            )?;
            let msg = if status == 201 {
                format!("банк {bank} создан")
            } else {
                format!("банк {bank} уже существует")
            };
            eprintln!("{}", render::ok(&msg, color));
        }
        "list-banks" => {
            let res = cli::call(
                "GET",
                &format!("{}/v1/banks", base.trim_end_matches('/')),
                key,
                None,
            )?;
            if o.json {
                println!("{}", serde_json::to_string(&res)?);
                return Ok(());
            }
            let rows = res["banks"].as_array().cloned().unwrap_or_default();
            if rows.is_empty() {
                eprintln!("банков нет; создайте первый: mnemo admin create-bank <key>");
            }
            for b in &rows {
                let n = |f: &str| b[f].as_i64().unwrap_or(0);
                println!(
                    "{:<20} готово {:>5}  в очереди {:>4}  с ошибкой {:>4}  чанков {:>6}  токенов {:>9}",
                    b["key"].as_str().unwrap_or("-"),
                    n("ready_documents"),
                    n("queued_documents"),
                    n("failed_documents"),
                    n("chunks"),
                    n("tokens")
                );
            }
        }
        "delete-bank" => {
            let bank = o.positional.get(1).ok_or_else(|| {
                anyhow::anyhow!("нужен ключ банка: mnemo admin delete-bank <key>")
            })?;
            // Каскад: документы и чанки банка удаляются вместе с ним, необратимо.
            cli::call("DELETE", &cli::bank_url(base, bank), key, None)?;
            eprintln!(
                "{}",
                render::ok(
                    &format!("банк {bank} удалён вместе с документами и чанками"),
                    color
                )
            );
        }
        other => anyhow::bail!(
            "неизвестная команда admin: {other} \
             (create-bank | list-banks | delete-bank | create-key | list-keys | revoke-key)"
        ),
    }
    Ok(())
}

/// Первый админский ключ: прямо в базу, адрес берётся только из `--db` (§10).
async fn admin_via_db(o: &Opts) -> anyhow::Result<()> {
    let color = render::decide(o.color);
    let sub = o.positional.first().map(String::as_str).unwrap_or("");
    let url = o.db.clone();
    let mut client = db::connect_migrated(&url).await?;

    match sub {
        "create-key" => {
            let (scope, bank, label, admin) = key_request(o)?;
            let (id, key) =
                crate::auth::create(&mut client, admin, bank.as_deref(), &label).await?;
            // Полный ключ печатается один раз и больше нигде не появляется.
            println!("{key}");
            eprintln!(
                "{}",
                render::ok(
                    &format!(
                        "key_id {id}  scope {scope}  банк {}  label {label}",
                        bank.unwrap_or_else(|| "-".into())
                    ),
                    color
                )
            );
        }
        other => anyhow::bail!(
            "неизвестная команда admin: {other} (create-key; банки и остальные операции — через API)"
        ),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn bank_subcommands_parse() {
        let o = Opts::parse("admin", &args(&["create-bank", "demo"])).unwrap();
        assert_eq!(
            o.positional,
            vec!["create-bank".to_string(), "demo".to_string()]
        );
        assert!(Opts::parse("admin", &args(&["list-banks", "--json"])).is_ok());
        assert!(Opts::parse("admin", &args(&["delete-bank", "demo"])).is_ok());
    }

    #[test]
    fn key_request_validates_scope_and_bank() {
        let o = Opts::parse("admin", &args(&["create-key"])).unwrap();
        let (scope, bank, _, admin) = key_request(&o).unwrap();
        assert_eq!((scope.as_str(), bank, admin), ("admin", None, true));
        let o = Opts::parse(
            "admin",
            &args(&["create-key", "--scope", "bank", "--bank", "demo"]),
        )
        .unwrap();
        assert!(key_request(&o).is_ok());
        // bank без банка, admin с банком, мусорный scope — отказы на обоих путях.
        for bad in [
            vec!["create-key", "--scope", "bank"],
            vec!["create-key", "--bank", "demo"],
            vec!["create-key", "--scope", "root"],
        ] {
            let o = Opts::parse("admin", &args(&bad)).unwrap();
            assert!(key_request(&o).is_err(), "ожидался отказ: {bad:?}");
        }
    }
}
