//! Durable worker: claim → process → finalize (§9 architecture.md).
//!
//! Явных `FOR UPDATE`/`SKIP LOCKED` нет: конкурентность решает
//! `pg_try_advisory_xact_lock` плюс условный `update`, который сходит
//! в ноль строк, если документ уже забрали.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use tokio_postgres::Client;
use uuid::Uuid;

use crate::chunk;
use crate::db;
use crate::obs;
use crate::service::AppState;

/// Lease и heartbeat из §9. Не per-request параметры, а константы протокола.
pub const LEASE: Duration = Duration::from_secs(120);
pub const HEARTBEAT: Duration = Duration::from_secs(30);
pub const MAX_ATTEMPTS: i32 = 5;

/// Пауза между попытками claim, когда очередь пуста.
const IDLE_POLL: Duration = Duration::from_secs(2);
/// Базовая задержка повтора; растёт экспоненциально по attempts.
const RETRY_BASE: Duration = Duration::from_secs(5);
/// «Bounded exponential retry delay» из §9: экспонента обязана иметь потолок.
const RETRY_MAX: Duration = Duration::from_secs(300);

fn retry_delay(attempts: i32) -> Duration {
    (RETRY_BASE * 2u32.saturating_pow(attempts.max(1) as u32 - 1)).min(RETRY_MAX)
}

pub fn spawn(state: Arc<AppState>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        tracing::info!(
            lease_secs = LEASE.as_secs(),
            heartbeat_secs = HEARTBEAT.as_secs(),
            max_attempts = MAX_ATTEMPTS,
            "воркер запущен"
        );
        loop {
            match process_one(&state).await {
                Ok(true) => {}
                Ok(false) => tokio::time::sleep(IDLE_POLL).await,
                Err(e) => {
                    tracing::error!(error = %format!("{e:#}"), "итерация воркера упала");
                    tokio::time::sleep(IDLE_POLL).await;
                }
            }
        }
    })
}

