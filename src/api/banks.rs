//! Банки: список, создание, статистика и удаление (§10).

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use utoipa::ToSchema;

use crate::error::ApiError;
use crate::obs;

use super::{fmt_ts, validate_key, ErrorBody};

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
pub(super) struct BankList {
    banks: Vec<BankSummary>,
}

#[utoipa::path(get, path = "/v1/banks", responses((status = 200, body = BankList)))]
pub(super) async fn list_banks(
    id: axum::extract::Extension<crate::auth::Identity>,
    State(s): State<Arc<crate::service::AppState>>,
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
pub(super) async fn create_bank(
    id: axum::extract::Extension<crate::auth::Identity>,
    State(s): State<Arc<crate::service::AppState>>,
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
pub(super) struct BankStats {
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
pub(super) async fn bank_stats(
    State(s): State<Arc<crate::service::AppState>>,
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
pub(super) async fn delete_bank(
    State(s): State<Arc<crate::service::AppState>>,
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
