use std::path::Path;

use anyhow::Context;
use tokio_postgres::{Client, NoTls};

/// Ссылка на документ после фаза 1. Нужна для fenced finalize:
/// worker не имеет права записать чанки, если ревизию уже перервали.
#[derive(Debug, Clone, Copy)]
pub struct DocRef {
    pub document_id: i64,
    pub bank_id: i64,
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
}

pub struct ChunkRow<'a> {
    pub heading_path: &'a str,
    pub markdown: &'a str,
    pub plain: &'a str,
    pub tokens: usize,
    pub embedding: &'a [f32],
}

/// Фаза 1 (§9 Create/update): банк + документ как `pending`, `generation`
/// растёт, `attempts` сбрасывается, старый claim отзывается.
///
/// `active_generation` не трогается — поиску остаётся видимой предыдущая
/// готовая ревизия.
/// Существует ли банк. Автосоздания больше нет: загрузка в несуществующий
/// банк — 404, а не новый банк от опечатки в пути.
pub async fn bank_exists(client: &mut Client, bank: &str) -> anyhow::Result<bool> {
    Ok(client
        .query_opt("select 1 from banks where key = $1", &[&bank])
        .await?
        .is_some())
}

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
                   (bank_id, key, markdown, title, bytes, content_hash, status, next_attempt_at)
                 values ($1, $2, $3, $4, $5, $6, 'pending', now())
                 on conflict (bank_id, key) do update set
                   markdown      = excluded.markdown,
                   title         = excluded.title,
                   bytes         = excluded.bytes,
                   content_hash  = excluded.content_hash,
                   generation    = documents.generation + 1,
                   status        = 'pending',
                   attempts      = 0,
                   next_attempt_at = now(),
                   claim_id      = null,
                   lease_until   = null,
                   last_error    = null,
                   updated_at    = now()
                 returning id, bank_id, generation",
                &[
                    &bank,
                    &doc.key,
                    &doc.markdown,
                    &doc.title,
                    &(doc.bytes as i32),
                    &doc.content_hash,
                ],
            )
            .await
            .context("upsert документа")
            .map(|r| DocRef {
                document_id: r.get(0),
                bank_id: r.get(1),
                generation: r.get(2),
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

/// Текущее состояние документа: нужен, чтобы не пересчитывать эмбеддинги
/// для контента, который уже лежит в базе в готовой ревизии (§9 шаг 4).
pub async fn ready_hash(
    client: &mut Client,
    bank: &str,
    key: &str,
) -> anyhow::Result<Option<String>> {
    let row = client
        .query_opt(
            "select d.content_hash from documents d join banks b on b.id = d.bank_id
             where b.key = $1 and d.key = $2 and d.status = 'ready'
               and d.active_generation is not null",
            &[&bank, &key],
        )
        .await?;
    Ok(row.map(|r| r.get(0)))
}

/// Фаза 2 (§9 Process/finalize): чанки ревизии и перевод документа в `ready`.
///
/// Чанки предыдущих ревизий удаляются здесь же, в той же транзакции, поэтому
/// в базе никогда не остаётся двух видимых ревизий одного документа.
pub async fn finalize_document(
    client: &mut Client,
    d: &DocRef,
    chunks: &[ChunkRow<'_>],
) -> anyhow::Result<()> {
    let t = crate::obs::start("db_finalize_document");
    let out = async {
        let tx = client.transaction().await.context("транзакция finalize")?;
        tx.execute(
            "delete from chunks where document_id = $1 and generation <> $2",
            &[&d.document_id, &d.generation],
        )
        .await
        .context("удаление чужих ревизий")?;

        for (i, c) in chunks.iter().enumerate() {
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
                    &d.document_id,
                    &d.bank_id,
                    &d.generation,
                    &((i + 1) as i32),
                    &c.heading_path,
                    &c.markdown,
                    &c.plain,
                    &(c.tokens as i32),
                    &vector_literal(c.embedding),
                ],
            )
            .await
            .context("вставка чанка")?;
        }

        tx.execute(
            "update documents
                set active_generation = $2,
                    status = 'ready',
                    last_error = null,
                    claim_id = null,
                    lease_until = null,
                    processed_at = now(),
                    updated_at = now()
              where id = $1",
            &[&d.document_id, &d.generation],
        )
        .await
        .context("перевод в ready")?;
        tx.commit().await.context("commit finalize")
    }
    .await;
    match out {
        Ok(()) => {
            t.ok();
            Ok(())
        }
        Err(e) => {
            t.fail(&e);
            Err(e)
        }
    }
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
pub async fn connect_migrated(url: &str, migrations: &Path) -> anyhow::Result<Client> {
    let (mut client, conn) = tokio_postgres::connect(url, NoTls).await?;
    tokio::spawn(async move {
        if let Err(e) = conn.await {
            tracing::error!(error = %e, "соединение с PostgreSQL закрыто");
        }
    });
    crate::migrate::apply(&mut client, migrations).await?;
    Ok(client)
}
