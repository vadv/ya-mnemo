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

/// Выданный ключ: полный ключ виден один раз, дальше только id.
pub struct BankKey {
    pub key: String,
    pub key_id: String,
}

/// Тестовый сервис: состояние, роутер и админский ключ.
///
/// Тест дёргает HTTP-роутер, а не внутренние функции: и auth-слой попадает в
/// проверку, как в проде.
pub struct TestApp {
    pub state: Arc<crate::service::AppState>,
    app: axum::Router,
    pub admin_key: String,
}

impl TestApp {
    /// Полный запрос с админским ключом: для редких случаев, когда готовых
    /// хелперов не хватает.
    pub async fn send(
        &self,
        req: axum::http::Request<axum::body::Body>,
    ) -> axum::response::Response {
        self.app.clone().oneshot(req).await.unwrap()
    }

    fn req(
        &self,
        method: &str,
        uri: &str,
        body: Option<String>,
        with_key: bool,
    ) -> axum::http::Request<axum::body::Body> {
        let mut b = axum::http::Request::builder().method(method).uri(uri);
        if let Some(h) = b.headers_mut() {
            h.insert(
                axum::http::header::CONTENT_TYPE,
                "application/json".parse().unwrap(),
            );
            if with_key {
                h.insert(
                    axum::http::header::AUTHORIZATION,
                    format!("Bearer {}", self.admin_key).parse().unwrap(),
                );
            }
        }
        b.body(axum::body::Body::from(body.unwrap_or_default()))
            .unwrap()
    }

    /// Загрузка документа: 202 при постановке в очередь.
    ///
    /// Выжимка выводится из заголовка: тестам достаточно, чтобы документ прошёл
    /// валидацию. Для проб на поиск по `key`/`summary` есть `upload_with`.
    pub async fn upload(&self, bank: &str, key: &str, md: &str) -> axum::http::StatusCode {
        self.upload_with(bank, key, &summary_from(md), md).await
    }

    /// Загрузка с явной выжимкой.
    pub async fn upload_with(
        &self,
        bank: &str,
        key: &str,
        summary: &str,
        md: &str,
    ) -> axum::http::StatusCode {
        let req = self.req(
            "PUT",
            &format!("/v1/banks/{bank}/documents/{key}"),
            Some(serde_json::json!({ "summary": summary, "text": md }).to_string()),
            true,
        );
        self.send(req).await.status()
    }
    pub async fn post_json(&self, uri: &str, body: &str) -> (axum::http::StatusCode, String) {
        let req = self.req("POST", uri, Some(body.to_string()), true);
        self.parsed(self.send(req).await).await
    }

    pub async fn get_json(&self, uri: &str) -> (axum::http::StatusCode, String) {
        let req = self.req("GET", uri, None, true);
        self.parsed(self.send(req).await).await
    }

    pub async fn delete_doc(&self, bank: &str, key: &str) -> axum::http::StatusCode {
        let req = self.req(
            "DELETE",
            &format!("/v1/banks/{bank}/documents/{key}"),
            None,
            true,
        );
        self.send(req).await.status()
    }

    /// Тот же сервис, но под другим ключом.
    ///
    /// Изоляция по банкам и отзыв проверяются без дублирования хелперов:
    /// клон дешёвый, роутер и состояние разделяются.
    pub fn as_key(&self, key: &str) -> TestApp {
        TestApp {
            state: self.state.clone(),
            app: self.app.clone(),
            admin_key: key.to_string(),
        }
    }

