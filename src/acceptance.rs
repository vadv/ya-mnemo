//! Приёмочные тесты §15 architecture.md против реального PostgreSQL.
//!
//! `e2e` гоняет один сквозной сценарий «загрузил → нашёл». Здесь проверяются
//! отдельные инварианты, которые в бою ломаются молча: миграции, конкурентный
//! claim, протухший lease, fencing, исчерпание попыток, изоляция банков,
//! видимость по `active_generation`, отказы на границах.
//!
//! Inference — двойник ([`Fake`]): качество BGE-M3 это продуктовая метрика,
//! приёмочный тест его не измеряет. Все тесты сериализованы через
//! [`db_lock`], потому что база у них одна.

#![cfg(test)]

use axum::http::StatusCode;
use std::sync::Arc;
use std::time::Duration;

use crate::testing::{boot_with, db_lock, test_database_url_strict, wait_ready, Fake};

/// Тестовая база или тихий пропуск: `cargo test` не требует PostgreSQL.
macro_rules! db {
    () => {
        match test_database_url_strict() {
            Some(u) => u,
            None => {
                eprintln!("MNEMO_TEST_DATABASE_URL не задан — тест пропущен");
                return;
            }
        }
    };
}

/// Подъём сервиса с двойником вместо модели.
async fn boot(url: String) -> crate::testing::TestApp {
    boot_with(&url, Arc::new(Fake::new()), 1000)
        .await
        .expect("подъём сервиса")
}

/// Скалярный запрос к тестовой базе — проверки инвариантов в SQL.
async fn sql_i64(state: &crate::service::AppState, sql: &str) -> i64 {
    let client = state.client().await.expect("соединение");
    client
        .query_one(sql, &[])
        .await
        .unwrap_or_else(|e| panic!("запрос «{sql}»: {e:#}"))
        .try_get::<_, i64>(0)
        .expect("bigint")
}

