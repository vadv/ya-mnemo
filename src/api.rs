//! HTTP API: банки, документы, диагностика и OpenAPI (§10 architecture.md).
//!
//! Запись документа намеренно асинхронная: запрос валидирует и режет markdown
//! синхронно, чтобы непригодный документ отклонился сразу, а эмбеддинги считаются
//! воркером. Ответ 202 значит «принято», а не «проиндексировано».

use std::sync::Arc;

use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use sha2::{Digest, Sha256};
use tokio_postgres::Row;
use utoipa::{OpenApi, ToSchema};

use crate::chunk;
use crate::db;
use crate::error::ApiError;
use crate::obs;

/// Жёсткий лимит тела запроса (§12). Ограничивается до чтения в память.
pub const MAX_BODY_BYTES: usize = 10 * 1024 * 1024;
/// Ключ документа/банка: непрозрачная строка, но не бесконечная.
pub const MAX_KEY_BYTES: usize = 1024;

#[derive(OpenApi)]
#[openapi(
    paths(
        list_banks,
        create_bank,
        post_document,
        put_document,
        list_documents,
        get_document,
        delete_document,
        bank_stats,
        status,
        search,
        delete_bank,
        create_key,
        list_keys,
        revoke_key,
    ),
    components(schemas(
        CreateKeyRequest,
        KeyRow,
        BankList,
        BankStats,
        DocumentList,
        DocumentState,
        DocumentSummary,
        Outline,
        OutlineChunk,
        SearchResponse,
        SearchItem,
        ServiceStatus,
        ErrorBody
    ))
)]
struct ApiDoc;

#[derive(serde::Serialize, ToSchema)]
struct ErrorBody {
    code: String,
    message: String,
    retryable: bool,
}

pub fn router(state: Arc<super::service::AppState>) -> Router<()> {
    // Состояние объявлено в типе роутера: обработчики берут State<Arc<AppState>>,
    // а Router::new() по умолчанию — это Router<()>.
    use axum::middleware;

    // Открытые пути: их дёргает оркестратор и никто, кроме него.
    let public: Router<Arc<super::service::AppState>> = Router::new()
        .route("/health/live", get(live))
        .route("/health/ready", get(ready))
        .route("/openapi.json", get(openapi));

    // Всё остальное — под ключом (§10). Аутентификация ставится внутри observe,
    // чтобы 401 тоже попадал в лог, и до обработчика: PUT синхронно режет
    // markdown, поэтому без ключа это был бы бесплатный CPU-DoS.
    let protected: Router<Arc<super::service::AppState>> = Router::new()
        .route("/v1/status", get(status))
        .route("/v1/banks", get(list_banks).post(create_bank))
        .route("/v1/banks/{bank}", delete(delete_bank))
        .route("/v1/admin/keys", get(list_keys).post(create_key))
        .route("/v1/admin/keys/{id}", delete(revoke_key))
        .route("/v1/banks/{bank}/stats", get(bank_stats))
        .route("/v1/banks/{bank}/search", post(search))
        .route("/v1/banks/{bank}/outline/{*key}", get(outline))
        .route(
            "/v1/banks/{bank}/documents",
            get(list_documents).post(post_document),
        )
        .route(
            "/v1/banks/{bank}/documents/{*key}",
            get(get_document).put(put_document).delete(delete_document),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            crate::auth::authenticate,
        ));

    let r: Router<Arc<super::service::AppState>> = Router::new()
        .merge(public)
        .merge(protected)
        // Тело ограничено до чтения, иначе один большой PUT положит процесс.
        .layer(tower_http::limit::RequestBodyLimitLayer::new(
            MAX_BODY_BYTES,
        ))
        // observe — внешний слой: он видит и 413, и 401.
        .layer(middleware::from_fn_with_state(state.clone(), observe));
    r.with_state(state)
}

async fn live() -> StatusCode {
    StatusCode::OK
}

async fn ready(State(s): State<Arc<super::service::AppState>>) -> Response {
    if s.is_ready() {
        (StatusCode::OK, "ready").into_response()
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "loading").into_response()
    }
}

