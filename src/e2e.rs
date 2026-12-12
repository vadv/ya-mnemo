//! End-to-endl прогон сервиса на PostgreSQL без модели.
//!
//! Inference подменяется [`crate::testing::Fake`], поэтому тест покрывает всё,
//! кроме качества эмбеддингов: миграции, API, нарезку, durable-воркер с lease,
//! запись чанков и гибридный поиск в PostgreSQL. Качество BGE-M3 проверяется
//! отдельно как продуктовая метрика (docs/research-results.md), а не здесь.
//!
//! Запуск: `MNEMO_TEST_DATABASE_URL=postgres://… cargo test` — без переменной
//! тесты пропускаются, чтобы `cargo test` не требовал поднятый PostgreSQL.

#![cfg(test)]

use axum::http::StatusCode;

use crate::testing::{boot_without_model, db_lock, test_database_url_strict, wait_ready, Fake};

#[tokio::test]
async fn upload_becomes_searchable_without_a_model() {
    // Та же тестовая база, что и у приёмочных: без лока их truncate'ы
    // пересекались бы с чужими тестами.
    let _guard = db_lock().await;
    let Some(url) = test_database_url_strict() else {
        eprintln!("MNEMO_TEST_DATABASE_URL не задан — тест пропущен");
        return;
    };
    let app = boot_without_model(&url).await.expect("подъём сервиса");
    let state = app.state.clone();
    // Банк создаёт админ (§10): автосоздания при загрузке больше нет.
    assert_eq!(app.create_bank("e2e").await, StatusCode::CREATED);

    let md = "# Настройка архивации\n\
              WAL архивируется в pgBackRest, восстановление проверяется на стенде.\n\
              Параметр stanza задаёт имя конфигурации архивации.\n";

    // Новый документ принимается в очередь — 202, не 200 (§9).
    assert_eq!(
        app.upload("e2e", "backup/wal.md", md).await,
        StatusCode::ACCEPTED
    );

    // Воркер должен довести документ до ready без единого настоящего encode.
    wait_ready(
        &state,
        "e2e",
        "backup/wal.md",
        std::time::Duration::from_secs(20),
    )
    .await
    .expect("документ не стал ready");

    let client = state.client().await.unwrap();

    let q = Fake::new().vector("как настроена архивация wal");
    // Сигнатура: (bank, query, vector, limit, rrf_k, candidates).
    let rows = client
        .query(
            // tokio-postgres не знает тип vector, поэтому приводим из text.
            "select document_key from hybrid_search($1, $2, $3::text::vector, 5, 60, 50)",
            &[
                &None::<String>,
                &"архивация wal",
                &crate::db::vector_literal(&q),
            ],
        )
        .await
        .expect("hybrid_search");

    let keys: Vec<String> = rows.iter().map(|r| r.get(0)).collect();
    assert!(
        keys.iter().any(|k| k == "backup/wal.md"),
        "загруженный документ не в выдаче: {keys:?}"
    );

    // Сигналы выдачи: лексика нашла запрос — выдача точная, у чанка есть
    // cosine и ранг в FTS-ветви.
    let (status, body) = app
        // Точные слова чанка: в тексте «архивации», а не «архивация» — морфологии
        // у FTS нет, и «архивация wal» не находит ничего лексически.
        .post_json("/v1/banks/e2e/search", r#"{"query":"архивируется wal"}"#)
        .await;
    assert_eq!(status, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&body).expect("json");
    assert_eq!(v["weak"], false, "{body}");
    let first = &v["items"][0];
    assert!(
        first["dense_cos"].as_f64().is_some(),
        "нет dense_cos: {body}"
    );
    assert!(first["fts_rank"].as_i64().is_some(), "нет fts_rank: {body}");

    // Чужой запрос: лексика молчит, близости нет — выдача помечена weak, но
    // ближайшие чанки всё равно отдаются.
    let (_, body) = app
        .post_json(
            "/v1/banks/e2e/search",
            r#"{"query":"квантовая телепортация"}"#,
        )
        .await;
    let v: serde_json::Value = serde_json::from_str(&body).expect("json");
    assert_eq!(v["weak"], true, "{body}");
    assert!(
        v["items"].as_array().is_some_and(|a| !a.is_empty()),
        "weak-выдача не должна быть пустой: {body}"
    );

    // Повторная загрузка того же текста — no-op по hash (§9 шаг 4): очередь не
    // засоряется, ответ 200 с unchanged=true.
    assert_eq!(app.upload("e2e", "backup/wal.md", md).await, StatusCode::OK);

    // Другой текст — новая ревизия, документ уходит в очередь заново.
    let other = format!("{md}\nДобавлен абзац про расписание резервного копирования.\n");
    assert_eq!(
        app.upload("e2e", "backup/wal.md", &other).await,
        StatusCode::ACCEPTED
    );
    assert_ne!(
        crate::migrate::sha256(md.as_bytes()),
        crate::migrate::sha256(other.as_bytes())
    );
    wait_ready(
        &state,
        "e2e",
        "backup/wal.md",
        std::time::Duration::from_secs(20),
    )
    .await
    .expect("ревизия не стала ready");

    // Старая ревизия удалена, активна только новая (§9 фаза 2).
    let row = client
        .query_one(
            "select max(d.generation), max(d.active_generation), count(c.id)
             from documents d join banks b on b.id = d.bank_id
             left join chunks c on c.document_id = d.id and c.generation = d.active_generation
             where b.key = 'e2e'",
            &[],
        )
        .await
        .unwrap();
    let generation: i32 = row.get(0);
    let active: Option<i32> = row.get(1);
    let chunks: i64 = row.get(2);
    assert_eq!(generation, 2, "generation должен вырасти до 2");
    assert_eq!(active, Some(2), "активна вторая ревизия");
    assert!(chunks > 0, "у активной ревизии есть чанки");

    // Поиск через HTTP: контракт §10 — полный Markdown, budget и ranks.
    let (status, body) = app
        .post_json(
            "/v1/banks/e2e/search",
            r#"{"query":"архивация wal","limit":5,"max_tokens":5000}"#,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "поиск ответил {status}: {body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    let items = v["items"].as_array().unwrap();
    assert!(!items.is_empty(), "поиск не вернул чанков: {body}");
    assert!(v["returned_tokens"].as_i64().unwrap() > 0);
    assert_eq!(v["truncated"].as_bool(), Some(false));
    let it = &items[0];
    for field in [
        "chunk_id",
        "document_key",
        "generation",
        "chunk_no",
        "heading_path",
        "markdown",
        "tokens",
    ] {
        assert!(it.get(field).is_some(), "в выдаче нет поля {field}: {it}");
    }
    // Сумма tokens по items равна reported returned_tokens.
    let sum: i64 = items.iter().map(|i| i["tokens"].as_i64().unwrap()).sum();
    assert_eq!(sum, v["returned_tokens"].as_i64().unwrap());

    // Бюджет: max_tokens=1 оставляет усечённый ответ, а не пустой.
    let (_, tight) = app
        .post_json(
            "/v1/banks/e2e/search",
            r#"{"query":"архивация wal","limit":5,"max_tokens":1}"#,
        )
        .await;
    let tight: serde_json::Value = serde_json::from_str(&tight).unwrap();
    assert_eq!(tight["truncated"].as_bool(), Some(true));
    assert_eq!(tight["items"].as_array().unwrap().len(), 1);

    // Пустой запрос — понятная 4xx, а не 500 и не пустая выдача.
    let (status, _) = app
        .post_json("/v1/banks/e2e/search", r#"{"query":"   "}"#)
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Банковская изоляция: чужой банк не видит чужих документов.
    let (status, body) = app
        .post_json("/v1/banks/nothing/search", r#"{"query":"archivация"}"#)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let other: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(other["items"].as_array().unwrap().len(), 0);
}