    pub async fn parsed(&self, resp: axum::response::Response) -> (axum::http::StatusCode, String) {
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).to_string())
    }

    /// Создание банка админским ключом: с removal автосоздания это
    /// единственная дорога к новому банку.
    pub async fn create_bank(&self, bank: &str) -> axum::http::StatusCode {
        self.post_json("/v1/banks", &format!("{{\"key\":\"{bank}\"}}"))
            .await
            .0
    }

    /// Банковский ключ для уже созданного банка: полный ключ и его id.
    pub async fn bank_key(&self, bank: &str, label: &str) -> BankKey {
        let (status, body) = self
            .post_json(
                "/v1/admin/keys",
                &format!("{{\"scope\":\"bank\",\"bank\":\"{bank}\",\"label\":\"{label}\"}}"),
            )
            .await;
        assert_eq!(
            status,
            axum::http::StatusCode::CREATED,
            "ключ не выдан: {body}"
        );
        let v = serde_json::from_str::<serde_json::Value>(&body).unwrap();
        BankKey {
            key: v
                .get("key")
                .and_then(|x| x.as_str())
                .expect("нет полного ключа")
                .to_string(),
            key_id: v
                .get("key_id")
                .and_then(|x| x.as_str())
                .expect("нет key_id")
                .to_string(),
        }
    }
}

/// Выжимка из первой строки: заглушка для тестов, которым `summary` нужна, чтобы
/// документ просто прошёл валидацию.
fn summary_from(md: &str) -> String {
    md.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| l.trim_start_matches('#').trim().to_string())
        .filter(|l| !l.is_empty())
        .unwrap_or_else(|| "документ".to_string())
}
/// Подъём сервиса без модели: пул, миграции, executor с данным двойником,
/// воркер и админский ключ. HTTP-слушателя нет — тесты дёргают роутер.
///
/// База очищается перед стартом: приёмочные тесты работают с одной базой,
/// и следы предыдущего теста были бы неожиданными.
pub async fn boot_with(
    db_url: &str,
    embedder: Arc<dyn crate::infer::Embedder>,
    max_pending: usize,
) -> anyhow::Result<TestApp> {
    use deadpool_postgres::{Config as PgConfig, Runtime};
    use tokio_postgres::NoTls;
    // Миграции — через отдельное соединение: advisory lock сессионный.
    // Порядок важен: на совсем пустой базе truncate ещё не чему делать,
    // поэтому сначала миграции, и только потом очистка.
    let mut boot = crate::migrate::connect_raw(db_url).await?;
    crate::migrate::apply(&mut boot).await?;
    boot.batch_execute("truncate chunks, documents, banks, api_keys restart identity cascade")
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
        weak_cos: 0.5,
        max_pending_documents: max_pending as i64,
        embed_batch_size: 8,
        cpu_threads: 2,
        started_at: std::time::Instant::now(),
        requests: std::sync::atomic::AtomicU64::new(0),
    });
    // Админский ключ — как в проде: только через CLI, в тесте тем же кодом.
    let admin_key = crate::auth::generate();
    state
        .client()
        .await?
        .execute(
            "insert into api_keys (prefix, hash, scope, label) values ($1, $2, 'admin', 'test')",
            &[
                &crate::auth::prefix_of(&admin_key),
                &crate::auth::hash(&admin_key),
            ],
        )
        .await?;
    crate::worker::spawn(state.clone());
    let app = crate::api::router(state.clone());
    Ok(TestApp {
        state,
        app,
        admin_key,
    })
}

/// Тот же [`boot_with`], но с детерминированным [`Fake`] вместо модели.
pub async fn boot_without_model(db_url: &str) -> anyhow::Result<TestApp> {
    boot_with(db_url, Arc::new(Fake::new()), 1000).await
}

/// URL тестовой БД из окружения; `None` — тесты с PostgreSQL пропускаются.
pub fn test_database_url() -> Option<String> {
    std::env::var("MNEMO_TEST_DATABASE_URL")
        .ok()
        .filter(|s| !s.is_empty())
}

/// Тот же URL, но при `MNEMO_REQUIRE_TEST_DB=1` отсутствие — падение.
///
/// Тихий пропуск удобен локально и опасен в CI: зелёный прогон с
/// невыполненными приёмочными тестами хуже красного.
pub fn test_database_url_strict() -> Option<String> {
    match test_database_url() {
        Some(url) => Some(url),
        None if std::env::var("MNEMO_REQUIRE_TEST_DB").is_ok() => panic!(
            "MNEMO_REQUIRE_TEST_DB=1, но MNEMO_TEST_DATABASE_URL не задан: \
             приёмочные тесты не выполнились"
        ),
        None => None,
    }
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

use tower::ServiceExt as _;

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