async fn openapi() -> Json<serde_json::Value> {
    let mut doc = serde_json::to_value(ApiDoc::openapi()).expect("OpenAPI строится");
    // Bearer-ключ объявляется здесь, а не в макросе: /health/* в спеку не
    // входят, поэтому под схему попадают все перечисленные пути (§10).
    doc["components"]["securitySchemes"] = serde_json::json!({
        "bearer_auth": {
            "type": "http",
            "scheme": "bearer",
            "description": "Ключ API: admin или bank. Выдаётся `mnemo admin create-key`.",
        }
    });
    doc["security"] = serde_json::json!([{"bearer_auth": []}]);
    Json(doc)
}

/// Request id, маршрут, статус и длительность — на каждый запрос (§11).
async fn observe(
    State(s): State<Arc<super::service::AppState>>,
    req: Request,
    next: axum::middleware::Next,
) -> Response {
    let id = s.next_request_id();
    let method = req.method().clone();
    let route = req.uri().path().to_string();
    let t0 = std::time::Instant::now();

    // Отсекаем по объявленной длине до чтения тела: и memory safety, и свой
    // машиночитаемый 413 вместо текстового от слоя ограничения.
    if let Some(len) = req
        .headers()
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok())
    {
        if len > MAX_BODY_BYTES {
            tracing::warn!(request_id = %id, method = %method, route = %route, status = 413, latency_ms = 0, content_length = len, "запрос");
            return ApiError::TooLargeBody(len).into_response();
        }
    }

    let mut res = next.run(req).await;
    res.headers_mut()
        .insert("x-request-id", id.parse().unwrap());
    let status = res.status();
    let latency_ms = t0.elapsed().as_millis() as u64;
    // 5xx — проблема сервиса, 4xx — проблема клиента: по уровню фильтруется в логе.
    if status.is_server_error() {
        tracing::error!(request_id = %id, method = %method, route = %route, status = status.as_u16(), latency_ms, "запрос");
    } else if status.is_client_error() {
        tracing::warn!(request_id = %id, method = %method, route = %route, status = status.as_u16(), latency_ms, "запрос");
    } else {
        tracing::info!(request_id = %id, method = %method, route = %route, status = status.as_u16(), latency_ms, "запрос");
    }
    res
}

// --------------------------------------------------------------------------
// Банки
// --------------------------------------------------------------------------

#[derive(serde::Serialize, ToSchema)]
struct BankSummary {
    key: String,
    ready_documents: i64,
    queued_documents: i64,
    failed_documents: i64,
    chunks: i64,
    tokens: i64,
}

#[derive(serde::Serialize, ToSchema)]
struct BankList {
    banks: Vec<BankSummary>,
}

#[utoipa::path(get, path = "/v1/banks", responses((status = 200, body = BankList)))]
async fn list_banks(
    id: axum::extract::Extension<crate::auth::Identity>,
    State(s): State<Arc<super::service::AppState>>,
) -> Result<Json<BankList>, ApiError> {
    id.require_admin()?;

    let t = obs::start("api_list_banks");
    let client = &mut s.client().await?;
    let rows = client
        .query(
            "select b.key,
                    count(d.*) filter (where d.status = 'ready')                  as ready_docs,
                    count(d.*) filter (where d.status in ('pending','processing')) as queued_docs,
                    count(d.*) filter (where d.status = 'failed')                  as failed_docs,
                    coalesce(sum(c.tokens) filter (where d.active_generation = c.generation), 0)::bigint as tokens,
                    count(c.*) filter (where d.active_generation = c.generation)  as chunks
             from banks b
             left join documents d on d.bank_id = b.id
             left join chunks c    on c.document_id = d.id
             group by b.key order by b.key",
            &[],
        )
        .await?;
    t.ok();
    Ok(Json(BankList {
        banks: rows
            .iter()
            .map(|r| BankSummary {
                key: r.get("key"),
                ready_documents: r.get("ready_docs"),
                queued_documents: r.get("queued_docs"),
                failed_documents: r.get("failed_docs"),
                chunks: r.get("chunks"),
                tokens: r.get("tokens"),
            })
            .collect(),
    }))
}

