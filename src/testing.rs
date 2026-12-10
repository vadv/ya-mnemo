//! Тестовые двойники, не входящие в продукт.
//!
//! [`Fake`] заменяет BGE-M3 детерминированным bag-of-words: одинаковый текст
//! даёт одинаковый вектор, общий текст — больший косинус. Этого достаточно,
//! чтобы гонять весь сервис (API → воркер → PostgreSQL → гибридный поиск) без
//! весов и токенизатора: качество модели проверяется отдельно, как продуктовая
//! метрика, а не юнит-тестом.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

/// Размерность как у production — чтобы проверки размерности в сервисе
/// оставались осмысленными.
pub const DIM: usize = 1024;

#[derive(Default)]
pub struct Fake;

impl Fake {
    pub fn new() -> Self {
        Self
    }

    /// Слово → детерминированный знак и позиция в векторе.
    fn slot(word: &str) -> (usize, f32) {
        let mut h = DefaultHasher::new();
        word.hash(&mut h);
        let v = h.finish();
        let sign = if v >> 63 == 0 { 1.0 } else { -1.0 };
        ((v as usize) % DIM, sign)
    }
}

impl crate::infer::Embedder for Fake {
    fn dim(&self) -> usize {
        DIM
    }

    fn encode(&self, texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>> {
        Ok(texts.iter().map(|t| self.vector(t)).collect())
    }

    fn count(&self, text: &str) -> usize {
        // Приближение: слова. Точное число токенов — забота production-модели.
        text.split_whitespace().count().max(1)
    }

    fn spans(&self, text: &str, budget: usize) -> Vec<std::ops::Range<usize>> {
        let budget = budget.max(1);
        // Границы слов по байтовым смещениям: пробелы между словами отбрасываются.
        let mut words: Vec<std::ops::Range<usize>> = Vec::new();
        let mut start: Option<usize> = None;
        for (i, c) in text.char_indices() {
            if c.is_whitespace() {
                if let Some(s) = start.take() {
                    words.push(s..i);
                }
            } else if start.is_none() {
                start = Some(i);
            }
        }
        if let Some(s) = start {
            words.push(s..text.len());
        }

        let mut spans: Vec<std::ops::Range<usize>> = words
            .chunks(budget)
            .map(|g| g.first().unwrap().start..g.last().unwrap().end)
            .collect();
        if spans.is_empty() {
            spans.push(0..text.len());
        }
        spans
    }
    fn load(&self) -> anyhow::Result<()> {
        Ok(())
    }

    fn unload(&self) {}
}

impl Fake {
    /// Bag-of-words по детерминированным слотам, приведённый к единичной норме.
    pub fn vector(&self, text: &str) -> Vec<f32> {
        let mut v = vec![0f32; DIM];
        for w in text.split_whitespace() {
            let (slot, sign) = Self::slot(&w.to_lowercase());
            v[slot] += sign;
        }
        let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 0.0 {
            v.iter_mut().for_each(|x| *x /= norm);
        }
        v
    }
}

/// Счётчик вызовов load/unload: proving, что TTL-логика executor'а работает.
pub struct CountingFake {
    inner: Fake,
    loads: std::sync::atomic::AtomicU64,
    unloads: std::sync::atomic::AtomicU64,
}

impl Default for CountingFake {
    fn default() -> Self {
        Self::new()
    }
}

impl CountingFake {
    pub fn new() -> Self {
        Self {
            inner: Fake::new(),
            loads: std::sync::atomic::AtomicU64::new(0),
            unloads: std::sync::atomic::AtomicU64::new(0),
        }
    }

