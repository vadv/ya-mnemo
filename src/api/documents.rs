//! Документы: запись (POST/PUT), список, состояние, outline, чтение и удаление.
//!
//! Запись асинхронная: markdown режется синхронно, чтобы непригодный документ
//! отклонился сразу, а эмбеддинги считает воркер.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use sha2::{Digest, Sha256};
use tokio_postgres::Row;
use utoipa::ToSchema;

use crate::chunk;
use crate::db;
use crate::error::ApiError;
use crate::obs;

use super::{fmt_ts, parse_ts, validate_key, ErrorBody};

// --------------------------------------------------------------------------
// Документы
// --------------------------------------------------------------------------

#[derive(serde::Serialize, ToSchema)]
pub(super) struct DocumentSummary {
    bank: String,
    key: String,
    /// Название: первая строка-заголовок. Пустое, если в markdown заголовка нет.
    title: String,
    status: String,
    generation: i32,
    active_generation: Option<i32>,
    bytes: i32,
    attempts: i32,
    last_error: Option<String>,
    /// Когда документ впервые принят.
    created_at: Option<String>,
    /// Когда последний раз менялся: у нетронутого документа совпадает с `created_at`.
    updated_at: Option<String>,
}

#[derive(serde::Serialize, ToSchema)]
pub(super) struct DocumentList {
    documents: Vec<DocumentSummary>,
}

#[derive(serde::Serialize, ToSchema)]
pub(super) struct DocumentState {
    bank: String,
    key: String,
    title: Option<String>,
    status: String,
    generation: i32,
    active_generation: Option<i32>,
    bytes: i32,
    content_hash: String,
    attempts: i32,
    chunks: i64,
    tokens: i64,
    next_attempt_at: Option<String>,
    lease_until: Option<String>,
    last_error: Option<String>,
    processed_at: Option<String>,
    updated_at: Option<String>,
    /// Исходный markdown целиком (§10): GET документа отдаёт и его.
    markdown: String,
    /// Поисковая выжимка: метаданные документа, а не его содержимое.
    summary: String,
}

/// Тело — JSON: ключ, поисковая выжимка и исходный markdown.
#[utoipa::path(
    post, path = "/v1/banks/{bank}/documents",
    params(("bank" = String, Path)),
    request_body = DocumentBody,
    responses(
        (status = 202, description = "принят в очередь"),
        (status = 200, description = "тот же content_hash и summary: очередь не тронута"),
        (status = 422, body = ErrorBody)
    )
)]
pub(super) async fn post_document(
    State(s): State<Arc<crate::service::AppState>>,
    id: axum::extract::Extension<crate::auth::Identity>,
    Path(bank): Path<String>,
    headers: axum::http::HeaderMap,
    body: String,
) -> Result<impl IntoResponse, ApiError> {
    // Голый markdown (контракт до key/summary/text) не ломаем: ключ у него в заголовке.
    if !is_json_body(&headers) {
        let key = headers
            .get("x-document-key")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| {
                ApiError::BadRequest(
                    "missing_document_key",
                    "нужен заголовок X-Document-Key".into(),
                )
            })?
            .to_string();
        return ingest_document(s, &id, bank, key, None, body).await;
    }
    let body: DocumentBody =
        serde_json::from_str(&body).map_err(|e| ApiError::BadRequest("bad_json", e.to_string()))?;
    let key = body
        .key
        .clone()
        .ok_or_else(|| ApiError::Unprocessable("missing_key", "в теле нужен key".into()))?;
    ingest_document(s, &id, bank, key, Some(body.summary), body.text).await
}

/// Тело — JSON с выжимкой и текстом; ключ берётся из пути. Голый markdown тоже принимается.
#[utoipa::path(
    put, path = "/v1/banks/{bank}/documents/{key}",
    params(("bank" = String, Path), ("key" = String, Path)),
    request_body = DocumentBody,
    responses(
        (status = 202, description = "принят в очередь"),
        (status = 200, description = "тот же content_hash и summary: очередь не тронута"),
        (status = 422, body = ErrorBody)
    )
)]
pub(super) async fn put_document(
    State(s): State<Arc<crate::service::AppState>>,
    id: axum::extract::Extension<crate::auth::Identity>,
    Path((bank, key)): Path<(String, String)>,
    headers: axum::http::HeaderMap,
    body: String,
) -> Result<impl IntoResponse, ApiError> {
    if !is_json_body(&headers) {
        return ingest_document(s, &id, bank, key, None, body).await;
    }
    let body: DocumentBody =
        serde_json::from_str(&body).map_err(|e| ApiError::BadRequest("bad_json", e.to_string()))?;
    ingest_document(s, &id, bank, key, Some(body.summary), body.text).await
}