/// Тело: `{ "key": "имя банка" }`. Повторный вызов с тем же ключом — не ошибка,
/// а 200: клиенту не нужно гадать, создал он банк или нет.
#[utoipa::path(
    post, path = "/v1/banks",
    request_body(content = serde_json::Value, content_type = "application/json"),
    responses((status = 201, description = "создан"), (status = 200, description = "уже существует"))
)]
async fn create_bank(
    id: axum::extract::Extension<crate::auth::Identity>,
    State(s): State<Arc<super::service::AppState>>,
    Json(body): Json<serde_json::Value>,
) -> Result<impl IntoResponse, ApiError> {
    id.require_admin()?;

    let key = body
        .get("key")
        .and_then(|v| v.as_str())
        .filter(|k| !k.trim().is_empty())
        .ok_or_else(|| ApiError::BadRequest("invalid_bank_key", "нужен непустой key".into()))?
        .to_string();
    validate_key(&key, "key")?;

    let t = obs::start("api_create_bank");
    let client = &mut s.client().await?;
    let row = client
        .query_one(
            "insert into banks (key) values ($1)
             on conflict (key) do update set key = excluded.key
             returning id, (xmax = 0) as created",
            &[&key],
        )
        .await?;
    t.ok();
    let created = row.get::<_, bool>(1);
    tracing::info!(bank = %key, id = row.get::<_, i64>(0), created, "банк");
    Ok((
        if created {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        Json(serde_json::json!({ "key": key })),
    ))
}

/// Статистика банка в форме §11: `pending` включает отложенные retry,
/// `available` — то, что можно забрать прямо сейчас.
#[derive(serde::Serialize, ToSchema)]
struct BankStats {
    bank: String,
    documents: BankDocCounts,
    active_chunks: i64,
    active_tokens: i64,
    oldest_pending_at: Option<String>,
    last_processed_at: Option<String>,
}

#[derive(serde::Serialize, ToSchema)]
struct BankDocCounts {
    total: i64,
    ready: i64,
    pending: i64,
    available: i64,
    processing: i64,
    failed: i64,
}

#[utoipa::path(
    get, path = "/v1/banks/{bank}/stats",
    params(("bank" = String, Path, description = "ключ банка")),
    responses((status = 200, body = BankStats), (status = 404, body = ErrorBody))
)]
async fn bank_stats(
    State(s): State<Arc<super::service::AppState>>,
    id: axum::extract::Extension<crate::auth::Identity>,
    Path(bank): Path<String>,
) -> Result<Json<BankStats>, ApiError> {
    id.require_bank(&bank)?;

    let t = obs::start("api_bank_stats");
    let client = &mut s.client().await?;
    let row = client
        .query_opt(
            "select b.key                                                        as bank,
                    count(d.id)                                                 as total,
                    count(*) filter (where d.status = 'ready')                  as ready,
                    count(*) filter (where d.status in ('pending','processing')) as pending,
                    count(*) filter (where d.status = 'failed')                 as failed,
                    count(*) filter (where d.status = 'processing')             as processing,
                    count(*) filter (where d.status = 'pending'
                                       and (d.next_attempt_at is null
                                            or d.next_attempt_at <= now()))     as available,
                    min(d.next_attempt_at) filter (where d.status = 'pending')  as oldest_pending_at,
                    max(d.processed_at)                                         as last_processed_at,
                    coalesce((select sum(c.tokens)
                              from chunks c
                              join documents d2 on d2.id = c.document_id
                              where d2.bank_id = b.id
                                and d2.active_generation = c.generation), 0)::bigint
                                                                                as active_tokens,
                    coalesce((select count(*)
                              from chunks c
                              join documents d3 on d3.id = c.document_id
                              where d3.bank_id = b.id
                                and d3.active_generation = c.generation), 0)::bigint
                                                                                as active_chunks
             from banks b
             left join documents d on d.bank_id = b.id
             where b.key = $1
             -- b.id нужен подзапросам active_tokens/active_chunks; group by b.key
             -- функциональной зависимости от PK не даёт, и PostgreSQL отказывает.
             group by b.id, b.key",
            &[&bank],
        )
        .await?;
    t.ok();
    let Some(row) = row else {
        return Err(ApiError::NotFound(
            "bank_not_found",
            format!("банк {bank} не найден"),
        ));
    };
    Ok(Json(BankStats {
        bank,
        documents: BankDocCounts {
            total: row.get("total"),
            ready: row.get("ready"),
            pending: row.get("pending"),
            available: row.get("available"),
            processing: row.get("processing"),
            failed: row.get("failed"),
        },
        active_chunks: row.get("active_chunks"),
        active_tokens: row.get("active_tokens"),
        oldest_pending_at: fmt_ts(row.get("oldest_pending_at")),
        last_processed_at: fmt_ts(row.get("last_processed_at")),
    }))
}

// --------------------------------------------------------------------------
// Документы
// --------------------------------------------------------------------------

