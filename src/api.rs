//! HTTP API: банки, документы, поиск, ключи и диагностика (§10 architecture.md).
//!
//! Обработчики разложены по подкаталогу `api/`: `banks`, `documents`, `search`,
//! `keys`. Здесь остаётся то, что общее: роутер, OpenAPI, лимиты, формат времени
//! и валидация ключа.
//!
//! Запись документа намеренно асинхронная: запрос валидирует и режет markdown
//! синхронно, чтобы непригодный документ отклонился сразу, а эмбеддинги считаются
//! воркером. Ответ 202 значит «принято», а не «проиндексировано».

mod banks;
mod documents;
mod keys;
mod search;

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use utoipa::{OpenApi, ToSchema};

use crate::error::ApiError;

/// Жёсткий лимит тела запроса (§12). Ограничивается до чтения в память.
pub const MAX_BODY_BYTES: usize = 10 * 1024 * 1024;
/// Ключ документа/банка: непрозрачная строка, но не бесконечная.
pub const MAX_KEY_BYTES: usize = 1024;

#[derive(OpenApi)]
#[openapi(
    paths(
        banks::list_banks,
        banks::create_bank,
        documents::post_document,
        documents::put_document,
        documents::list_documents,
        documents::get_document,
        documents::delete_document,
        banks::bank_stats,
        documents::status,
        search::search,
        banks::delete_bank,
        keys::create_key,
        keys::list_keys,
        keys::revoke_key,
    ),
    components(schemas(
        keys::CreateKeyRequest,
        keys::KeyRow,
        banks::BankList,
        banks::BankStats,
        documents::DocumentList,
        documents::DocumentState,
        documents::DocumentSummary,
        documents::Outline,
        documents::OutlineChunk,
        search::SearchResponse,
        search::SearchItem,
        documents::ServiceStatus,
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
        .route("/v1/status", get(documents::status))
        .route("/v1/banks", get(banks::list_banks).post(banks::create_bank))
        .route("/v1/banks/{bank}", delete(banks::delete_bank))
        .route(
            "/v1/admin/keys",
            get(keys::list_keys).post(keys::create_key),
        )
        .route("/v1/admin/keys/{id}", delete(keys::revoke_key))
        .route("/v1/banks/{bank}/stats", get(banks::bank_stats))
        .route("/v1/banks/{bank}/search", post(search::search))
        .route("/v1/banks/{bank}/outline/{*key}", get(documents::outline))
        .route(
            "/v1/banks/{bank}/documents",
            get(documents::list_documents).post(documents::post_document),
        )
        .route(
            "/v1/banks/{bank}/documents/{*key}",
            get(documents::get_document)
                .put(documents::put_document)
                .delete(documents::delete_document),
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

/// Префикс пути — как шаблон `LIKE`, поэтому `%`, `_` и сам escape-символ в нём
/// должны быть буквальными: `adpg_18/` иначе совпадёт и с `adpgx18/`. PostgreSQL
/// по умолчанию берёт escape-символом `\`, поэтому отдельного `ESCAPE` в SQL не надо.
fn escape_like_prefix(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for c in v.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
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

    #[test]
    fn like_prefix_metacharacters_are_literal() {
        assert_eq!(escape_like_prefix("wiki/"), "wiki/");
        assert_eq!(escape_like_prefix("adpg_18/"), "adpg\\_18/");
        assert_eq!(escape_like_prefix("a%b"), "a\\%b");
        assert_eq!(escape_like_prefix("a\\b"), "a\\\\b");
        // Обычный путь остаётся без изменений: длина та же, ничего не добавлено.
        assert_eq!(escape_like_prefix(&"x".repeat(200)).len(), 200);
    }
}