/// JSON или старое тело-маркдаун: клиентов с голым markdown не отклоняем 415.
fn is_json_body(headers: &axum::http::HeaderMap) -> bool {
    headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"))
}

/// Тело записи документа.
///
/// `summary` обязательна: по ней документ находят, когда в `text` нет ни одного
/// термина запроса. Пишет её агент, который сохраняет документ, — сервис LLM не зовёт.
#[derive(serde::Deserialize, ToSchema)]
pub(super) struct DocumentBody {
    /// Ключ документа. В PUT он берётся из пути и здесь не нужен.
    #[serde(default)]
    key: Option<String>,
    /// Поисковая выжимка: предмет документа, решения, идентификаторы.
    summary: String,
    /// Исходный markdown.
    text: String,
}

/// Максимум выжимки (§12): это подсказка для поиска, а не второй экземпляр
/// документа. Длинная `summary` перетянула бы ранг документной ветки на себя.
const MAX_SUMMARY_BYTES: usize = 2 * 1024;

/// Поисковые теги из ключа: lowercase, суффикс `.md` отброшен, `/`, `-` и `_`
/// — разделители. Сохраняются и исходный slug, и его части: составные формы
/// нужны dense-ветке, атомарные — FTS.
fn key_tags(key: &str) -> Vec<String> {
    let slug = key.trim().to_lowercase();
    let slug = slug.strip_suffix(".md").unwrap_or(&slug);
    let mut out: Vec<String> = Vec::new();
    let push = |v: &str, out: &mut Vec<String>| {
        if !v.is_empty() && !out.iter().any(|e| e == v) {
            out.push(v.to_string());
        }
    };
    for segment in slug.split('/') {
        // Составная форма уровня: её печатают в запросе целиком, и dense-ветке
        // нужно видеть её как одну строку. Крайние разделители обрезаны: «-_b»
        // — не форма, а тот же «b».
        let segment = segment.trim_matches(['-', '_']);
        if segment.is_empty() {
            continue;
        }
        push(segment, &mut out);
        let atoms: Vec<&str> = segment
            .split(['-', '_'])
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .collect();
        for a in &atoms {
            push(a, &mut out);
        }
        // Даты ищут целиком: «2026-10-22» — один термин, а не три числа.
        let mut run: Vec<&str> = Vec::new();
        for a in &atoms {
            if a.chars().all(|c| c.is_ascii_digit()) {
                run.push(a);
            } else if run.len() > 1 {
                push(&run.join("-"), &mut out);
                run.clear();
            } else {
                run.clear();
            }
        }
        if run.len() > 1 {
            push(&run.join("-"), &mut out);
        }
    }
    out
}

/// Retrieval-текст документа: то, по чему он ищется, кроме чанков.
fn retrieval_text(key: &str, summary: &str) -> String {
    format!("{}\n{}", key_tags(key).join(" "), summary.trim())
}