#[derive(serde::Serialize, ToSchema)]
struct DocumentSummary {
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
struct DocumentList {
    documents: Vec<DocumentSummary>,
}

#[derive(serde::Serialize, ToSchema)]
struct DocumentState {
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
}

fn fmt_ts(o: Option<time::OffsetDateTime>) -> Option<String> {
    o.and_then(|t| {
        t.format(&time::macros::format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second]Z"
        ))
        .ok()
    })
}

/// Ключ — непрозрачная строка, слэши внутри разрешены (§10). Запрещены только
/// формы, которые ломают маршрутизацию и путают человека в выдаче.
fn validate_key(v: &str, what: &str) -> Result<(), ApiError> {
    if v.is_empty() || v.len() > MAX_KEY_BYTES {
        return Err(ApiError::BadRequest(
            "invalid_key",
            format!("{what} пустой или длиннее {MAX_KEY_BYTES} байт"),
        ));
    }
    if v.starts_with('/') || v.ends_with('/') || v.contains("//") {
        return Err(ApiError::BadRequest(
            "invalid_key",
            format!("{what} не начинается и не заканчивается слэшем и не содержит '//'"),
        ));
    }
    Ok(())
}

/// Тело — сам markdown; ключ берётся из заголовка `X-Document-Key`.
#[utoipa::path(
    post, path = "/v1/banks/{bank}/documents",
    params(("bank" = String, Path)),
    responses(
        (status = 202, description = "принят в очередь"),
        (status = 200, description = "тот же content_hash: очередь не тронута"),
        (status = 422, body = ErrorBody)
    )
)]
async fn post_document(
    State(s): State<Arc<super::service::AppState>>,
    id: axum::extract::Extension<crate::auth::Identity>,
    Path(bank): Path<String>,
    headers: HeaderMap,
    body: String,
) -> Result<impl IntoResponse, ApiError> {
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
    ingest_document(s, &id, bank, key, body).await
}

/// Тело — сам markdown; ключ берётся из пути.
#[utoipa::path(
    put, path = "/v1/banks/{bank}/documents/{key}",
    params(("bank" = String, Path), ("key" = String, Path)),
    responses(
        (status = 202, description = "принят в очередь"),
        (status = 200, description = "тот же content_hash: очередь не тронута"),
        (status = 422, body = ErrorBody)
    )
)]
async fn put_document(
    State(s): State<Arc<super::service::AppState>>,
    id: axum::extract::Extension<crate::auth::Identity>,
    Path((bank, key)): Path<(String, String)>,
    body: String,
) -> Result<impl IntoResponse, ApiError> {
    ingest_document(s, &id, bank, key, body).await
}

