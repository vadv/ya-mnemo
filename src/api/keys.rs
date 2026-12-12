//! Ключи доступа: выдача, список и отзыв (§10).

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use utoipa::ToSchema;

use crate::error::ApiError;
use crate::obs;

use super::{fmt_ts, validate_key, ErrorBody};

#[derive(serde::Deserialize, ToSchema)]
pub(super) struct CreateKeyRequest {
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
pub(super) async fn create_key(
    State(s): State<Arc<crate::service::AppState>>,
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
pub(super) struct KeyRow {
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
pub(super) async fn list_keys(
    State(s): State<Arc<crate::service::AppState>>,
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
pub(super) async fn revoke_key(
    State(s): State<Arc<crate::service::AppState>>,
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