/// Общая ветка POST и PUT: валидация → синхронная нарезка → постановка в очередь.
pub(super) async fn ingest_document(
    s: Arc<crate::service::AppState>,
    id: &crate::auth::Identity,
    bank: String,
    key: String,
    summary: Option<String>,
    text: String,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let t = obs::start("api_ingest_document");
    // Проверка прав до нарезки: чужой банк не должен доходить до CPU-работы.
    id.require_bank(&bank)?;
    validate_key(&bank, "bank")?;
    validate_key(&key, "key")?;

    // Выжимки нет, когда клиент прислал голый markdown: чанковая ветка по такому документу
    // работает, документная — спит. Отказ был бы регрессией для старых клиентов.
    let summary = match summary {
        Some(s) if s.trim().is_empty() => {
            return Err(ApiError::Unprocessable(
                "summary_empty",
                "пустая summary не индексируется: по документу нельзя найти нечего".into(),
            ))
        }
        Some(s) if s.len() > MAX_SUMMARY_BYTES => {
            return Err(ApiError::Unprocessable(
                "summary_too_long",
                format!("summary длинше {MAX_SUMMARY_BYTES} байт"),
            ))
        }
        other => other.unwrap_or_default(),
    };
    if text.trim().is_empty() {
        return Err(ApiError::Unprocessable(
            "document_empty",
            "пустой или состоящий из пробелов markdown не индексируется".into(),
        ));
    }
    // Нарезка синхронная именно затем, чтобы непригодный документ ушёл 4xx здесь,
    // а не сгорал в очереди. Счётчик токенов уже загруженной модели.
    let chunks = chunk::chunk_markdown(
        &text,
        &|v| s.count_tokens(v),
        &|v, b| s.line_spans(v, b),
        s.min_tokens(),
        s.max_tokens(),
    );
    if chunks.is_empty() {
        return Err(ApiError::Unprocessable(
            "document_empty",
            "нарезка дала ноль чанков".into(),
        ));
    }
    if let Some(c) = chunks.iter().find(|c| c.tokens > s.max_tokens()) {
        return Err(ApiError::Unprocessable(
            "document_too_long",
            format!(
                "чанк на {} токенов не укладывается в лимит {} даже после разрыва",
                c.tokens,
                s.max_tokens()
            ),
        ));
    }

    let hash = format!("{:x}", Sha256::digest(text.as_bytes()));
    let title = text
        .lines()
        .find(|l| l.starts_with('#'))
        .map(|l| l.trim_start_matches('#').trim().to_string());
    let tokens: usize = chunks.iter().map(|c| c.tokens).sum();
    let retrieval = retrieval_text(&key, summary.trim());

    let client = &mut s.client().await?;
    admission_control(client, s.max_pending_documents()).await?;

    // Тот же контент уже лежит готовой ревизией — очередь не засоряем (§9 шаг 4).
    // Банк создаёт админ (§10): загрузка в несуществующий — 404.
    if !db::bank_exists(client, &bank).await? {
        return Err(ApiError::NotFound(
            "bank_not_found",
            format!("банк {bank} не найден; создайте его админским ключом"),
        ));
    }

    // Тот же контент и та же выжимка уже готовы — очередь не засоряем (§9 шаг 4).
    // Правка только `summary` при том же тексте — тоже причина переиндексировать.
    if db::ready_state(client, &bank, &key)
        .await?
        .is_some_and(|(h, s)| h == hash && s == summary.trim())
    {
        t.ok();
        // 200, а не 202: документ не принят в очередь, ждать нечего.
        return Ok((
            StatusCode::OK,
            Json(serde_json::json!({
                "bank": bank, "key": key, "status": "ready", "unchanged": true,
            })),
        ));
    }

    let dref = db::begin_document(
        client,
        &db::NewDocument {
            bank: &bank,
            key: &key,
            markdown: &text,
            title: title.as_deref().unwrap_or(""),
            bytes: text.len(),
            content_hash: &hash,
            summary: summary.trim(),
            retrieval: &retrieval,
        },
    )
    .await?;

    tracing::info!(
        bank = %bank,
        key = %key,
        document_id = dref.document_id,
        generation = dref.generation,
        bytes = text.len(),
        chunks = chunks.len(),
        tokens,
        "документ принят в очередь"
    );
    t.ok();
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({
            "bank": bank,
            "key": key,
            "document_id": dref.document_id,
            "generation": dref.generation,
            "status": "pending",
            "unchanged": false,
        })),
    ))
}

/// Admission control (§13): при переполнении очереди отвечаем сразу, чтобы не
/// копить неограниченную очередь запросов внутри процесса.
pub(super) async fn admission_control(
    client: &mut tokio_postgres::Client,
    limit: i64,
) -> Result<(), ApiError> {
    let pending: i64 = client
        .query_one(
            "select count(*) from documents where status in ('pending','processing')",
            &[],
        )
        .await?
        .get(0);
    if pending >= limit {
        return Err(ApiError::Saturated(
            "ingest_saturated",
            format!("в очереди {pending} документов при лимите {limit}"),
        ));
    }
    Ok(())
}

#[derive(serde::Deserialize)]
pub(super) struct ListQuery {
    status: Option<String>,
    /// Начало периода изменения: RFC3339 или просто дата, `2026-01-31`.
    since: Option<String>,
    /// Конец периода включительно; `before` без `since` не имеет смысла.
    before: Option<String>,
    #[serde(default = "default_limit")]
    limit: i64,
}

fn default_limit() -> i64 {
    100
}