/// Общая ветка POST и PUT: валидация → синхронная нарезка → постановка в очередь.
async fn ingest_document(
    s: Arc<super::service::AppState>,
    id: &crate::auth::Identity,
    bank: String,
    key: String,
    body: String,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let t = obs::start("api_ingest_document");
    // Проверка прав до нарезки: чужой банк не должен доходить до CPU-работы.
    id.require_bank(&bank)?;
    validate_key(&bank, "bank")?;
    validate_key(&key, "key")?;

    if body.trim().is_empty() {
        return Err(ApiError::Unprocessable(
            "document_empty",
            "пустой или состоящий из пробелов markdown не индексируется".into(),
        ));
    }
    // Нарезка синхронная именно затем, чтобы непригодный документ ушёл 4xx здесь,
    // а не сгорал в очереди. Счётчик токенов уже загруженной модели.
    let chunks = chunk::chunk_markdown(
        &body,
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

    let hash = format!("{:x}", Sha256::digest(body.as_bytes()));
    let title = body
        .lines()
        .find(|l| l.starts_with('#'))
        .map(|l| l.trim_start_matches('#').trim().to_string());
    let tokens: usize = chunks.iter().map(|c| c.tokens).sum();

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

    if db::ready_hash(client, &bank, &key).await?.as_deref() == Some(hash.as_str()) {
        tracing::info!(bank = %bank, key = %key, "no-op: тот же hash");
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
            markdown: &body,
            title: title.as_deref().unwrap_or(""),
            bytes: body.len(),
            content_hash: &hash,
        },
    )
    .await?;

    tracing::info!(
        bank = %bank,
        key = %key,
        document_id = dref.document_id,
        generation = dref.generation,
        bytes = body.len(),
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
async fn admission_control(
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
struct ListQuery {
    status: Option<String>,
    /// Начало периода изменения: RFC3339 или просто дата, `2026-01-31`.
    since: Option<String>,
    /// Конец периода включительно; `before` без `since` не имеет смысла.
    before: Option<String>,
    #[serde(default = "default_limit")]
    limit: i64,
}

/// Время из query-параметра: RFC3339 или просто дата. Ошибку отдаём как 400
/// с именем параметра, а не как 500 от PostgreSQL.
fn parse_ts(v: &str, name: &str) -> Result<time::OffsetDateTime, ApiError> {
    // Дата без времени — начало суток UTC: «с 1 февраля» это 1 февраля 00:00Z.
    let full = if v.len() == 10 {
        format!("{v}T00:00:00Z")
    } else {
        v.to_string()
    };
    time::OffsetDateTime::parse(&full, &time::format_description::well_known::Rfc3339)
        .map(|t| t.to_offset(time::UtcOffset::UTC))
        .map_err(|_| {
            ApiError::BadRequest(
                "invalid_time",
                format!("{name} не дата: ждём RFC3339 или ГГГГ-ММ-ДД, получено {v}"),
            )
        })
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
async fn list_documents(
    State(s): State<Arc<super::service::AppState>>,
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
struct Outline {
    bank: String,
    key: String,
    title: String,
    status: String,
    updated_at: Option<String>,
    chunks: Vec<OutlineChunk>,
}

#[derive(serde::Serialize, ToSchema)]
struct OutlineChunk {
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
async fn outline(
    State(s): State<Arc<super::service::AppState>>,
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
async fn get_document(
    State(s): State<Arc<super::service::AppState>>,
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
    }))
}

#[utoipa::path(
    delete, path = "/v1/banks/{bank}/documents/{key}",
    params(("bank" = String, Path), ("key" = String, Path)),
    responses((status = 204, description = "удалён"), (status = 404, body = ErrorBody))
)]
async fn delete_document(
    State(s): State<Arc<super::service::AppState>>,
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
struct ServiceStatus {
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
async fn status(
    id: axum::extract::Extension<crate::auth::Identity>,
    State(s): State<Arc<super::service::AppState>>,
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

    #[test]
    fn keys_reject_path_shapes_but_allow_slashes() {
        assert!(validate_key("a/b/c.md", "key").is_ok());
        assert!(validate_key("bank/deep/a/b.md", "key").is_ok());
        assert!(validate_key("/abs", "key").is_err());
        assert!(validate_key("a//b", "key").is_err());
        assert!(validate_key("a/", "key").is_err());
        assert!(validate_key("", "key").is_err());
        assert!(validate_key(&"x".repeat(MAX_KEY_BYTES + 1), "key").is_err());
    }

    #[test]
    fn error_body_is_machine_readable() {
        let res = ApiError::Saturated("ingest_saturated", "очередь полна".into()).into_response();
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(res.headers().contains_key("retry-after"));
    }
}
// --------------------------------------------------------------------------
// Поиск
// --------------------------------------------------------------------------

/// Максимумquery из §12: 16 KiB и 256 токенов BGE-M3.
const MAX_QUERY_BYTES: usize = 16 * 1024;
const MAX_QUERY_TOKENS: usize = 256;
const DEFAULT_SEARCH_LIMIT: i64 = 8;
const MAX_SEARCH_LIMIT: i64 = 50;
const DEFAULT_MAX_TOKENS: i64 = 5000;
const MAX_SEARCH_TOKENS: i64 = 20000;

#[derive(serde::Deserialize)]
struct SearchRequest {
    query: String,
    #[serde(default)]
    limit: Option<i64>,
    #[serde(default)]
    max_tokens: Option<i64>,
    /// Ключ документа начинается с этого: отсекает чужие подкаталоги банка.
    #[serde(default)]
    path_prefix: Option<String>,
    /// Документ изменён не раньше этого: «что появилось после прошлой сессии».
    #[serde(default)]
    since: Option<String>,
}

#[derive(serde::Serialize, ToSchema)]
struct SearchResponse {
    bank: String,
    query: String,
    /// Сколько токенов заняли возвращённые чанки.
    returned_tokens: i64,
    /// Был ли результат ограничен бюджетом `max_tokens`.
    /// Был ли результат ограничен бюджетом `max_tokens`.
    truncated: bool,
    /// Сколько разных документов задела выдача: три чанка одного файла — это
    /// одно место и три источника, и их нельзя путать.
    doc_count: usize,
    /// Точных совпадений нет: FTS пуст и лучший cosine ниже порога. Выдача при
    /// этом не пустая — dense-ветка всегда возвращает ближайшие чанки, — но они
    /// не ответ на запрос.
    weak: bool,
    items: Vec<SearchItem>,
}

#[derive(serde::Serialize, ToSchema)]
struct SearchItem {
    chunk_id: i64,
    document_key: String,
    /// Состояние документа: чанк виден, но сам документ может быть в переваривании.
    status: String,
    /// Когда документ последний раз менялся. Без этого нельзя отличить «так и
    /// есть» от «так было полгода назад» и приходится перепроверять по коду.
    updated_at: Option<String>,
    generation: i32,
    chunk_no: i32,
    heading_path: String,
    /// Полный Markdown чанка, не snippet (§10).
    markdown: String,
    tokens: i32,
    /// Слияние RRF: 60/(60+ранг) по каждой ветви, максимум 2.
    score: f64,
    /// Cosine с запросом (1 — совпадение); null, если чанк нашла только FTS.
    dense_cos: Option<f64>,
    /// Ранг в dense-ветви; null, если чанка там нет.
    dense_rank: Option<i32>,
    /// Ранг в FTS-ветви; null — лексического совпадения нет.
    fts_rank: Option<i32>,
}

#[utoipa::path(
    post, path = "/v1/banks/{bank}/search",
    params(("bank" = String, Path, description = "ключ банка; cross-bank поиска нет")),
    request_body(content = serde_json::Value, description = "{query, limit?, max_tokens?}"),
    responses(
        (status = 200, body = SearchResponse),
        (status = 400, body = ErrorBody, description = "query пуст или превышены limits"),
        (status = 404, body = ErrorBody),
        (status = 503, body = ErrorBody, description = "inference_saturated")
    )
)]
async fn search(
    State(s): State<Arc<super::service::AppState>>,
    id: axum::extract::Extension<crate::auth::Identity>,
    Path(bank): Path<String>,
    Json(req): Json<SearchRequest>,
) -> Result<Json<SearchResponse>, ApiError> {
    id.require_bank(&bank)?;

    let t = obs::start("api_search");
    validate_key(&bank, "bank")?;

    // Валидация до всякой работы: длинный query не должен доходить до модели.
    if req.query.trim().is_empty() {
        return Err(ApiError::Unprocessable(
            "query_empty",
            "пустой запрос не ищет".into(),
        ));
    }
    if req.query.len() > MAX_QUERY_BYTES {
        return Err(ApiError::BadRequest(
            "query_too_long",
            format!("запрос длинше {} байт", MAX_QUERY_BYTES),
        ));
    }
    let q_tokens = s.count_tokens(&req.query);
    if q_tokens > MAX_QUERY_TOKENS {
        return Err(ApiError::BadRequest(
            "query_too_many_tokens",
            format!("запрос на {q_tokens} токенов при лимите {MAX_QUERY_TOKENS}"),
        ));
    }
    // В параметре у функции integer = int4, поэтому ужимаем до i32.
    let limit = req
        .limit
        .unwrap_or(DEFAULT_SEARCH_LIMIT)
        .clamp(1, MAX_SEARCH_LIMIT) as i32;
    let budget = req
        .max_tokens
        .unwrap_or(DEFAULT_MAX_TOKENS)
        .clamp(1, MAX_SEARCH_TOKENS);

    // Очередь inference ограничена: при переполнении отдаём 503 сразу, а не ждём
    // внутри запроса (§13).
    let rx = match s.infer.try_encode(vec![req.query.clone()]) {
        Ok(rx) => rx,
        Err(e) => {
            t.fail(&e.into());
            return Err(ApiError::Saturated(
                "inference_saturated",
                "очередь inference заполнена, поиск отложен".into(),
            ));
        }
    };
    let qvec = rx
        .await
        .map_err(|_| ApiError::Internal(anyhow::anyhow!("inference executor остановлен")))?
        .map_err(|e| ApiError::Internal(anyhow::anyhow!("encode запроса: {e:#}")))?
        .remove(0);

    let client = &mut s.client().await?;
    // Сигнатура: (bank, query, vector, limit, rrf_k, candidates, path_prefix, since).
    let since = req
        .since
        .as_deref()
        .map(|s| parse_ts(s, "since"))
        .transpose()?;
    let prefix = req.path_prefix.as_deref();
    let rows = client
        .query(
            "select chunk_id, chunk_no, document_key, generation, heading_path, tokens, markdown,
                    doc_status, doc_updated_at, dense_rank, fts_rank, score, dense_cos
             from hybrid_search($1, $2, $3::text::vector, $4, 60, 200, $5, $6)",
            &[
                &bank,
                &req.query,
                &crate::db::vector_literal(&qvec),
                &limit,
                &prefix,
                &since,
            ],
        )
        .await?;

    // Бюджет тратится жадно по rank (§10): хвост отбрасывается. Чанк, который сам
    // не помещается в бюджет, всё равно возвращается один — пустой ответ хуже
    // усечённого.
    let mut items: Vec<SearchItem> = Vec::with_capacity(rows.len());
    let mut used: i64 = 0;
    for r in rows.iter() {
        let tokens: i32 = r.get(5);
        // Первый чанк добавляется всегда, остальные — пока влезают в бюджет.
        if !items.is_empty() && used + tokens as i64 > budget {
            break;
        }
        used += tokens as i64;
        items.push(SearchItem {
            chunk_id: r.get(0),
            document_key: r.get(2),
            status: r.get(7),
            updated_at: fmt_ts(r.get(8)),
            generation: r.get(3),
            chunk_no: r.get(1),
            heading_path: r.get(4),
            markdown: r.get(6),
            tokens,
            dense_rank: r.get(9),
            fts_rank: r.get(10),
            score: r.get(11),
            dense_cos: r.get(12),
        });
    }
    // Результат ограничен бюджетом, если бюджет был превышен одним чанком или
    // хвост выдачи отброшен.
    let truncated = used > budget || items.len() < rows.len();

    // Точных совпадений нет: лексика не нашла ничего, а ближайший чанк по
    // смыслу не дотягивает до порога.
    let best_cos = items
        .iter()
        .filter_map(|i| i.dense_cos)
        .fold(f64::NEG_INFINITY, f64::max);
    let weak =
        !items.is_empty() && !items.iter().any(|i| i.fts_rank.is_some()) && best_cos < s.weak_cos;

    let ms = t.ok();
    tracing::info!(
        bank = %bank,
        query_tokens = q_tokens,
        limit,
        budget,
        returned = items.len(),
        returned_tokens = used,
        truncated,
        weak,
        latency_ms = ms,
        "поиск выполнен"
    );
    Ok(Json(SearchResponse {
        bank,
        query: req.query,
        returned_tokens: used,
        truncated,
        weak,
        doc_count: {
            let mut keys: Vec<&str> = items.iter().map(|i| i.document_key.as_str()).collect();
            keys.sort_unstable();
            keys.dedup();
            keys.len()
        },
        items,
    }))
}

/// Удаление банка вместе с документами и чанками — только админ (§10).
#[utoipa::path(
    delete, path = "/v1/banks/{bank}",
    params(("bank" = String, Path)),
    responses(
        (status = 204, description = "банк удалён"),
        (status = 401, body = ErrorBody),
        (status = 403, body = ErrorBody),
        (status = 404, body = ErrorBody)
    )
)]
async fn delete_bank(
    State(s): State<Arc<super::service::AppState>>,
    id: axum::extract::Extension<crate::auth::Identity>,
    Path(bank): Path<String>,
) -> Result<StatusCode, ApiError> {
    id.require_admin()?;
    let t = obs::start("api_delete_bank");
    let client = &mut s.client().await?;
    // Каскад идёт от banks: документы и чанки удаляются вместе с ним.
    let n = client
        .execute("delete from banks where key = $1", &[&bank])
        .await?;
    t.ok();
    if n == 0 {
        return Err(ApiError::NotFound(
            "bank_not_found",
            format!("банк {bank} не найден"),
        ));
    }
    tracing::info!(bank = %bank, key_prefix = %id.prefix, "банк удалён");
    Ok(StatusCode::NO_CONTENT)
}