    pub fn loads(&self) -> u64 {
        self.loads.load(std::sync::atomic::Ordering::Relaxed)
    }
    pub fn unloads(&self) -> u64 {
        self.unloads.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl crate::infer::Embedder for CountingFake {
    fn dim(&self) -> usize {
        self.inner.dim()
    }
    fn encode(&self, texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>> {
        self.inner.encode(texts)
    }
    fn count(&self, text: &str) -> usize {
        self.inner.count(text)
    }
    fn spans(&self, text: &str, budget: usize) -> Vec<std::ops::Range<usize>> {
        self.inner.spans(text, budget)
    }
    fn load(&self) -> anyhow::Result<()> {
        self.loads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
    fn unload(&self) {
        self.unloads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Подъём сервиса без модели: пул, миграции, executor с [`Fake`] и воркер.
/// HTTP-слушателя нет — тесты ходят в роутер через `tower::ServiceExt::oneshot`.
/// Подъём сервиса без модели: пул, миграции, executor с данным двойником и
/// воркер. HTTP-слушателя нет — тесты дёргают роутер через `oneshot`.
///
/// База очищается перед стартом: приёмочные тесты работают с одной базой,
/// и следы предыдущего теста были бы неожиданными.
pub async fn boot_with(
    db_url: &str,
    embedder: Arc<dyn crate::infer::Embedder>,
    max_pending: usize,
) -> anyhow::Result<Arc<crate::service::AppState>> {
    use deadpool_postgres::{Config as PgConfig, Runtime};
    use tokio_postgres::NoTls;

    // Миграции — через отдельное соединение: advisory lock сессионный.
    // Порядок важен: на совсем пустой базе truncate ещё не чему делать,
    // поэтому сначала миграции, и только потом очистка.
    let mut boot = crate::migrate::connect_raw(db_url).await?;
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("sql/migrations");
    crate::migrate::apply(&mut boot, &dir).await?;
    boot.batch_execute("truncate chunks, documents, banks restart identity cascade")
        .await?;
    drop(boot);

    let mut pg = PgConfig::new();
    pg.url = Some(db_url.to_string());
    let db = pg.create_pool(Some(Runtime::Tokio1), NoTls)?;

    let state = Arc::new(crate::service::AppState {
        db,
        // TTL ноль: выгрузка весов не должна влиять на приёмочные тесты.
        infer: crate::infer::Executor::spawn(embedder, std::time::Duration::ZERO),
        ready: std::sync::atomic::AtomicBool::new(true),
        min_tokens: 1,
        max_tokens: 800,
        max_pending_documents: max_pending as i64,
        embed_batch_size: 8,
        cpu_threads: 2,
        started_at: std::time::Instant::now(),
        requests: std::sync::atomic::AtomicU64::new(0),
    });
    crate::worker::spawn(state.clone());
    Ok(state)
}

/// Тот же [`boot_with`], но с детерминированным [`Fake`] вместо модели.
pub async fn boot_without_model(db_url: &str) -> anyhow::Result<Arc<crate::service::AppState>> {
    boot_with(db_url, Arc::new(Fake::new()), 1000).await
}

/// URL тестовой БД из окружения; `None` — тесты с PostgreSQL пропускаются.
pub fn test_database_url() -> Option<String> {
    std::env::var("MNEMO_TEST_DATABASE_URL")
        .ok()
        .filter(|s| !s.is_empty())
}

/// Ждёт, пока документ дойдёт до `ready`; `Err` — по таймауту.
pub async fn wait_ready(
    state: &crate::service::AppState,
    bank: &str,
    key: &str,
    timeout: std::time::Duration,
) -> anyhow::Result<String> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let client = state.client().await?;
        let row = client
            .query_opt(
                "select d.status from documents d join banks b on b.id = d.bank_id
                 where b.key = $1 and d.key = $2",
                &[&bank, &key],
            )
            .await?;
        if let Some(r) = row {
            let status: String = r.get(0);
            if status == "ready" {
                return Ok(status);
            }
            if status == "failed" {
                anyhow::bail!("документ {bank}/{key} упал в failed");
            }
        }
        if tokio::time::Instant::now() >= deadline {
            anyhow::bail!("документ {bank}/{key} не дошёл до ready за {:?}", timeout);
        }
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    }
}

// ── HTTP-хелперы для приёмочных тестов ───────────────────────────────────────
//
// Одни и те же для e2e и acceptance: тест дёргает роутер, а не внутренний API.

use tower::ServiceExt as _;

/// Загрузка документа через HTTP-роутер так же, как это делает клиент.
pub async fn upload(app: &axum::Router, bank: &str, key: &str, md: &str) -> axum::http::StatusCode {
    let req = axum::http::Request::builder()
        .method("PUT")
        .uri(format!("/v1/banks/{bank}/documents/{key}"))
        .header("content-type", "text/markdown")
        .body(axum::body::Body::from(md.to_string()))
        .unwrap();
    app.clone().oneshot(req).await.unwrap().status()
}

/// POST с JSON-телом: поиск и другие эндпоинты с телом.
pub async fn post_json(
    app: &axum::Router,
    uri: &str,
    body: &str,
) -> (axum::http::StatusCode, String) {
    let req = axum::http::Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).to_string())
}

/// GET без тела: коды и машиночитаемые ошибки смотрим тоже через роутер.
pub async fn get_json(app: &axum::Router, uri: &str) -> (axum::http::StatusCode, String) {
    let req = axum::http::Request::builder()
        .method("GET")
        .uri(uri)
        .body(axum::body::Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).to_string())
}

/// Удаление документа.
pub async fn delete_doc(app: &axum::Router, bank: &str, key: &str) -> axum::http::StatusCode {
    let req = axum::http::Request::builder()
        .method("DELETE")
        .uri(format!("/v1/banks/{bank}/documents/{key}"))
        .body(axum::body::Body::empty())
        .unwrap();
    app.clone().oneshot(req).await.unwrap().status()
}

pub fn sha256(v: &str) -> String {
    format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(v.as_bytes()))
}

/// Приёмочные тесты сериализуются: все они работают с одной тестовой базой,
/// и параллельный `cargo test` обрезал бы чужие строки в таблице.
static DB_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub async fn db_lock() -> tokio::sync::MutexGuard<'static, ()> {
    DB_LOCK.lock().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infer::Embedder as _;

    #[test]
    fn identical_text_gives_identical_vector_and_shared_words_give_similarity() {
        let f = Fake::new();
        let a = f.vector("postgres настройка wal архивация");
        assert_eq!(a, f.vector("postgres настройка wal архивация"));
        let norm: f64 = a
            .iter()
            .map(|x| (*x as f64) * (*x as f64))
            .sum::<f64>()
            .sqrt();
        assert!((norm - 1.0).abs() < 1e-5, "норма {norm}");

        // Общий предмет — больше сходства, чем у чужого текста.
        let cos = |x: &Vec<f32>, y: &Vec<f32>| {
            x.iter()
                .zip(y)
                .map(|(a, b)| (*a as f64) * (*b as f64))
                .sum::<f64>()
        };
        let related = cos(&a, &f.vector("архивация wal настройка postgres"));
        let unrelated = cos(&a, &f.vector("кулинария рецепты тесто"));
        assert!(related > unrelated, "{related} не больше {unrelated}");
    }

    #[test]
    fn spans_split_by_words_and_cover_the_text() {
        let f = Fake::new();
        let text = (0..200)
            .map(|i| format!("слово{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let spans = f.spans(&text, 50);
        assert!(spans.len() > 1);
        assert_eq!(spans.first().unwrap().start, 0);
        assert_eq!(spans.last().unwrap().end, text.len());
        for r in &spans {
            assert_eq!(f.count(&text[r.clone()]), 50);
        }
    }
}