/// Диагностический список: `status=failed` нужен, чтобы найти отбракованное.
#[utoipa::path(
    get, path = "/v1/banks/{bank}/documents",
    params(("bank" = String, Path), ("status" = Option<String>, Query), ("limit" = Option<i64>, Query)),
    responses((status = 200, body = DocumentList), (status = 404, body = ErrorBody))
)]
pub(super) async fn list_documents(
    State(s): State<Arc<crate::service::AppState>>,
    id: axum::extract::Extension<crate::auth::Identity>,
    Path(bank): Path<String>,
    Query(q): Query<ListQuery>,
) -> Result<Json<DocumentList>, ApiError> {
    id.require_bank(&bank)?;

    let limit = q.limit.clamp(1, 1000);
    let client = &mut s.client().await?;

    // Период по `updated_at`: при первой загрузке оно равно `created_at`,
    // поэтому один фильтр покрывает и «загруженные за период», и
    // «изменённые за период». История ревизий не нужна: наложения
    // обновлений не разбираем.
    let (since, before) = match (&q.since, &q.before) {
        (Some(s), Some(b)) => (Some(parse_ts(s, "since")?), Some(parse_ts(b, "before")?)),
        (Some(s), None) => (Some(parse_ts(s, "since")?), None),
        // «Всё, что изменено до даты» — тоже осмысленный запрос.
        (None, Some(b)) => (None, Some(parse_ts(b, "before")?)),
        (None, None) => (None, None),
    };

    let rows = client
        .query(
            "select d.*, b.key as bank_key from documents d join banks b on b.id = d.bank_id
             where b.key = $1
               and ($3::text is null or d.status = $3)
               and ($4::timestamptz is null or d.updated_at >= $4)
               and ($5::timestamptz is null or d.updated_at < $5)
             -- последние изменения сверху: это и есть «последние документы»
             order by d.updated_at desc, d.id desc limit $2",
            &[&bank, &limit, &q.status, &since, &before],
        )
        .await?;
    Ok(Json(DocumentList {
        documents: rows.iter().map(document_summary).collect(),
    }))
}

fn document_summary(r: &Row) -> DocumentSummary {
    DocumentSummary {
        bank: r.get("bank_key"),
        key: r.get("key"),
        title: r.get("title"),
        status: r.get("status"),
        generation: r.get("generation"),
        active_generation: r.get("active_generation"),
        bytes: r.get("bytes"),
        attempts: r.get("attempts"),
        last_error: r.get("last_error"),
        created_at: fmt_ts(r.get("created_at")),
        updated_at: fmt_ts(r.get("updated_at")),
    }
}

/// Очертания документа: заголовки с номерами чанков. Нужны, чтобы прочитать
/// один раздел, а не тянуть в контекст весь файл по 24k за вызов.
#[derive(serde::Serialize, ToSchema)]
pub(super) struct Outline {
    bank: String,
    key: String,
    title: String,
    status: String,
    updated_at: Option<String>,
    chunks: Vec<OutlineChunk>,
}

#[derive(serde::Serialize, ToSchema)]
pub(super) struct OutlineChunk {
    chunk_no: i32,
    /// Путь заголовков до чанка: где он лежит в документе.
    section: String,
    tokens: i32,
    /// Первое предложение: по нему решают, открывать ли чанк.
    preview: String,
}

#[utoipa::path(
    get, path = "/v1/banks/{bank}/outline/{key}",
    params(("bank" = String, Path), ("key" = String, Path)),
    responses((status = 200, body = Outline), (status = 404, body = ErrorBody))
)]
pub(super) async fn outline(
    State(s): State<Arc<crate::service::AppState>>,
    id: axum::extract::Extension<crate::auth::Identity>,
    Path((bank, key)): Path<(String, String)>,
) -> Result<Json<Outline>, ApiError> {
    id.require_bank(&bank)?;
    let client = &mut s.client().await?;
    let doc = client
        .query_opt(
            "select d.key, d.title, d.status, d.updated_at
               from documents d join banks b on b.id = d.bank_id
              where b.key = $1 and d.key = $2",
            &[&bank, &key],
        )
        .await?;
    let Some(doc) = doc else {
        return Err(ApiError::NotFound(
            "document_not_found",
            format!("документ {bank}/{key} не найден"),
        ));
    };
    let rows = client
        .query(
            // Первая строка чанка — breadcrumb заголовков, и он уже в section:
            // превью берём со второй, иначе оно дублирует раздел.
            r"select c.chunk_no, c.heading_path, c.tokens,
                      left(regexp_replace(c.plain, '^[^\n]*\n', '', 'g'), 80) as preview
                 from chunks c
                 join documents d on d.id = c.document_id
                        and d.active_generation = c.generation
                 join banks b     on b.id = d.bank_id
                where b.key = $1 and d.key = $2
                order by c.chunk_no",
            &[&bank, &key],
        )
        .await?;
    Ok(Json(Outline {
        bank,
        key: doc.get("key"),
        title: doc.get("title"),
        status: doc.get("status"),
        updated_at: fmt_ts(doc.get("updated_at")),
        chunks: rows
            .iter()
            .map(|r| OutlineChunk {
                chunk_no: r.get("chunk_no"),
                section: r.get("heading_path"),
                tokens: r.get("tokens"),
                preview: r.get("preview"),
            })
            .collect(),
    }))
}