#[derive(serde::Deserialize, ToSchema)]
struct CreateKeyRequest {
    /// `admin` или `bank`.
    scope: String,
    /// Обязателен для `bank`, запрещён для `admin`.
    bank: Option<String>,
    /// Название для человека: «агент поддержки».
    label: Option<String>,
}

/// Выдача ключа: полный ключ показывается один раз и нигде не сохраняется.
#[utoipa::path(
    post, path = "/v1/admin/keys",
    request_body = serde_json::Value,
    responses(
        (status = 201, description = "ключ выдан, полный ключ только здесь"),
        (status = 400, body = ErrorBody),
        (status = 401, body = ErrorBody),
        (status = 403, body = ErrorBody)
    )
)]
async fn create_key(
    State(s): State<Arc<super::service::AppState>>,
    id: axum::extract::Extension<crate::auth::Identity>,
    Json(body): Json<CreateKeyRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    id.require_admin()?;
    let t = obs::start("api_create_key");
    let label = body.label.unwrap_or_default();
    let (key_id, key) = {
        let client = &mut s.client().await?;
        match body.scope.as_str() {
            "admin" => crate::auth::create(client, true, None, &label).await?,
            "bank" => {
                let bank = body.bank.clone().ok_or_else(|| {
                    ApiError::BadRequest("bank_required", "для scope=bank нужен bank".into())
                })?;
                validate_key(&bank, "bank")?;
                crate::auth::create(client, false, Some(&bank), &label).await?
            }
            other => {
                return Err(ApiError::BadRequest(
                    "invalid_scope",
                    format!("scope должен быть admin или bank, получен {other}"),
                ))
            }
        }
    };
    t.ok();
    // Полный ключ уходит клиенту и больше нигде не появляется.
    tracing::info!(key_id = %key_id, scope = %body.scope, key_prefix = %crate::auth::prefix_of(&key), "ключ выдан");
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({
            "key": key,
            "key_id": key_id,
            "scope": body.scope,
            "bank": body.bank,
            "label": label,
            "note": "полный ключ показан один раз; в базе лежит только sha256",
        })),
    ))
}

