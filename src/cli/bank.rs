//! Банки: список, создание, удаление — через API и только админ-ключом.
//!
//! Банк создаёт админ, иначе опечатка в имени навсегда остаётся в базе
//! (`durable-decisions.md`). Удаление каскадное и необратимое.

use crate::{cli, render, Opts};

/// `mnemo bank list | create | delete`.
pub async fn cmd(o: &Opts) -> anyhow::Result<()> {
    let sub = o.positional.first().map(String::as_str).unwrap_or("");
    if sub.is_empty() {
        crate::cli::help::help("bank");
        return Ok(());
    }
    let cred = cli::resolve(o.url.clone(), o.key.clone(), None);
    let (base, key) = cred.service()?;
    let base = base.trim_end_matches('/');
    let color = render::decide(o.color);
    match sub {
        "list" => {
            let res = cli::call("GET", &format!("{base}/v1/banks"), key, None)?;
            if o.json {
                println!("{}", serde_json::to_string(&res)?);
                return Ok(());
            }
            let rows = res["banks"].as_array().cloned().unwrap_or_default();
            if rows.is_empty() {
                eprintln!("банков нет; создайте первый: mnemo bank create <имя>");
                return Ok(());
            }
            println!(
                "{}",
                render::meta(
                    &format!(
                        "{:<20}  {:>7}  {:>9}  {:>7}  {:>7}  {:>9}",
                        "банк", "готово", "в очереди", "ошибок", "чанков", "токенов"
                    ),
                    color
                )
            );
            for b in &rows {
                let n = |f: &str| b[f].as_i64().unwrap_or(0);
                println!(
                    "{:<20}  {:>7}  {:>9}  {:>7}  {:>7}  {:>9}",
                    b["key"].as_str().unwrap_or("-"),
                    n("ready_documents"),
                    n("queued_documents"),
                    n("failed_documents"),
                    n("chunks"),
                    n("tokens")
                );
            }
        }
        "create" => {
            let bank = name(o)?;
            let (status, _) = cli::call_status(
                "POST",
                &format!("{base}/v1/banks"),
                key,
                Some((
                    "application/json",
                    serde_json::json!({ "key": bank }).to_string(),
                )),
            )?;
            let msg = if status == 201 {
                format!("банк {bank} создан")
            } else {
                format!("банк {bank} уже существует")
            };
            eprintln!("{}", render::ok(&msg, color));
        }
        "delete" => {
            let bank = name(o)?;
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
        other => anyhow::bail!("неизвестная подкоманда bank: {other}"),
    }
    Ok(())
}

/// Имя банка — позиционный аргумент после подкоманды.
fn name(o: &Opts) -> anyhow::Result<&str> {
    o.positional
        .get(1)
        .map(String::as_str)
        .ok_or_else(|| anyhow::anyhow!("укажите имя банка: mnemo bank {} <имя>", o.positional[0]))
}