#[utoipa::path(
    get, path = "/v1/banks/{bank}/documents/{key}",
    params(("bank" = String, Path), ("key" = String, Path)),
    responses((status = 200, body = DocumentState), (status = 404, body = ErrorBody))
)]
pub(super) async fn get_document(
    State(s): State<Arc<crate::service::AppState>>,
    id: axum::extract::Extension<crate::auth::Identity>,
    Path((bank, key)): Path<(String, String)>,
) -> Result<Json<DocumentState>, ApiError> {
    id.require_bank(&bank)?;

    let client = &mut s.client().await?;
    let row = client
        .query_opt(
            "select d.*, b.key as bank_key,
                    coalesce((select count(*) from chunks c
                              where c.document_id = d.id and c.generation = d.active_generation), 0) as chunks,
                    coalesce((select sum(c.tokens) from chunks c
                              where c.document_id = d.id and c.generation = d.active_generation), 0)::bigint as tokens
             from documents d join banks b on b.id = d.bank_id
             where b.key = $1 and d.key = $2",
            &[&bank, &key],
        )
        .await?;
    let Some(row) = row else {
        return Err(ApiError::NotFound(
            "document_not_found",
            format!("документ {bank}/{key} не найден"),
        ));
    };
    Ok(Json(DocumentState {
        bank: row.get("bank_key"),
        key: row.get("key"),
        title: row.get("title"),
        status: row.get("status"),
        generation: row.get("generation"),
        active_generation: row.get("active_generation"),
        bytes: row.get("bytes"),
        content_hash: row.get("content_hash"),
        attempts: row.get("attempts"),
        chunks: row.get("chunks"),
        tokens: row.get("tokens"),
        next_attempt_at: fmt_ts(row.get("next_attempt_at")),
        lease_until: fmt_ts(row.get("lease_until")),
        last_error: row.get("last_error"),
        processed_at: fmt_ts(row.get("processed_at")),
        updated_at: fmt_ts(row.get("updated_at")),
        markdown: row.get("markdown"),
        summary: row.get("summary"),
    }))
}

#[utoipa::path(
    delete, path = "/v1/banks/{bank}/documents/{key}",
    params(("bank" = String, Path), ("key" = String, Path)),
    responses((status = 204, description = "удалён"), (status = 404, body = ErrorBody))
)]
pub(super) async fn delete_document(
    State(s): State<Arc<crate::service::AppState>>,
    id: axum::extract::Extension<crate::auth::Identity>,
    Path((bank, key)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    id.require_bank(&bank)?;

    let client = &mut s.client().await?;
    if db::delete_document(client, &bank, &key).await? {
        tracing::info!(bank = %bank, key = %key, "документ удалён");
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::NotFound(
            "document_not_found",
            format!("документ {bank}/{key} не найден"),
        ))
    }
}

/// `GET /v1/status` — форма из §11. Очередь считается SQL-запросом к
/// PostgreSQL, а не in-memory счётчиком.
#[derive(serde::Serialize, ToSchema)]
pub(super) struct ServiceStatus {
    version: String,
    state: String,
    uptime_secs: u64,
    ready: bool,
    cpu_threads: usize,
    embed_batch_size: usize,
    document_concurrency: usize,
    inference_concurrency: usize,
    model: ModelState,
    db_pool: DbPoolStatus,
    inference_queue: InferenceQueueStatus,
    postgres_queue: PostgresQueueStatus,
}

#[derive(serde::Serialize, ToSchema)]
struct ModelState {
    /// `loading | loaded | unloaded | failed` (§11).
    state: String,
    last_used_at: Option<String>,
    loads_total: u64,
    unloads_total: u64,
}

#[derive(serde::Serialize, ToSchema)]
struct DbPoolStatus {
    in_use: usize,
    idle: usize,
    max: usize,
}

#[derive(serde::Serialize, ToSchema)]
struct InferenceQueueStatus {
    depth: u64,
    oldest_wait_ms: u64,
}

