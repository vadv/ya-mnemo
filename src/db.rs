use anyhow::Context;
use tokio_postgres::{Client, NoTls};

/// Ссылка на документ после фаза 1. Нужна для fenced finalize:
/// worker не имеет права записать чанки, если ревизию уже перервали.
#[derive(Debug, Clone, Copy)]
pub struct DocRef {
    pub document_id: i64,
    pub generation: i32,
}

pub struct NewDocument<'a> {
    /// Ключ банка: логический контекст, создаётся явно.
    pub bank: &'a str,
    /// Ключ документа внутри банка; может содержать слэши.
    pub key: &'a str,
    pub markdown: &'a str,
    pub title: &'a str,
    pub bytes: usize,
    pub content_hash: &'a str,
    /// Поисковая выжимка от агента: индексируется вместе с `key`.
    pub summary: &'a str,
    /// `теги из key + "\n" + summary` — текст, по которому документ ищется.
    pub retrieval: &'a str,
}

pub struct ChunkRow<'a> {
    pub heading_path: &'a str,
    pub markdown: &'a str,
    pub plain: &'a str,
    pub tokens: usize,
    pub embedding: &'a [f32],
}

/// Существует ли банк. Автосоздания больше нет: загрузка в несуществующий
/// банк — 404, а не новый банк от опечатки в пути.
pub async fn bank_exists(client: &mut Client, bank: &str) -> anyhow::Result<bool> {
    Ok(client
        .query_opt("select 1 from banks where key = $1", &[&bank])
        .await?
        .is_some())
}

/// Фаза 1 (§9 Create/update): банк + документ как `pending`, `generation`
/// растёт, `attempts` сбрасывается, старый claim отзывается.
///
/// `active_generation` не трогается — поиску остаётся видимой предыдущая
/// готовая ревизия.
pub async fn begin_document(client: &mut Client, doc: &NewDocument<'_>) -> anyhow::Result<DocRef> {
    let t = crate::obs::start("db_begin_document");
    let out = async {
        // Банк обязан существовать: его создаёт админ (§10). Автосоздание
        // здесь означало бы, что любой ключ пишет в неограниченное число
        // новых банков, а «список банков» превращался в мусор от опечаток.
        let bank: i64 = client
            .query_one("select id from banks where key = $1", &[&doc.bank])
            .await
            .with_context(|| format!("банк {} не найден", doc.bank))?
            .get(0);

        client
            .query_one(
                "insert into documents
                   (bank_id, key, markdown, title, bytes, content_hash, summary, retrieval, status, next_attempt_at)
                 values ($1, $2, $3, $4, $5, $6, $7, $8, 'pending', now())
                 on conflict (bank_id, key) do update set
                   markdown      = excluded.markdown,
                   title         = excluded.title,
                   bytes         = excluded.bytes,
                   content_hash  = excluded.content_hash,
                   summary       = excluded.summary,
                   retrieval     = excluded.retrieval,
                   -- doc-embedding прошлой ревизии не ранжирует новую выдачу:
                   -- пока воркер не посчитал новый, документ ищется только по FTS.
                   doc_embedding = null,
                   generation    = documents.generation + 1,
                   status        = 'pending',
                   attempts      = 0,
                   next_attempt_at = now(),
                   claim_id      = null,
                   lease_until   = null,
                   last_error    = null,
                   updated_at    = now()
                 returning id, generation",
                &[
                    &bank,
                    &doc.key,
                    &doc.markdown,
                    &doc.title,
                    &(doc.bytes as i32),
                    &doc.content_hash,
                    &doc.summary,
                    &doc.retrieval,
                ],
            )
            .await
            .context("upsert документа")
            .map(|r| DocRef {
                document_id: r.get(0),
                generation: r.get(1),
            })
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

/// Готовая ревизия документа: `content_hash` и `summary`. Нужны, чтобы не
/// пересчитывать эмбеддинги для контента, который уже лежит в базе (§9 шаг 4).
///
/// `summary` в паре не для красоты: правка только выжимки при том же тексте —
/// это тоже причина переиндексировать документ, и no-op по одному hash её бы
/// проглотил.
pub async fn ready_state(
    client: &mut Client,
    bank: &str,
    key: &str,
) -> anyhow::Result<Option<(String, String)>> {
    let row = client
        .query_opt(
            "select d.content_hash, d.summary from documents d join banks b on b.id = d.bank_id
             where b.key = $1 and d.key = $2 and d.status = 'ready'
               and d.active_generation is not null",
            &[&bank, &key],
        )
        .await?;
    Ok(row.map(|r| (r.get(0), r.get(1))))
}

/// Документ целиком исчезает из поиска и из stats (§9 Delete).
/// Читается обработчиком DELETE на этапе 5.
#[allow(dead_code)]
pub async fn delete_document(client: &mut Client, bank: &str, key: &str) -> anyhow::Result<bool> {
    let t = crate::obs::start("db_delete_document");
    let out = client
        .execute(
            "delete from documents d using banks b
             where b.id = d.bank_id and b.key = $1 and d.key = $2",
            &[&bank, &key],
        )
        .await
        .context("удаление документа");
    match out {
        Ok(n) => {
            t.ok();
            Ok(n > 0)
        }
        Err(e) => {
            t.fail(&e);
            Err(e)
        }
    }
}

pub fn vector_literal(v: &[f32]) -> String {
    let mut s = String::with_capacity(v.len() * 12);
    s.push('[');
    for (i, x) in v.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!("{x:.6}"));
    }
    s.push(']');
    s
}

/// Применяет миграции и возвращает соединение. Единая точка входа и для
/// сервиса, и для CLI: единственный источник истины по схеме — миграции.
pub async fn connect_migrated(url: &str) -> anyhow::Result<Client> {
    let (mut client, conn) = tokio_postgres::connect(url, NoTls).await?;
    tokio::spawn(async move {
        if let Err(e) = conn.await {
            tracing::error!(error = %e, "соединение с PostgreSQL закрыто");
        }
    });
    crate::migrate::apply(&mut client).await?;
    Ok(client)
}
