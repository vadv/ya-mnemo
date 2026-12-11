//! Поиск через сервис: запрос кодирует слушатель, веса на клиенте не нужны.

use crate::{cli, render, Opts};

/// Поиск из CLI: запрос кодирует сервис, веса модели на клиенте не нужны.
pub async fn cmd(o: &Opts) -> anyhow::Result<()> {
    let text = o.arg(0)?;
    let limit = o.limit.unwrap_or(8).min(50) as i32;
    let cred = cli::resolve(o.url.clone(), o.key.clone(), o.bank.clone());
    let (url, key) = cred.service()?;
    let bank = cred
        .bank
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("нужен банк: --bank или -b"))?;
    let color = o.color;
    let json = o.json;
    let body = serde_json::json!({ "query": text, "limit": limit });
    let res = cli::call(
        "POST",
        &format!("{}/v1/banks/{bank}/search", url.trim_end_matches('/')),
        key,
        Some(("application/json", body.to_string())),
    )?;
    // --json: отдаём ответ сервиса как есть — та же форма, что у HTTP API.
    if json {
        println!("{}", serde_json::to_string(&res)?);
        return Ok(());
    }
    let items = res["items"].as_array().cloned().unwrap_or_default();
    if items.is_empty() {
        println!("ничего не найдено");
        println!(
            "{}",
            render::meta(
                "проверьте --bank и что корпус загружен: mnemo ingest",
                render::decide(color)
            )
        );
        return Ok(());
    }
    let color_on = render::decide(color);
    println!("{}", render::meta(&format!("запрос: {text}"), color_on));
    if res["weak"].as_bool() == Some(true) {
        println!(
            "{}",
            render::meta("точных совпадений нет: показаны ближайшие чанки", color_on)
        );
    }
    for (i, it) in items.iter().enumerate() {
        println!(
            "\n{}",
            render::rule(
                &format!(
                    "[{}] {}/{} · чанк {}",
                    i + 1,
                    res["bank"].as_str().unwrap_or("?"),
                    it["document_key"].as_str().unwrap_or("?"),
                    it["chunk_no"].as_i64().unwrap_or(0)
                ),
                color_on
            )
        );
        // cos — близость к запросу; прочерк, если чанк нашла только лексика.
        let cos = it["dense_cos"]
            .as_f64()
            .map(|c| format!(" · cos {c:.2}"))
            .unwrap_or_else(|| " · cos —".to_string());
        println!(
            "{}",
            render::meta(
                &format!("{} токенов{cos}", it["tokens"].as_i64().unwrap_or(0)),
                color_on
            )
        );
        println!(
            "{}",
            render::markdown(it["markdown"].as_str().unwrap_or("").trim(), color_on)
        );
    }
    Ok(())
}