#[derive(serde::Serialize, ToSchema)]
struct PostgresQueueStatus {
    /// Ожидает обработки, включая отложенные retry.
    pending: i64,
    /// Можно забрать прямо сейчас.
    available: i64,
    processing: i64,
    failed: i64,
    oldest_pending_at: Option<String>,
}

#[utoipa::path(get, path = "/v1/status", responses((status = 200, body = ServiceStatus)))]
pub(super) async fn status(
    id: axum::extract::Extension<crate::auth::Identity>,
    State(s): State<Arc<crate::service::AppState>>,
) -> Result<Json<ServiceStatus>, ApiError> {
    id.require_admin()?;

    let t = obs::start("api_status");
    let client = &mut s.client().await?;
    let row = client
        .query_one(
            "select count(*) filter (where d.status in ('pending','processing')) as pending,
                    count(*) filter (where d.status = 'failed')                  as failed,
                    count(*) filter (where d.status = 'processing')              as processing,
                    count(*) filter (where d.status = 'pending'
                                       and (d.next_attempt_at is null
                                            or d.next_attempt_at <= now()))     as available,
                    min(d.next_attempt_at) filter (where d.status = 'pending')   as oldest_pending_at
             from documents d",
            &[],
        )
        .await?;
    let pool = s.db.status();
    let infer = &s.infer;
    let model_state = if infer.model_loaded() {
        "loaded"
    } else {
        "unloaded"
    };
    t.ok();
    Ok(Json(ServiceStatus {
        version: env!("CARGO_PKG_VERSION").into(),
        state: if s.is_ready() { "ready" } else { "starting" }.into(),
        uptime_secs: s.uptime_secs(),
        ready: s.is_ready(),
        cpu_threads: s.cpu_threads(),
        embed_batch_size: s.embed_batch_size(),
        document_concurrency: 1,
        inference_concurrency: 1,
        model: ModelState {
            state: model_state.into(),
            last_used_at: infer.last_used_epoch_ms().map(fmt_epoch_ms),
            loads_total: infer.loads_total(),
            unloads_total: infer.unloads_total(),
        },
        db_pool: DbPoolStatus {
            in_use: pool.size.saturating_sub(pool.available),
            idle: pool.available,
            max: pool.max_size,
        },
        inference_queue: InferenceQueueStatus {
            depth: infer.queue_depth(),
            oldest_wait_ms: infer.oldest_wait_ms(),
        },
        postgres_queue: PostgresQueueStatus {
            pending: row.get("pending"),
            available: row.get("available"),
            processing: row.get("processing"),
            failed: row.get("failed"),
            oldest_pending_at: fmt_ts(row.get("oldest_pending_at")),
        },
    }))
}

/// Метка Epoch в milliseconds → тот же формат, что у полей времени из БД.
fn fmt_epoch_ms(ms: u64) -> String {
    match time::OffsetDateTime::from_unix_timestamp((ms / 1000) as i64) {
        Ok(d) => fmt_ts(Some(d)).unwrap_or_else(|| ms.to_string()),
        Err(_) => ms.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Набор тегов из примера спеки: и составные формы, и атомарные части.
    #[test]
    fn tags_from_key_keep_slug_and_parts() {
        let tags = key_tags("stand/ADPGC-backup-handoff-2026-10-22.md");
        for want in [
            "stand",
            "adpgc-backup-handoff-2026-10-22",
            "adpgc",
            "backup",
            "handoff",
            "2026-10-22",
            "2026",
            "10",
            "22",
        ] {
            assert!(tags.iter().any(|t| t == want), "{want} нет в {tags:?}");
        }
        // Слэш — разделитель, а не часть тега; дублей нет.
        assert!(!tags.iter().any(|t| t.contains('/')));
        let mut sorted = tags.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), tags.len(), "в тегах есть дубли: {tags:?}");
    }

    /// Пустые части отбрасываются: ключ вида `a//b-` не даёт пустых тегов.
    #[test]
    fn tags_drop_empty_parts() {
        assert_eq!(key_tags("a/-_b"), vec!["a", "b"]);
    }

    /// Retrieval-текст — теги, перевод строки, выжимка. По нему считаются
    /// doc_tsv и doc_embedding, поэтому порядок фиксирован.
    #[test]
    fn retrieval_text_is_tags_then_summary() {
        assert_eq!(
            retrieval_text("stand/adpgc.md", "  Настройка ADPG. "),
            "stand adpgc\nНастройка ADPG."
        );
    }
}