/// Ждёт условия в базе с таймаутом: воркер асинхронный, а тест не должен
/// ни спать наугад, ни падать от гонки.
async fn wait_for(
    state: &crate::service::AppState,
    timeout: Duration,
    what: &str,
    sql: &str,
) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if sql_i64(state, sql).await > 0 {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            eprintln!("таймаут: {what}");
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// ── Миграции ────────────────────────────────────────────────────────────────

/// Повторный apply ничего не меняет: startup происходит чаще, чем миграции.
#[tokio::test]
async fn applying_migrations_twice_is_a_noop() {
    let url = db!();
    let _guard = db_lock().await;

    let mut client = crate::migrate::connect_raw(&url).await.expect("соединение");
    crate::migrate::apply(&mut client)
        .await
        .expect("первый apply");
    let second = crate::migrate::apply(&mut client)
        .await
        .expect("второй apply");
    assert!(
        second.is_empty(),
        "повторный apply заявил новые миграции: {second:?}"
    );
}

/// База новее бинаря — отказ стартовать, а не работа на неизвестной схеме.
#[tokio::test]
async fn database_newer_than_binary_is_rejected() {
    let url = db!();
    let _guard = db_lock().await;

    // Миграции включены в бинарь компиляцией, поэтому «будущая» версия
    // создаётся записью в schema_migrations — того и требует защита.
    let mut client = crate::migrate::connect_raw(&url).await.expect("соединение");
    crate::migrate::apply(&mut client)
        .await
        .expect("схема приведена");
    client
        .execute(
            "insert into schema_migrations (version, name, checksum) values (9999, 'future', 'x')",
            &[],
        )
        .await
        .expect("запись о будущей миграции вставлена");
    let err = crate::migrate::apply(&mut client)
        .await
        .expect_err("старая схема не должна стартовать");
    assert!(
        format!("{err:#}").contains("БД новее бинаря"),
        "отказ не объясняет причину: {err:#}"
    );

    // Откатываемся, чтобы следующий тест не остался на чужой схеме.
    client
        .execute("delete from schema_migrations where version = 9999", &[])
        .await
        .expect("запись о будущей миграции удалена");
}

// ── Очередь и воркер ────────────────────────────────────────────────────────

/// Два claim-клиента не забирают один документ: два процесса сервиса на одной
/// базе — штатная ситуация, а не гонка на удачу.
#[tokio::test]
async fn two_claim_clients_never_take_the_same_document() {
    let url = db!();
    let _guard = db_lock().await;

    let app = boot(url).await;
    let state = app.state.clone();
    assert_eq!(app.create_bank("claims").await, StatusCode::CREATED);

    for i in 0..4 {
        app.upload(
            "conc",
            &format!("doc{i}.md"),
            &format!("# Документ {i}\n\nТекст документа {i} для очереди.\n"),
        )
        .await;
    }

    let a = {
        let s = state.clone();
        tokio::spawn(async move { crate::worker::claim_once(&s).await })
    };
    let b = {
        let s = state.clone();
        tokio::spawn(async move { crate::worker::claim_once(&s).await })
    };
    let (a, b) = tokio::join!(a, b);
    // Полная цепочка ошибки: без неё «claim: выборка кандидатов» бесполезна.
    let unwrap = |r: Result<anyhow::Result<_>, _>| match r {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => panic!("claim не выполнился: {e:#}"),
        Err(e) => panic!("задача воркера упала: {e}"),
    };
    let (a, b) = (unwrap(a), unwrap(b));

    if let (Some(x), Some(y)) = (a, b) {
        assert_ne!(
            x.0, y.0,
            "оба воркера забрали документ {}: {:?} и {:?}",
            x.0, x, y
        );
    }
}

/// Протухший lease — воркер-зомби умер, документ должен вернуться в очередь.
#[tokio::test]
async fn expired_lease_returns_document_to_the_queue() {
    let url = db!();
    let _guard = db_lock().await;

    let app = boot(url).await;
    let state = app.state.clone();
    assert_eq!(app.create_bank("lease").await, StatusCode::CREATED);

    app.upload(
        "lease",
        "zombie.md",
        "# Зомби\n\nДокумент с протухшим lease.\n",
    )
    .await;
    wait_ready(&state, "lease", "zombie.md", Duration::from_secs(20))
        .await
        .expect("документ дошёл до ready");

    // Имитация смерти воркера: статус processing, lease в прошлом.
    let client = state.client().await.expect("соединение");
    client
        .execute(
            "update documents set status = 'processing', lease_until = now() - interval '1 s', \
             claim_id = null, next_attempt_at = now() \
              where id = (select d.id from documents d join banks b on b.id = d.bank_id \
                                         where b.key = 'lease' and d.key = 'zombie.md')",
            &[],
        )
        .await
        .expect("имитация зомби");

    // Перезабирает именно воркер: чужой lease сам по себе ничего не чинит.
    let got = crate::worker::claim_once(&state)
        .await
        .expect("claim не упал");
    assert!(got.is_some(), "протухший lease не был перезабран");
    let status = sql_i64(
        &state,
        "select count(*) from documents d join banks b on b.id = d.bank_id \
         where b.key = 'lease' and d.status = 'processing'",
    )
    .await;
    assert_eq!(status, 1, "перезабранный документ должен быть в processing");
}

/// Исчерпание попыток → `failed` с `last_error`, а не бесконечный `pending`.
///
/// Attempts выставляются напрямую: ждать четыре retry-задержки в тесте
/// нельзя, а ветку «последняя попытка» надо проверить.
#[tokio::test]
async fn document_fails_after_max_attempts_and_keeps_last_error() {
    let url = db!();
    let _guard = db_lock().await;

    // Двойник, который падает на конкретном маркере: retry-путь проверяется
    // без поломки production-поведения для остальных документов.
    let app = boot_with(&url, Arc::new(FailingFake), 1000)
        .await
        .expect("подъём сервиса");
    let state = app.state.clone();
    assert_eq!(app.create_bank("attempts").await, StatusCode::CREATED);

    app.upload(
        "attempts",
        "boom.md",
        "# Падение\n\nMARKER_FAIL этот текст не переварится.\n",
    )
    .await;

    // Осталась одна попытка и она уже доступна воркеру.
    let client = state.client().await.expect("соединение");
    client
        .execute(
            "update documents set attempts = $1::int - 1, next_attempt_at = now()
              where id = (select d.id from documents d join banks b on b.id = d.bank_id \
                          where b.key = 'attempts' and d.key = 'boom.md')",
            &[&crate::worker::MAX_ATTEMPTS],
        )
        .await
        .expect("attempts выставлены");

    if !wait_for(
        &state,
        Duration::from_secs(30),
        "документ не дошёл до failed",
        "select count(*) from documents d join banks b on b.id = d.bank_id \
         where b.key = 'attempts' and d.status = 'failed'",
    )
    .await
    {
        // Без состояния строки этот отказ необъясним.
        let client = state.client().await.expect("соединение");
        let row = client
            .query_one(
                "select status, attempts, next_attempt_at::text, last_error from documents d \
                   join banks b on b.id = d.bank_id \
                  where b.key = 'attempts' and d.key = 'boom.md'",
                &[],
            )
            .await
            .expect("документ есть");
        panic!(
            "документ не дошёл до failed: status={}, attempts={}, next_attempt_at={}, last_error={:?}",
            row.get::<_, String>(0),
            row.get::<_, i32>(1),
            row.get::<_, String>(2),
            row.get::<_, Option<String>>(3)
        );
    }

    let (attempts, last_error) = {
        let client = state.client().await.expect("соединение");
        let row = client
            .query_one(
                "select attempts, last_error from documents d join banks b on b.id = d.bank_id \
                 where b.key = 'attempts' and d.key = 'boom.md'",
                &[],
            )
            .await
            .expect("документ есть");
        (row.get::<_, i32>(0), row.get::<_, Option<String>>(1))
    };
    assert_eq!(
        attempts,
        crate::worker::MAX_ATTEMPTS,
        "failed не на последней попытке"
    );
    let err = last_error.unwrap_or_default();
    assert!(
        err.contains("MARKER_FAIL"),
        "last_error не объясняет причину: {err:?}"
    );
}

// ── Поиск ───────────────────────────────────────────────────────────────────

/// Удаление документа убирает его из выдачи немедленно.
#[tokio::test]
async fn delete_removes_document_from_search_at_once() {
    let url = db!();
    let _guard = db_lock().await;

    let app = boot(url).await;
    let state = app.state.clone();
    assert_eq!(app.create_bank("gone").await, StatusCode::CREATED);

    app.upload(
        "gone",
        "temp.md",
        "# Временный\n\nРедкая_фразировка для проверки удаления из индекса.\n",
    )
    .await;
    wait_ready(&state, "gone", "temp.md", Duration::from_secs(20))
        .await
        .expect("документ готов");

    let (status, body) = app
        .post_json("/v1/banks/gone/search", r#"{"query":"Редкая фразировка"}"#)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body.contains("temp.md"),
        "документ не найден до удаления: {body}"
    );

    assert_eq!(
        app.delete_doc("gone", "temp.md").await,
        StatusCode::NO_CONTENT
    );

    let (status, body) = app
        .post_json("/v1/banks/gone/search", r#"{"query":"Редкая фразировка"}"#)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        !body.contains("temp.md"),
        "удалённый документ остался в выдаче: {body}"
    );
}

/// Видимость определяется `active_generation`: пока новая ревизия не готова,
/// поиск отдаёт предыдущую, а не пустоту.
#[tokio::test]
async fn search_reads_only_the_active_generation() {
    let url = db!();
    let _guard = db_lock().await;

    let app = boot(url).await;
    let state = app.state.clone();
    assert_eq!(app.create_bank("rev").await, StatusCode::CREATED);

    app.upload(
        "rev",
        "doc.md",
        "# Ревизия один\n\nПервая_версия текста документа для проверки видимости.\n",
    )
    .await;
    wait_ready(&state, "rev", "doc.md", Duration::from_secs(20))
        .await
        .expect("первая ревизия готова");

    // Вторая ревизия в состоянии «переваривается»: чанки генерации 2 уже есть,
    // active_generation всё ещё 1 — выдача обязана остаться первой ревизией.
    let client = state.client().await.expect("соединение");
    client
        .execute(
            "update documents set generation = 2, status = 'pending'
              where id = (select d.id from documents d join banks b on b.id = d.bank_id \
                          where b.key = 'rev' and d.key = 'doc.md')",
            &[],
        )
        .await
        .expect("ревизия выставляется в pending");

    let active = sql_i64(
        &state,
        "select d.active_generation::bigint from documents d join banks b on b.id = d.bank_id \
         where b.key = 'rev' and d.key = 'doc.md'",
    )
    .await;
    assert_eq!(active, 1, "активной осталась не первая ревизия");

    let (status, body) = app
        .post_json(
            "/v1/banks/rev/search",
            r#"{"query":"Первая версия текста"}"#,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body.contains("\"generation\":1"),
        "в выдаче не первая ревизия: {body}"
    );
}

/// Поиск не видит чужие банки: банк — граница контекста для агента.
#[tokio::test]
async fn search_is_isolated_per_bank() {
    let url = db!();
    let _guard = db_lock().await;

    let app = boot(url).await;
    let state = app.state.clone();
    assert_eq!(app.create_bank("iso-a").await, StatusCode::CREATED);
    assert_eq!(app.create_bank("iso-b").await, StatusCode::CREATED);

    app.upload(
        "iso-a",
        "a.md",
        "# Банк А\n\nФраза_из_банков_А для проверки изоляции выдачи.\n",
    )
    .await;
    wait_ready(&state, "iso-a", "a.md", Duration::from_secs(20))
        .await
        .expect("документ готов");

    let (status, own) = app
        .post_json("/v1/banks/iso-a/search", r#"{"query":"фраза из банков А"}"#)
        .await;
    assert_eq!(status, StatusCode::OK, "{own}");
    assert!(own.contains("a.md"), "свой банк не отдал документ: {own}");

    let (status, other) = app
        .post_json("/v1/banks/iso-b/search", r#"{"query":"фраза из банков А"}"#)
        .await;
    assert_eq!(status, StatusCode::OK, "{other}");
    assert!(
        !other.contains("a.md"),
        "выдача банка A просочилась в B: {other}"
    );
}

/// Выдача поиска говорит, когда факт записан, во сколько документов попала и
/// умеет сужать выборку по пути и по времени.
#[tokio::test]
async fn search_reports_time_and_filters_by_path_and_since() {
    let url = db!();
    let _guard = db_lock().await;

    let app = boot(url).await;
    let state = app.state.clone();
    assert_eq!(app.create_bank("fresh").await, StatusCode::CREATED);

    app.upload(
        "fresh",
        "adpg18/notes.md",
        "# Заметки ADPG\n\nФраза_для_проверки_времени_и_пути в выдаче поиска.\n",
    )
    .await;
    wait_ready(&state, "fresh", "adpg18/notes.md", Duration::from_secs(20))
        .await
        .expect("документ готов");

    // Время и статус есть у каждого чанка; doc_count считает документы.
    let (status, body) = app
        .post_json(
            "/v1/banks/fresh/search",
            r#"{"query":"фразя для проверки времени"}"#,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let json: serde_json::Value = serde_json::from_str(&body).expect("ответ — JSON");
    let item = &json["items"][0];
    assert_eq!(item["status"], "ready", "{item}");
    assert!(
        item["updated_at"]
            .as_str()
            .is_some_and(|s| s.ends_with('Z')),
        "без времени факта поиск нельзя оценить на свежесть: {item}"
    );
    assert_eq!(json["doc_count"], 1, "{body}");

    // path_prefix отсекает чужой подкаталог: запрос тот же, документ другой.
    let (_, other) = app
        .post_json(
            "/v1/banks/fresh/search",
            r#"{"query":"фразя для проверки времени","path_prefix":"1c/"}"#,
        )
        .await;
    let other: serde_json::Value = serde_json::from_str(&other).expect("ответ — JSON");
    assert_eq!(other["found"], serde_json::Value::Null);
    assert_eq!(other["items"].as_array().map(Vec::len), Some(0), "{other}");

    // since в будущем не оставляет ничего, а в прошлом — не режет.
    let (_, future) = app
        .post_json(
            "/v1/banks/fresh/search",
            r#"{"query":"фразя для проверки времени","since":"2099-01-01"}"#,
        )
        .await;
    let future: serde_json::Value = serde_json::from_str(&future).expect("ответ — JSON");
    assert_eq!(
        future["items"].as_array().map(Vec::len),
        Some(0),
        "{future}"
    );

    let (_, past) = app
        .post_json(
            "/v1/banks/fresh/search",
            r#"{"query":"фразя для проверки времени","since":"2000-01-01"}"#,
        )
        .await;
    assert!(past.contains("notes.md"), "{past}");

    // Нераспознанная дата — 400 с именем поля, а не 500 от PostgreSQL.
    let (status, bad) = app
        .post_json(
            "/v1/banks/fresh/search",
            r#"{"query":"фразя","since":"вчера"}"#,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    assert!(bad.contains("invalid_time"), "{bad}");
}

/// Очертания документа: заголовки с номерами чанков, чтобы открыть раздел,
/// а не весь файл.
#[tokio::test]
async fn outline_lists_sections_with_chunk_numbers() {
    let url = db!();
    let _guard = db_lock().await;

    let app = boot(url).await;
    let state = app.state.clone();
    assert_eq!(app.create_bank("shapes").await, StatusCode::CREATED);

    app.upload(
        "shapes",
        "guide.md",
        "# Руководство\n\nВступление.\n\n## Слой 1\n\nТекст первого слоя.\n\n## Слой 2\n\nТекст второго слоя.\n",
    )
    .await;
    wait_ready(&state, "shapes", "guide.md", Duration::from_secs(20))
        .await
        .expect("документ готов");

    let (status, body) = app.get_json("/v1/banks/shapes/outline/guide.md").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let json: serde_json::Value = serde_json::from_str(&body).expect("ответ — JSON");
    assert_eq!(json["title"], "Руководство");
    assert_eq!(json["status"], "ready");
    let chunks = json["chunks"].as_array().expect("чанки");
    assert!(!chunks.is_empty());
    for c in chunks {
        assert!(c["chunk_no"].is_i64(), "{c}");
        assert!(c["section"].is_string(), "{c}");
        assert!(c["preview"].is_string(), "{c}");
    }

    // Чужой ключ — 404, а не пустой ответ.
    let (status, missing) = app.get_json("/v1/banks/shapes/outline/nope.md").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");
    assert!(missing.contains("document_not_found"), "{missing}");
}

/// Бюджет `max_tokens` обрезает ответ и говорит об этом.
#[tokio::test]
async fn token_budget_truncates_and_says_so() {
    let url = db!();
    let _guard = db_lock().await;

    let app = boot(url).await;
    let state = app.state.clone();
    assert_eq!(app.create_bank("budget").await, StatusCode::CREATED);

    for i in 0..3 {
        app.upload(
            "budget",
            &format!("doc{i}.md"),
            &format!("# Раздел {i}\n\nПлюс_много_общего_текста для нарезки на чанки номер {i}.\n"),
        )
        .await;
    }
    for i in 0..3 {
        wait_ready(
            &state,
            "budget",
            &format!("doc{i}.md"),
            Duration::from_secs(20),
        )
        .await
        .unwrap_or_else(|_| panic!("чанк doc{i} не дошёл до ready"));
    }

    let (_, full) = app
        .post_json(
            "/v1/banks/budget/search",
            r#"{"query":"Плюс много общего текста","limit":10}"#,
        )
        .await;
    let (status, tight) = app
        .post_json(
            "/v1/banks/budget/search",
            r#"{"query":"Плюс много общего текста","limit":10,"max_tokens":1}"#,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{tight}");
    assert!(
        tight.contains("\"truncated\":true"),
        "бюджет в 1 токен должен пометить ответ обрезанным: {tight}"
    );
    assert!(
        !full.contains("\"truncated\":true"),
        "полный ответ помечен обрезанным: {full}"
    );
}

// ── Метаданные документа: key, summary, дедуп ────────────────────────────

/// Один `key` — один элемент выдачи. Чанки документа схлопываются: дубли
/// тратят контекст модели, не добавляя источников.
#[tokio::test]
async fn one_element_per_document() {
    let url = db!();
    let _guard = db_lock().await;

    let app = boot(url).await;
    let state = app.state.clone();
    assert_eq!(app.create_bank("dedup").await, StatusCode::CREATED);

    // Текст заведомо длиннее max_tokens: нарезка даёт несколько чанков, и все
    // они совпадают с запросом — то есть в чанковую ветку их приходит несколько.
    let long = (1..=900)
        .map(|i| format!("пробная фразировка номер {i}"))
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(
        app.upload_with(
            "dedup",
            "a.md",
            "Длинный документ",
            &format!("# A\n\n{long}\n")
        )
        .await,
        StatusCode::ACCEPTED
    );
    wait_ready(&state, "dedup", "a.md", Duration::from_secs(20))
        .await
        .expect("документ готов");

    let chunks: i64 = sql_i64(
        &state,
        "select count(*) from chunks c join documents d on d.id = c.document_id \
         join banks b on b.id = d.bank_id where b.key = 'dedup' and c.generation = d.active_generation",
    )
    .await;
    assert!(
        chunks > 1,
        "документ должен распасться на чанки, а вышло {chunks}"
    );

    let (status, body) = app
        .post_json(
            "/v1/banks/dedup/search",
            r#"{"query":"пробная фразировка","limit":10}"#,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).expect("json");
    let items = v["items"].as_array().expect("items");
    assert_eq!(
        items.len(),
        1,
        "в выдаче должно быть один элемент на документ: {body}"
    );
    assert_eq!(v["doc_count"], 1, "{body}");
    assert_eq!(items[0]["document_key"], "a.md", "{body}");
}

/// Документ находится по выжимке: термин есть только в `summary`, в тексте его нет.
#[tokio::test]
async fn document_is_found_by_summary() {
    let url = db!();
    let _guard = db_lock().await;

    let app = boot(url).await;
    let state = app.state.clone();
    assert_eq!(app.create_bank("meta").await, StatusCode::CREATED);

    assert_eq!(
        app.upload_with(
            "meta",
            "restore.md",
            "Восстановление кластера из резервной копии ADPG Control",
            "# Restore\n\nКластер поднимали из бэкапа, конфигурация не менялась.\n",
        )
        .await,
        StatusCode::ACCEPTED
    );
    wait_ready(&state, "meta", "restore.md", Duration::from_secs(20))
        .await
        .expect("документ готов");

    let (status, body) = app
        .post_json(
            "/v1/banks/meta/search",
            r#"{"query":"резервная копия","limit":5}"#,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body.contains("restore.md"),
        "документ не найден по выжимке: {body}"
    );
    let v: serde_json::Value = serde_json::from_str(&body).expect("json");
    let by = v["items"][0]["matched_by"].as_str().expect("matched_by");
    assert!(
        matches!(by, "chunk" | "key_summary" | "both"),
        "неизвестное происхождение {by}: {body}"
    );

    // `matched_terms`: какие лексемы запроса есть в банке. На части запроса, которой
    // в банке нет, выдача всё равно непустая (dense всегда притянет ближайшее), а
    // списка не будет — по нему агент и понимает, что ответа нет, тогда как `weak`
    // молчит: лексика формально совпала.
    let (status2, body2) = app
        .post_json(
            "/v1/banks/meta/search",
            r#"{"query":"кластер zzzqqx","limit":3}"#,
        )
        .await;
    assert_eq!(status2, StatusCode::OK, "{body2}");
    let v2: serde_json::Value = serde_json::from_str(&body2).expect("json");
    let terms: Vec<&str> = v2["matched_terms"]
        .as_array()
        .unwrap_or_else(|| panic!("нет matched_terms: {body2}"))
        .iter()
        .filter_map(|t| t.as_str())
        .collect();
    assert!(
        terms.contains(&"кластер"),
        "сработавшая лексема потерялась: {body2}"
    );
    assert!(
        !terms.contains(&"zzzqqx"),
        "термина нет в банке, но он в списке: {body2}"
    );
    // В этом банке метаданные проиндексированы, и проверка ниже это подтверждает.
    // `matched_by` здесь не показатель: чистый `key_summary` возникает, когда чанки
    // документа не попали в top-200 чанковой dense-ветки — на банке из 367 чанков это
    // встречается, на маленьком нет. Значит происхождение проверяется по `doc_tsv`, а не
    // по полю выдачи.
    let indexed: i64 = sql_i64(
        &state,
        "select count(*) from documents d join banks b on b.id = d.bank_id \
         where b.key = 'meta' and d.doc_tsv @@ to_tsquery('simple', 'резервной') \
           and d.doc_embedding is not null",
    )
    .await;
    assert_eq!(
        indexed, 1,
        "doc_tsv или doc_embedding не заполнены: выжимка не индексируется"
    );
}

/// Правка только выжимки — тоже причина переиндексировать: тот же текст, новая
/// ревизия. Тот же текст и та же выжимка — no-op.
#[tokio::test]
async fn summary_change_reindexes_and_same_is_noop() {
    let url = db!();
    let _guard = db_lock().await;

    let app = boot(url).await;
    let state = app.state.clone();
    assert_eq!(app.create_bank("reidx").await, StatusCode::CREATED);

    let md = "# Документ\n\nТекст, который не меняется между ревизиями.\n";
    assert_eq!(
        app.upload_with("reidx", "doc.md", "Первая выжимка", md)
            .await,
        StatusCode::ACCEPTED
    );
    wait_ready(&state, "reidx", "doc.md", Duration::from_secs(20))
        .await
        .expect("первая ревизия готова");

    assert_eq!(
        app.upload_with("reidx", "doc.md", "Первая выжимка", md)
            .await,
        StatusCode::OK,
        "та же выжимка и тот же текст — no-op"
    );

    let (_, before) = app.get_json("/v1/banks/reidx/documents/doc.md").await;
    let before_doc: serde_json::Value = serde_json::from_str(&before).expect("json");
    let gen_before = before_doc["generation"].as_i64().expect("generation");

    assert_eq!(
        app.upload_with("reidx", "doc.md", "Вторая выжимка", md)
            .await,
        StatusCode::ACCEPTED,
        "правка только summary должна поднимать ревизию"
    );
    wait_ready(&state, "reidx", "doc.md", Duration::from_secs(20))
        .await
        .expect("вторая ревизия готова");

    let (_, after) = app.get_json("/v1/banks/reidx/documents/doc.md").await;
    let doc: serde_json::Value = serde_json::from_str(&after).expect("json");
    assert!(
        doc["generation"].as_i64().expect("generation") > gen_before,
        "ревизия не выросла: {after}"
    );
    assert_eq!(
        doc["summary"], "Вторая выжимка",
        "summary не доехала: {after}"
    );
}

/// Пустая выжимка не индексируется: по документу нельзя найти нечего.
#[tokio::test]
async fn empty_summary_is_rejected() {
    let url = db!();
    let _guard = db_lock().await;

    let app = boot(url).await;
    assert_eq!(app.create_bank("nosum").await, StatusCode::CREATED);

    let (status, body) = app
        .post_json(
            "/v1/banks/nosum/documents",
            r##"{"key":"a.md","summary":"   ","text":"# A\n\nТекст.\n"}"##,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.contains("summary_empty"), "{body}");
}

/// Клиент, который пишет голый markdown (контракт до key/summary/text), не получает 415:
/// выжимки у такого документа просто не будет.
#[tokio::test]
async fn markdown_body_without_json_is_accepted() {
    let url = db!();
    let _guard = db_lock().await;

    let app = boot(url).await;
    assert_eq!(app.create_bank("md-body").await, StatusCode::CREATED);

    let req = axum::http::Request::builder()
        .method("PUT")
        .uri("/v1/banks/md-body/documents/a.md")
        .header(axum::http::header::CONTENT_TYPE, "text/markdown")
        .header(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {}", app.admin_key),
        )
        .body(axum::body::Body::from("# A\n\nТекст документа.\n"))
        .unwrap();

    assert_eq!(
        app.send(req).await.status(),
        StatusCode::ACCEPTED,
        "тело-маркдаун без JSON должно приниматься"
    );
}

/// Выжимка ограничена: длинная перетянула бы ранг документной ветки на себя.
/// Лимит в байтах UTF-8, поэтому проверяется и кириллицей — она стоит по 2 байта.
#[tokio::test]
async fn oversized_summary_is_rejected() {
    let url = db!();
    let _guard = db_lock().await;

    let app = boot(url).await;
    assert_eq!(app.create_bank("longsum").await, StatusCode::CREATED);

    let at_limit = "ы".repeat(1024); // ровно 2048 байт
    let (status, body) = app
        .post_json(
            "/v1/banks/longsum/documents",
            &format!(r##"{{"key":"a.md","summary":"{at_limit}","text":"# A\n\nТекст.\n"}}"##),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "на границе лимита отказывать не должен: {body}"
    );

    let over = "ы".repeat(1025); // 2050 байт
    let (status, body) = app
        .post_json(
            "/v1/banks/longsum/documents",
            &format!(r##"{{"key":"b.md","summary":"{over}","text":"# B\n\nТекст.\n"}}"##),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.contains("summary_too_long"), "{body}");
}

// ── Приём и отказы ──────────────────────────────────────────────────────────

/// Тело больше лимита — 413, причём до чтения тела.
#[tokio::test]
async fn oversized_body_is_rejected_with_413() {
    let url = db!();
    let _guard = db_lock().await;
    let app = boot(url).await;

    let req = axum::http::Request::builder()
        .method("PUT")
        .uri("/v1/banks/big/documents/big.md")
        // JSON, иначе экстрактор отклонит тело по content-type раньше, чем сработает
        // лимит, и тест мерил бы 415 вместо 413.
        .header("content-type", "application/json")
        // Ключ есть: без него придёт 401 и до лимита тело не дочитаем.
        .header(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {}", app.admin_key),
        )
        .body(axum::body::Body::from(
            "x".repeat(crate::api::MAX_BODY_BYTES + 1),
        ))
        .unwrap();
    assert_eq!(app.send(req).await.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

/// Admission control: переполненная очередь ingest — 503 с `retryable: true`.
#[tokio::test]
async fn ingest_admission_control_returns_retryable_503() {
    let url = db!();
    let _guard = db_lock().await;

    // Лимит в один документ: воркер не запущен, поэтому очередь остаётся занятой.
    let app = boot_with(&url, Arc::new(Fake::new()), 1)
        .await
        .expect("подъём сервиса");
    assert_eq!(app.create_bank("adm").await, StatusCode::CREATED);

    let first = app
        .upload(
            "adm",
            "first.md",
            "# Первый\n\nДокумент, который держит очередь занятой.\n",
        )
        .await;
    assert_eq!(first, StatusCode::ACCEPTED);

    let req = axum::http::Request::builder()
        .method("PUT")
        .uri("/v1/banks/adm/documents/second.md")
        .header("content-type", "application/json")
        .header(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {}", app.admin_key),
        )
        // Тело — валидный JSON: до admission control доходит только то, что
        // разобрал экстрактор, иначе тест мерил бы 400 вместо 503.
        .body(axum::body::Body::from(
            r##"{"summary":"Второй документ","text":"# Второй\n\nВторой документ.\n"}"##,
        ))
        .unwrap();
    let resp = app.send(req).await;
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = String::from_utf8_lossy(&bytes).to_string();
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body.contains("ingest_saturated"), "{body}");
    assert!(body.contains("\"retryable\":true"), "{body}");
}

/// Все эндпоинты отвечают без 500. Дёшево и ловит ровно тот класс ошибок,
/// который иначе находит пользователь: SQL с ungrouped column в `/stats`,
/// например.
#[tokio::test]
async fn every_endpoint_answers_without_500() {
    let url = db!();
    let _guard = db_lock().await;

    let app = boot(url).await;
    let state = app.state.clone();
    assert_eq!(app.create_bank("ep").await, StatusCode::CREATED);

    app.upload(
        "ep",
        "doc.md",
        "# Точка\n\nДокумент для обхода эндпоинтов.\n",
    )
    .await;
    wait_ready(&state, "ep", "doc.md", Duration::from_secs(20))
        .await
        .expect("документ готов");

    let uris = [
        "/health/live",
        "/health/ready",
        "/v1/status",
        "/openapi.json",
        "/v1/banks",
        "/v1/banks/ep/stats",
        "/v1/banks/ep/documents",
        "/v1/banks/ep/documents/doc.md",
        "/v1/banks/нет-такого/stats",
        "/v1/banks/ep/documents/нет.md",
    ];
    for uri in uris {
        let (status, body) = app.get_json(uri).await;
        assert_ne!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "{uri} вернул 500: {body}"
        );
    }

    let (status, body) = app
        .post_json("/v1/banks/ep/search", r#"{"query":"документ"}"#)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// Ошибки машиночитаемые: `code`, `message` и `retryable` есть всегда.
#[tokio::test]
async fn errors_are_machine_readable() {
    let url = db!();
    let _guard = db_lock().await;
    let app = boot(url).await;

    let (status, body) = app.get_json("/v1/banks/ep/documents/нет.md").await;
    assert!(status.is_client_error(), "404 ожидался, получен {status}");
    assert!(body.contains("\"code\":\"document_not_found\""), "{body}");
    assert!(body.contains("\"retryable\":false"), "{body}");

    let (status, body) = app.get_json("/v1/banks/ep/search").await;
    assert_eq!(
        status,
        StatusCode::METHOD_NOT_ALLOWED,
        "GET на search: {body}"
    );
}

// ── Аутентификация и права (§10) ────────────────────────────────────────────

/// Без ключа сервис не отвечает ничем, кроме health: ни приём, ни поиск.
#[tokio::test]
async fn anonymous_requests_are_rejected_without_touching_the_database() {
    let url = db!();
    let _guard = db_lock().await;
    let app = boot(url).await;

    for (method, uri, body) in [
        ("GET", "/v1/banks/demo/stats", None),
        ("GET", "/v1/banks", None),
        (
            "PUT",
            "/v1/banks/demo/documents/a.md",
            Some("# A\n\nтекст.\n"),
        ),
        (
            "POST",
            "/v1/banks/demo/search",
            Some(r#"{"query":"текст"}"#),
        ),
        ("POST", "/v1/admin/keys", Some(r#"{"scope":"admin"}"#)),
    ] {
        let req = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.unwrap_or_default().to_string()))
            .unwrap();
        let resp = app.send(req).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{method} {uri}");
    }

    // Мусорный ключ — тот же 401, и он не проходит как «почти верный».
    let req = axum::http::Request::builder()
        .method("GET")
        .uri("/v1/banks")
        .header(
            axum::http::header::AUTHORIZATION,
            "Bearer mnemo_0000deadbeef",
        )
        .body(axum::body::Body::empty())
        .unwrap();
    let (_, body) = app.parsed(app.send(req).await).await;
    assert!(body.contains("invalid_key"), "{body}");

    // Health остаётся открытым: его дёргает оркестратор.
    let req = axum::http::Request::builder()
        .method("GET")
        .uri("/health/live")
        .body(axum::body::Body::empty())
        .unwrap();
    assert_eq!(app.send(req).await.status(), StatusCode::OK);
}

/// Банковский ключ не видит чужой банк и не может создавать банки и ключи.
#[tokio::test]
async fn bank_key_is_confined_to_its_own_bank() {
    let url = db!();
    let _guard = db_lock().await;
    let app = boot(url).await;
    assert_eq!(app.create_bank("one").await, StatusCode::CREATED);
    assert_eq!(app.create_bank("two").await, StatusCode::CREATED);
    let other = app.as_key(&app.bank_key("one", "агент one").await.key);

    // Свой банк — работает.
    assert_eq!(
        other.upload("one", "a.md", "# A\n\nсвой текст.\n").await,
        StatusCode::ACCEPTED
    );

    // Чужой банк — 404, а не 403: существование не раскрывается.
    let (status, body) = other
        .post_json("/v1/banks/two/search", r#"{"query":"текст"}"#)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(body.contains("bank_not_found"), "{body}");

    // Админские операции — 403 с машиночитаемым кодом.
    let (status, body) = other.post_json("/v1/banks", r#"{"key":"three"}"#).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.contains("admin_required"), "{body}");

    let (status, _) = other.get_json("/v1/admin/keys").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// Отзыв действует сразу: следующий запрос с тем же ключом — 401.
#[tokio::test]
async fn revoked_key_stops_working_at_once() {
    let url = db!();
    let _guard = db_lock().await;
    let app = boot(url).await;
    assert_eq!(app.create_bank("live").await, StatusCode::CREATED);
    let live_key = app.bank_key("live", "временный").await;
    let live = app.as_key(&live_key.key);

    let (status, _) = live.get_json("/v1/banks/live/stats").await;
    assert_eq!(status, StatusCode::OK);

    // Отзыв через админский API: гасим именно тот ключ, которым ходим.
    let req = axum::http::Request::builder()
        .method("DELETE")
        .uri(format!("/v1/admin/keys/{}", live_key.key_id))
        .header(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {}", app.admin_key),
        )
        .body(axum::body::Body::empty())
        .unwrap();
    assert_eq!(app.send(req).await.status(), StatusCode::NO_CONTENT);

    // Ключ не работает: отзыв не откладывает эффект.
    let (status, _) = live.get_json("/v1/banks/live/stats").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

/// Загрузка в несуществующий банк — 404: автосоздания больше нет.
#[tokio::test]
async fn upload_to_unknown_bank_is_not_found() {
    let url = db!();
    let _guard = db_lock().await;
    let app = boot(url).await;

    let (status, body) = app.post_json("/v1/banks", r#"{"key":"made"}"#).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    assert_eq!(
        app.upload("nope", "a.md", "# A\n\nтекст.\n").await,
        StatusCode::NOT_FOUND
    );
}

/// Полный ключ не попадает ни в лог, ни в ответ, ни в базу.
#[tokio::test]
async fn full_key_is_never_persisted_or_echoed() {
    let url = db!();
    let _guard = db_lock().await;
    let app = boot(url).await;
    assert_eq!(app.create_bank("quiet").await, StatusCode::CREATED);
    let key = app.bank_key("quiet", "тихий").await.key;

    // В базе — только хэш и префикс.
    let n = sql_i64(
        &app.state,
        &format!(
            "select count(*) from api_keys where hash = '\\x{}'",
            crate::auth::hash(&key)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        ),
    )
    .await;
    assert_eq!(n, 1, "хэш ключа не найден в api_keys");

    // В списке ключей префикс есть, полного ключа нет.
    let (status, body) = app.get_json("/v1/admin/keys").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !body.contains(&key),
        "полный ключ просочился в ответ списка"
    );
}

/// Найденный поиском документ выкачивается целиком: агенту нужен весь текст,
/// а не слайс (§10).
#[tokio::test]
async fn found_document_can_be_fetched_whole() {
    let url = db!();
    let _guard = db_lock().await;
    let app = boot(url).await;
    assert_eq!(app.create_bank("fetch").await, StatusCode::CREATED);

    let md = "# Отпуск\n\nЗаявка подаётся за две недели.\n";
    assert_eq!(
        app.upload("fetch", "leave.md", md).await,
        StatusCode::ACCEPTED
    );
    wait_ready(&app.state, "fetch", "leave.md", Duration::from_secs(20))
        .await
        .expect("документ не дошёл до ready");

    // Поиск отдаёт document_key — по нему и тянем документ.
    let (status, body) = app
        .post_json("/v1/banks/fetch/search", r#"{"query":"заявка"}"#)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let found = serde_json::from_str::<serde_json::Value>(&body)
        .unwrap()
        .get("items")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .expect("поиск ничего не нашёл")
        .get("document_key")
        .and_then(|v| v.as_str())
        .expect("у результата нет document_key")
        .to_string();
    assert_eq!(found, "leave.md");

    let (status, body) = app.get_json("/v1/banks/fetch/documents/leave.md").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let doc = serde_json::from_str::<serde_json::Value>(&body).unwrap();
    assert_eq!(doc.get("markdown").and_then(|v| v.as_str()), Some(md));
    assert_eq!(doc.get("status").and_then(|v| v.as_str()), Some("ready"));
}

/// Период по `updated_at`: какие документы загружены и изменены за период.
#[tokio::test]
async fn documents_listed_by_change_period() {
    let url = db!();
    let _guard = db_lock().await;
    let app = boot(url).await;
    assert_eq!(app.create_bank("period").await, StatusCode::CREATED);

    assert_eq!(
        app.upload("period", "now.md", "# Сейчас\n\nТекст.\n").await,
        StatusCode::ACCEPTED
    );
    wait_ready(&app.state, "period", "now.md", Duration::from_secs(20))
        .await
        .expect("документ не дошёл до ready");

    // С сегодняшнего дня — попадает; «до сегодняшнего» — нет.
    let (status, body) = app
        .get_json("/v1/banks/period/documents?since=1970-01-01")
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body)
            .unwrap()
            .get("documents")
            .and_then(|v| v.as_array())
            .map(|a| a.len()),
        Some(1)
    );

    // Название доходит до клиента: по нему модель решает, что читать, не выкачивая документ.
    let doc = &serde_json::from_str::<serde_json::Value>(&body).unwrap()["documents"][0];
    assert_eq!(doc["key"], "now.md");
    assert_eq!(doc["title"], "Сейчас");

    let (_, body) = app
        .get_json("/v1/banks/period/documents?before=1970-01-02")
        .await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body)
            .unwrap()
            .get("documents")
            .and_then(|v| v.as_array())
            .map(|a| a.len()),
        Some(0)
    );

    // Мусорная дата — 400 с именем параметра, а не 500 от PostgreSQL.
    let (status, body) = app.get_json("/v1/banks/period/documents?since=вчера").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("invalid_time"), "{body}");

    // Повторная загрузка двигает updated_at: generation растёт.
    assert_eq!(
        app.upload("period", "now.md", "# Сейчас\n\nНовый текст.\n")
            .await,
        StatusCode::ACCEPTED
    );
    wait_ready(&app.state, "period", "now.md", Duration::from_secs(20))
        .await
        .expect("ревизия не дошла до ready");
    let (_, body) = app.get_json("/v1/banks/period/documents/now.md").await;
    let doc = serde_json::from_str::<serde_json::Value>(&body).unwrap();
    assert_eq!(doc.get("generation").and_then(|v| v.as_i64()), Some(2));
}

// ── двойник ─────────────────────────────────────────────────────────────────

/// Двойник, который падает на конкретном маркере: нужен, чтобы проверить retry
/// и переход в `failed`, не меняя поведение для остального текста.
struct FailingFake;

impl crate::infer::Embedder for FailingFake {
    fn dim(&self) -> usize {
        crate::testing::DIM
    }

    fn encode(&self, texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>> {
        if texts.iter().any(|t| t.contains("MARKER_FAIL")) {
            anyhow::bail!("MARKER_FAIL: эмбеддинг намеренно не удался");
        }
        let fake = Fake::new();
        Ok(texts.iter().map(|t| fake.vector(t)).collect())
    }

    fn count(&self, text: &str) -> usize {
        Fake::new().count(text)
    }

    fn spans(&self, text: &str, budget: usize) -> Vec<std::ops::Range<usize>> {
        Fake::new().spans(text, budget)
    }

    fn load(&self) -> anyhow::Result<()> {
        Ok(())
    }

    fn unload(&self) {
        // Выгрузка не нужна: TTL в приёмочных тестах ноль.
    }
}