#[derive(serde::Serialize, ToSchema)]
struct KeyRow {
    key_id: String,
    prefix: String,
    scope: String,
    bank: Option<String>,
    label: String,
    created_at: String,
    last_used_at: Option<String>,
    revoked_at: Option<String>,
}

/// Список ключей: префиксы и метаданные, без хэшей и без полного ключа.
#[utoipa::path(
    get, path = "/v1/admin/keys",
    responses((status = 200, description = "список ключей"))
)]
async fn list_keys(
    State(s): State<Arc<super::service::AppState>>,
    id: axum::extract::Extension<crate::auth::Identity>,
) -> Result<Json<serde_json::Value>, ApiError> {
    id.require_admin()?;
    let client = &mut s.client().await?;
    let rows = client
        .query(
            "select k.id, k.prefix, k.scope, b.key, k.label, k.created_at, k.last_used_at, k.revoked_at
               from api_keys k
               left join banks b on b.id = k.bank_id
              order by k.created_at",
            &[],
        )
        .await?;
    Ok(Json(serde_json::json!({
        "keys": rows.iter().map(|r| KeyRow {
            key_id: r.get::<_, uuid::Uuid>(0).to_string(),
            prefix: r.get(1),
            scope: r.get(2),
            bank: r.get(3),
            label: r.get(4),
            created_at: fmt_ts(Some(r.get(5))).unwrap_or_default(),
            last_used_at: fmt_ts(r.get(6)),
            revoked_at: fmt_ts(r.get(7)),
        }).collect::<Vec<_>>(),
    })))
}

/// Отзыв ключа: revoked_at, а не удаление строки (§10).
#[utoipa::path(
    delete, path = "/v1/admin/keys/{id}",
    params(("id" = String, Path)),
    responses(
        (status = 204, description = "ключ отозван"),
        (status = 404, body = ErrorBody)
    )
)]
async fn revoke_key(
    State(s): State<Arc<super::service::AppState>>,
    id: axum::extract::Extension<crate::auth::Identity>,
    Path(key_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    id.require_admin()?;
    let parsed: uuid::Uuid = key_id
        .parse()
        .map_err(|_| ApiError::BadRequest("invalid_key_id", format!("{key_id} не uuid")))?;
    let client = &mut s.client().await?;
    let n = client
        .execute(
            "update api_keys set revoked_at = now() where id = $1 and revoked_at is null",
            &[&parsed],
        )
        .await?;
    if n == 0 {
        return Err(ApiError::NotFound(
            "key_not_found",
            format!("ключ {parsed} не найден или уже отозван"),
        ));
    }
    tracing::info!(key_id = %parsed, "ключ отозван");
    Ok(StatusCode::NO_CONTENT)
}
