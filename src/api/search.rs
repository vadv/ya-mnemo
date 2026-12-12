//! Поиск по банку: гибридный запрос, бюджет токенов и признак «слабого» ответа.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::Json;
use utoipa::ToSchema;

use crate::error::ApiError;
use crate::obs;

use super::{fmt_ts, parse_ts, validate_key, ErrorBody};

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
pub(super) struct SearchRequest {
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
pub(super) struct SearchResponse {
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
    /// Какие лексемы запроса есть в банке. strict-AND оставляет только их, поэтому
    /// «сработало только `как`» — это «ответа в банке нет», а не «нашли»:
    /// `weak` на такое не ругается, лексика формально совпала.
    matched_terms: Vec<String>,
    items: Vec<SearchItem>,
}

#[derive(serde::Serialize, ToSchema)]
pub(super) struct SearchItem {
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
    /// Слияние RRF по документу: 60/(60+chunk_rank) + 60/(60+metadata_rank), максимум 2.
    score: f64,
    /// Cosine с запросом (1 — совпадение); null, если чанк нашла только FTS.
    dense_cos: Option<f64>,
    /// Ранг в dense-ветви; null, если чанка там нет.
    dense_rank: Option<i32>,
    /// Ранг в FTS-ветви; null — лексического совпадения нет.
    fts_rank: Option<i32>,
    /// Откуда элемент в выдаче: `chunk` — по тексту, `key_summary` — только по
    /// `key`/`summary`, `both` — в обеих ветках. Происхождение, а не приоритет:
    /// порядок решает score.
    matched_by: String,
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
pub(super) async fn search(
    State(s): State<Arc<crate::service::AppState>>,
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
    // Префикс уходит в `LIKE`, поэтому метасимволы шаблона экранируются на входе.
    let prefix = req.path_prefix.as_deref().map(super::escape_like_prefix);
    let rows = client
        .query(
            "select chunk_id, chunk_no, document_key, generation, heading_path, tokens, markdown,
                    doc_status, doc_updated_at, matched_by, dense_rank, fts_rank, score, dense_cos,
                    matched_terms
             from hybrid_search($1, $2, $3::text::vector, $4, 60, 200, $5, $6)",
            &[
                &bank,
                &req.query,
                &crate::db::vector_literal(&qvec),
                &limit,
                &prefix.as_deref(),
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
            dense_rank: r.get(10),
            fts_rank: r.get(11),
            score: r.get(12),
            dense_cos: r.get(13),
            matched_by: r.get(9),
        });
    }
    // Результат ограничен бюджетом, если бюджет был превышен одним чанком или
    // хвост выдачи отброшен.
    let truncated = used > budget || items.len() < rows.len();

    // Одинаково у всех строк: это свойство запроса, а не чанка.
    let matched_terms: Vec<String> = rows
        .first()
        .and_then(|r| r.get::<_, Option<Vec<String>>>(14))
        .unwrap_or_default();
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
        ?matched_terms,
        latency_ms = ms,
        "поиск выполнен"
    );
    Ok(Json(SearchResponse {
        bank,
        query: req.query,
        returned_tokens: used,
        truncated,
        weak,
        matched_terms,
        doc_count: {
            let mut keys: Vec<&str> = items.iter().map(|i| i.document_key.as_str()).collect();
            keys.sort_unstable();
            keys.dedup();
            keys.len()
        },
        items,
    }))
}