/// Один документ за итерацию. `Ok(false)` — очередь пуста.
async fn process_one(state: &Arc<AppState>) -> anyhow::Result<bool> {
    let mut client = state.client().await?;
    let Some(claimed) = claim(&mut client).await? else {
        return Ok(false);
    };
    tracing::info!(
        document_id = claimed.document_id,
        bank = %claimed.bank,
        key = %claimed.key,
        generation = claimed.generation,
        attempt = claimed.attempts,
        claim_id = %claimed.claim_id,
        bytes = claimed.markdown.len(),
        "взят в обработку"
    );

    // Heartbeat — отдельная задача на время обработки: lease продлевается,
    // пока считается эмбеддинг, и только при совпадении claim_id.
    let hb_state = state.clone();
    let hb_claim = claimed.clone();
    let heartbeat = tokio::spawn(async move {
        let mut tick = tokio::time::interval(HEARTBEAT);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            match hb_state.client().await {
                Ok(mut c) => match heartbeat(&mut c, &hb_claim).await {
                    Ok(true) => {}
                    Ok(false) => {
                        tracing::warn!(
                            document_id = hb_claim.document_id,
                            "lease потерян, heartbeat прекращён"
                        );
                        break;
                    }
                    Err(e) => tracing::warn!(error = %e, "heartbeat не прошёл"),
                },
                Err(e) => tracing::warn!(error = %e, "heartbeat не получил соединение"),
            }
        }
    });

    let result = process(state, &claimed).await;
    heartbeat.abort();

    match result {
        Ok(true) => tracing::info!(document_id = claimed.document_id, "обработка завершена"),
        Ok(false) => tracing::warn!(
            document_id = claimed.document_id,
            "finalize не найденил ревизию: документ обновлён или удалён во время обработки"
        ),
        Err(e) => {
            // Ошибка не должна терять документ: attempts растёт, next_attempt_at уходит вперёд.
            let mut c = state.client().await?;
            release(&mut c, &claimed, &format!("{e:#}")).await?;
            tracing::error!(
                document_id = claimed.document_id,
                attempt = claimed.attempts,
                error = %format!("{e:#}"),
                "обработка упала"
            );
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_delay_grows_and_stays_bounded() {
        assert_eq!(retry_delay(1), Duration::from_secs(5));
        assert_eq!(retry_delay(2), Duration::from_secs(10));
        assert_eq!(retry_delay(3), Duration::from_secs(20));
        // Ограничение сверху: экспонента не должна доедать до часов.
        assert_eq!(retry_delay(20), RETRY_MAX);
    }
}

#[derive(Clone)]
struct Claimed {
    document_id: i64,
    bank: String,
    key: String,
    generation: i32,
    attempts: i32,
    claim_id: Uuid,
    markdown: String,
    /// `теги из key + \n + summary` — по этому тексту документ ищется целиком.
    retrieval: String,
}

/// Один заход за работой: забирает документ или `None`, если очередь пуста.
///
/// Нужен приёмочному тесту, который ловит конкурентный claim двух воркеров,
/// поэтому и видимость test-only: в проде ходит только `process_one`.
#[cfg(test)]
pub(crate) async fn claim_once(
    state: &Arc<AppState>,
) -> anyhow::Result<Option<(i64, String, String)>> {
    let mut client = state.client().await?;
    Ok(claim(&mut client)
        .await?
        .map(|c| (c.document_id, c.bank, c.key)))
}

/// Claim (§9): короткий transaction с advisory-локом и условным update.
async fn claim(client: &mut Client) -> anyhow::Result<Option<Claimed>> {
    let t = obs::start("worker_claim");
    let out = async {
        // Кандидат выбирается без блокировки строки: гонку закрывает advisory lock
        // и условие в update ниже.
        // query, а не query_opt: выборка возвращает до пяти кандидатов, и
        // query_opt на двух и более строках падает с «unexpected number of
        // rows» — то есть воркер умирал на непустой очереди из нескольких
        // документов. Берём первого, гонку закрывает advisory lock ниже.
        let candidates = client
            .query(
                "select id from documents
                 where (status = 'pending' or (status = 'processing' and lease_until < now()))
                   and attempts < $1
                   and (next_attempt_at is null or next_attempt_at <= now())
                 order by (next_attempt_at is null) desc, next_attempt_at nulls first, id
                 limit 5",
                &[&MAX_ATTEMPTS],
            )
            .await
            .context("claim: выборка кандидатов")?;
        let candidate: Option<i64> = candidates.first().map(|r| r.get(0));
        let Some(id) = candidate else {
            return Ok::<_, anyhow::Error>(None);
        };

        let tx = client.transaction().await?;
        // Одноаргументный вариант берёт bigint, поэтому id не усечается до int4.
        // Двухаргументный — это (int, int), и bigint в него не встанет.
        // Коллизий с блокировками миграций нет по построению: они используют
        //другую перегрузку, у неё в PostgreSQL отдельное пространство ключей.
        let locked: bool = tx
            .query_one(
                "select pg_try_advisory_xact_lock($1::bigint)",
                &[&id],
            )
            .await?
            .get(0);
        if !locked {
            // Документ уже забрал другой воркер — идём к следующему кандидату.
            tx.rollback().await?;
            return Ok(None);
        }

        let claim_id = Uuid::new_v4();
        let row = tx
            .query_opt(
                "update documents d
                    set status = 'processing',
                        claim_id = $2,
                        lease_until = now() + make_interval(secs => $3),
                        attempts = d.attempts + 1,
                        processing_started_at = now(),
                        next_attempt_at = now() + make_interval(secs => $4),
                        updated_at = now()
                   from banks b
                  where d.bank_id = b.id
                    and d.id = $1
                    and (d.status = 'pending' or (d.status = 'processing' and d.lease_until < now()))
                    and d.attempts < $5
                  returning b.key, d.attempts, d.generation, d.key, d.markdown, d.retrieval",
                &[
                    &id,
                    &claim_id,
                    &(LEASE.as_secs() as f64),
                    &(retry_delay(1).as_secs() as f64),
                    &MAX_ATTEMPTS,
                ],
            )
            .await?;
        let Some(row) = row else {
            // Условие не сошлось: документ успели забрать или перевести.
            tx.rollback().await?;
            return Ok(None);
        };
        tx.commit().await?;
        Ok(Some(Claimed {
            document_id: id,
            bank: row.get(0),
            key: row.get(3),
            generation: row.get(2),
            attempts: row.get(1),
            claim_id,
            markdown: row.get(4),
            retrieval: row.get(5),
        }))
    }
    .await;
    match out {
        Ok(r) => {
            t.ok();
            Ok(r)
        }
        Err(e) => {
            t.fail(&e);
            Err(e)
        }
    }
}

/// Нарезка и эмбеддинг вне транзакции (§9: inference не держит transaction).
///
/// Возвращает false, если finalize не нашёл свою ревизию: документ успели
/// обновить или удалить, и старый воркер обязан молча отступить.
async fn process(state: &Arc<AppState>, c: &Claimed) -> anyhow::Result<bool> {
    let t_chunk = obs::start("worker_chunk");
    let markdown = c.markdown.clone();
    let min = state.min_tokens();
    let max = state.max_tokens();
    let st_chunk = state.clone();
    let chunks = tokio::task::spawn_blocking(move || {
        chunk::chunk_markdown(
            &markdown,
            &|v| st_chunk.count_tokens(v),
            &|v, b| st_chunk.line_spans(v, b),
            min,
            max,
        )
    })
    .await?;
    let chunk_ms = t_chunk.ok();
    if chunks.is_empty() {
        anyhow::bail!("нарезка дала ноль чанков");
    }
    let tokens: usize = chunks.iter().map(|c| c.tokens).sum();

    let t_embed = obs::start("worker_embed");
    let batch = state.embed_batch_size();
    // Batches по embed_batch_size: один документ даёт больше чанков, чем влезает
    // в один batch, а очередь inference ограничена — ждём слот, а не теряем чанки.
    // Retrieval-текст документа едет в том же батче: один короткий текст сверху,
    // отдельного похода за inference не нужно.
    let mut texts: Vec<String> = chunks.iter().map(|c| c.plain.clone()).collect();
    texts.push(c.retrieval.clone());
    let mut embeddings: Vec<Vec<f32>> = Vec::with_capacity(texts.len());
    for part in texts.chunks(batch) {
        embeddings.extend(state.infer.encode(part.to_vec()).await?);
    }
    let embed_ms = t_embed.ok();
    // Последний элемент батча — документ, остальные — чанки.
    let doc_embedding = embeddings
        .pop()
        .expect("retrieval-текст всегда добавлен в батч");

    let rows: Vec<db::ChunkRow<'_>> = chunks
        .iter()
        .zip(&embeddings)
        .map(|(c, e)| db::ChunkRow {
            heading_path: &c.heading_path,
            markdown: &c.markdown,
            plain: &c.plain,
            tokens: c.tokens,
            embedding: e.as_slice(),
        })
        .collect();

    let mut client = state.client().await?;
    // Fencing: finalize проходит только при совпадении id + generation + claim_id.
    let written = finalize(&mut client, c, &rows, &doc_embedding).await?;

    tracing::info!(
        document_id = c.document_id,
        bank = %c.bank,
        key = %c.key,
        generation = c.generation,
        attempt = c.attempts,
        tokens,
        chunks = rows.len(),
        chunk_ms,
        embed_ms,
        embed_tokens_per_s = if embed_ms > 0 {
            (tokens as f64 / (embed_ms as f64 / 1000.0) * 10.0).round() / 10.0
        } else {
            0.0
        },
        superseded = !written,
        "документ проиндексирован воркером"
    );
    Ok(written)
}

/// Finalize в одной транзакции: чанки ревизии, удаление чужих ревизий, ready.
async fn finalize(
    client: &mut Client,
    c: &Claimed,
    rows: &[db::ChunkRow<'_>],
    doc_embedding: &[f32],
) -> anyhow::Result<bool> {
    let t = obs::start("worker_finalize");
    let out = async {
        let tx = client.transaction().await?;
        let bank_id: i64 = tx
            .query_one("select bank_id from documents where id = $1", &[&c.document_id])
            .await?
            .get(0);
        for (i, r) in rows.iter().enumerate() {
            tx.execute(
                "insert into chunks
                   (document_id, bank_id, generation, chunk_no, heading_path, markdown, plain, tokens, embedding)
                 values ($1, $2, $3, $4, $5, $6, $7, $8, $9::text::vector)
                 on conflict (document_id, generation, chunk_no) do update set
                   heading_path = excluded.heading_path,
                   markdown     = excluded.markdown,
                   plain        = excluded.plain,
                   tokens       = excluded.tokens,
                   embedding    = excluded.embedding",
                &[
                    &c.document_id,
                    &bank_id,
                    &c.generation,
                    &((i + 1) as i32),
                    &r.heading_path,
                    &r.markdown,
                    &r.plain,
                    &(r.tokens as i32),
                    &db::vector_literal(r.embedding),
                ],
            )
            .await?;
        }
        tx.execute(
            "delete from chunks where document_id = $1 and generation <> $2",
            &[&c.document_id, &c.generation],
        )
        .await?;
        // doc-embedding той же ревизии: fencing тот же, что у чанков.
        tx.execute(
            "update documents
                set doc_embedding = $2::text::vector
              where id = $1
                and generation = $3
                and claim_id = $4
                and status = 'processing'",
            &[
                &c.document_id,
                &db::vector_literal(doc_embedding),
                &c.generation,
                &c.claim_id,
            ],
        )
        .await?;

        // Fencing token: если claim сменился, ни одного документа не заденем.
        let ready = tx
            .execute(
                "update documents
                    set active_generation = $2,
                        status = 'ready',
                        last_error = null,
                        claim_id = null,
                        lease_until = null,
                        processed_at = now(),
                        updated_at = now()
                  where id = $1
                    and generation = $2
                    and claim_id = $3
                    and status = 'processing'",
                &[&c.document_id, &c.generation, &c.claim_id],
            )
            .await?;
        tx.commit().await?;
        Ok(ready > 0)
    }
    .await;
    match out {
        Ok(r) => {
            t.ok();
            Ok(r)
        }
        Err(e) => {
            t.fail(&e);
            Err(e)
        }
    }
}

async fn heartbeat(client: &mut Client, c: &Claimed) -> anyhow::Result<bool> {
    let n = client
        .execute(
            "update documents set lease_until = now() + make_interval(secs => $2)
              where id = $1 and claim_id = $3 and status = 'processing'",
            &[&c.document_id, &(LEASE.as_secs() as f64), &c.claim_id],
        )
        .await?;
    Ok(n > 0)
}

/// Освобождение после ошибки: attempts уже инкрементирован при claim,
/// поэтому здесь только статус, ошибка и задержка повтора.
///
/// исчерпание attempts переводит документ в `failed`, а не оставляет в
/// `pending`: иначе он навсегда исчезает из очереди и не попадает в
/// диагностический список `status=failed`.
async fn release(client: &mut Client, c: &Claimed, err: &str) -> anyhow::Result<()> {
    let exhausted = c.attempts >= MAX_ATTEMPTS;
    let status = if exhausted { "failed" } else { "pending" };
    let n = client
        .execute(
            "update documents
                set status = $2,
                    claim_id = null,
                    lease_until = null,
                    -- next_attempt_at NOT NULL: для failed берём now(), а не null.
                    -- С null этот update падал, и документ оставался в processing
                    -- навсегда — вместо обещанного failed.
                    next_attempt_at = case when $2 = 'failed' then now()
                                           else now() + make_interval(secs => $3) end,
                    last_error = left($4, 2000),
                    updated_at = now()
              where id = $1 and claim_id = $5",
            &[
                &c.document_id,
                &status,
                &(retry_delay(c.attempts).as_secs() as f64),
                &err,
                &c.claim_id,
            ],
        )
        .await?;
    if exhausted {
        tracing::error!(
            document_id = c.document_id,
            attempts = c.attempts,
            max_attempts = MAX_ATTEMPTS,
            "попытки исчерпаны, документ переведён в failed"
        );
    }
    if n == 0 {
        // claim сменился: этот воркер уже не владелец, ничего не трогаем.
        tracing::warn!(
            document_id = c.document_id,
            "release не задел строку: claim уже чужой"
        );
    }
    Ok(())
}
