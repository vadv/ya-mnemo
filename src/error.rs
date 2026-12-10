use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

/// Машиночитаемая ошибка API (§10): `{ "error": { "code", "message", "retryable" } }`.
///
/// `retryable` — не вежливость, а инструкция клиенту: повторять ли запрос.
/// Ошибки валидации повторять бессмысленно, переполнение очереди — осмысленно.
#[derive(Debug)]
pub enum ApiError {
    /// 400 — запрос не той формы.
    BadRequest(&'static str, String),
    /// 413 — тело больше разрешённого.
    TooLargeBody(usize),
    /// 422 — форма правильная, но документ непригоден для индексации.
    Unprocessable(&'static str, String),
    /// 404 — банк или документ не найден.
    NotFound(&'static str, String),
    /// 401 — нет ключа, ключ мусорный или отозван.
    Unauthorized(&'static str, String),
    /// 403 — ключ правильный, но операция не его: админ против банковского.
    Forbidden(&'static str, String),
    /// 503 — что-то переполнено. Код различает источник: приём документов,
    /// очередь inference или пул соединений — монитору нужно different treatment.
    Saturated(&'static str, String),
    /// 500 — всё, что не классифицировано выше.
    Internal(anyhow::Error),
}

impl ApiError {
    fn parts(&self) -> (StatusCode, &'static str, String, bool, Option<u32>) {
        match self {
            ApiError::BadRequest(c, m) => (StatusCode::BAD_REQUEST, c, m.clone(), false, None),
            ApiError::TooLargeBody(n) => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                format!(
                    "тело {n} байт больше разрешённых {}",
                    crate::api::MAX_BODY_BYTES
                ),
                false,
                None,
            ),
            ApiError::Unprocessable(c, m) => {
                (StatusCode::UNPROCESSABLE_ENTITY, c, m.clone(), false, None)
            }
            ApiError::NotFound(c, m) => (StatusCode::NOT_FOUND, c, m.clone(), false, None),
            ApiError::Unauthorized(c, m) => (StatusCode::UNAUTHORIZED, c, m.clone(), false, None),
            ApiError::Forbidden(c, m) => (StatusCode::FORBIDDEN, c, m.clone(), false, None),
            ApiError::Saturated(code, m) => (
                StatusCode::SERVICE_UNAVAILABLE,
                code,
                m.clone(),
                true,
                Some(5),
            ),
            ApiError::Internal(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                format!("{e:#}"),
                false,
                None,
            ),
        }
    }
}

/// Ошибка БД — это всегда 500: клиент про неё не узнает ничего, кроме кода.
impl From<tokio_postgres::Error> for ApiError {
    fn from(e: tokio_postgres::Error) -> Self {
        ApiError::Internal(anyhow::Error::new(e))
    }
}

/// Пул соединений не отдал соединение за отведённое время: состояние
/// временное, поэтому клиенту — 503 с retryable, а не 500.
#[derive(Debug)]
pub struct PoolTimeout;

impl std::fmt::Display for PoolTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("пул соединений не отдал соединение вовремя")
    }
}

impl std::error::Error for PoolTimeout {}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        // Различаем по типу, а не по тексту сообщения.
        if e.downcast_ref::<PoolTimeout>().is_some() {
            return ApiError::Saturated(
                "db_saturated",
                "пул соединений исчерпан, повторите запрос позже".into(),
            );
        }
        ApiError::Internal(e)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, code, message, retryable, retry_after) = self.parts();
        // 500 не раскрывает внутренностей клиенту, но обязательно попадает в лог.
        if status == StatusCode::INTERNAL_SERVER_ERROR {
            tracing::error!(error = %message, code, "внутренняя ошибка");
        }
        let mut res = (
            status,
            Json(json!({ "error": { "code": code, "message": message, "retryable": retryable } })),
        )
            .into_response();
        if let Some(secs) = retry_after {
            res.headers_mut()
                .insert("retry-after", secs.to_string().parse().unwrap());
        }
        res
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    /// Исчерпанный пул — это 503 с retryable, а не 500: состояние временное.
    /// Различение по типу, а не по тексту сообщения.
    #[test]
    fn pool_timeout_is_retryable_and_other_errors_are_not() {
        let (status, code, _, retryable, retry_after) =
            ApiError::from(anyhow::Error::new(PoolTimeout)).parts();
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(retryable, "исчерпанный пул должен быть retryable");
        assert!(retry_after.is_some(), "нужен Retry-After");
        assert_eq!(code, "db_saturated", "у пула свой код, не ingest");

        let (status, _, _, retryable, _) =
            ApiError::from(anyhow::anyhow!("сломалось внутри")).parts();
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!retryable, "внутренняя ошибка клиенту не «повторите»");
    }
}
