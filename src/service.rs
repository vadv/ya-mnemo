use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::Context;
use deadpool_postgres::{Config as PgConfig, Pool};
use tokio_postgres::NoTls;

use crate::api;
use crate::config::Config;
use crate::obs;

/// Таймаут получения соединения: обычные запросы, не startup-проверка (§13).
const CLIENT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

pub struct AppState {
    pub db: Pool,
    /// Единственный путь к inference; веса принадлежат executor'у (§7).
    pub infer: Arc<crate::infer::Executor>,
    pub(crate) ready: AtomicBool,
    /// Настройки, нужные обработчикам: лимиты нарезки и admission control.
    pub min_tokens: usize,
    pub max_tokens: usize,
    /// Порог cosine, ниже которого выдача без лексических совпадений считается
    /// неточной (см. `Config::weak_cos`).
    pub weak_cos: f64,
    pub(crate) max_pending_documents: i64,
    pub(crate) embed_batch_size: usize,
    pub(crate) cpu_threads: usize,
    pub(crate) started_at: std::time::Instant,
    pub(crate) requests: std::sync::atomic::AtomicU64,
}

impl AppState {
    /// Соединение из пула на время одной операции.
    /// Соединение из пула на время одной операции.
    ///
    /// Бounded по времени (§13): без таймаута исчерпанный пул или мёртвое
    /// соединение превращает каждый запрос в бесконечное ожидание. Возврат
    /// `retryable`, потому что состояние временное.
    pub async fn client(&self) -> anyhow::Result<deadpool_postgres::Object> {
        match tokio::time::timeout(CLIENT_TIMEOUT, self.db.get()).await {
            Err(_) => Err(anyhow::Error::new(crate::error::PoolTimeout)),
            Ok(r) => r.context("соединение из пула (пул исчерпан?)"),
        }
    }

    pub fn next_request_id(&self) -> String {
        // Короткий идентификатор: на порядок длиннее не нужно, а коллизий
        // в пределах одного процесса не бывает в принципе.
        format!(
            "req-{:016x}",
            self.requests.fetch_add(1, Ordering::Relaxed) + 1
        )
    }

    /// Границы кусков строки для разреза oversized-юнита.
    pub fn line_spans(&self, v: &str, budget: usize) -> Vec<std::ops::Range<usize>> {
        self.infer.line_spans(v, budget)
    }

    pub fn count_tokens(&self, v: &str) -> usize {
        self.infer.count_tokens(v)
    }

    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }
    pub fn uptime_secs(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }
    pub fn cpu_threads(&self) -> usize {
        self.cpu_threads
    }
    pub fn max_pending_documents(&self) -> i64 {
        self.max_pending_documents
    }
    pub fn embed_batch_size(&self) -> usize {
        self.embed_batch_size
    }

    pub fn min_tokens(&self) -> usize {
        self.min_tokens
    }
    pub fn max_tokens(&self) -> usize {
        self.max_tokens
    }
}

/// Порядок старта фиксирован (§5 architecture.md): конфиг → CPU pool →
/// PostgreSQL → миграции → модель и self-check → HTTP listener → readiness.
///
/// Каждая фаза логируется с длительностью; при падении в main печатается
/// последняя завершённая фаза, поэтому по логу видно, на чём встал процесс.
pub async fn run(cfg: &Config) -> anyhow::Result<()> {
    let mut ph = obs::Phases::new();
    match boot(cfg, &mut ph).await {
        Ok(()) => Ok(()),
        Err(e) => {
            // Последняя завершённая фаза — то, на чём встал процесс.
            tracing::error!(error = %format!("{e:#}"), last_completed_phase = ph.last(), "сервис не запущен");
            Err(e)
        }
    }
}

async fn boot(cfg: &Config, ph: &mut obs::Phases) -> anyhow::Result<()> {
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        cpu_threads = cfg.cpu_threads,
        batch_size = cfg.embed_batch_size(),
        db_max_connections = cfg.db_max_connections(),
        idle_ttl_secs = cfg.model_idle_ttl().as_secs(),
        idle_unload = if cfg.model_idle_ttl().is_zero() { "выключена" } else { "включена" },
        max_pending_documents = cfg.max_pending_documents(),
        model_dir = %cfg.model_dir.display(),
        http_addr = %cfg.http_addr(),
        "конфигурация принята"
    );
    ph.step("config");

    let t = obs::start("cpu_pool");
    rayon::ThreadPoolBuilder::new()
        .num_threads(cfg.cpu_threads)
        .build_global()
        .context("построение Rayon pool")?;
    t.ok();
    ph.step("cpu_pool");

    let mut pg = PgConfig::new();
    pg.url = Some(
        cfg.database_url
            .clone()
            .context("database_url проверен при валидации")?,
    );

    let t = obs::start("db_pool_create");
    let max_size = cfg.db_max_connections();
    let db: Pool = pg
        .builder(NoTls)
        .context("конфигурация пула соединений")?
        // Без явного max_size deadpool берёт cpu_count * 2, и настройка из
        // конфига молча не действует.
        .max_size(max_size)
        .runtime(deadpool_postgres::Runtime::Tokio1)
        .build()
        .context("создание пула соединений")?;
    t.ok();

    // Пул не открывает соединение сразу, поэтому первый get() и есть
    // проверка доступности PostgreSQL.
    let t = obs::start("db_connect");
    let probe = db.get().await.context("подключение к PostgreSQL")?;
    drop(probe);
    t.ok();
    ph.step("db_connect");

    // Миграции — через отдельное соединение: session-level advisory lock
    // принадлежит соединению, пулу его держать нельзя.
    let t = obs::start("migrate");
    let mut boot = crate::migrate::connect_raw(cfg.database_url.as_deref().unwrap())
        .await
        .context("соединение для миграций")?;
    let applied = match crate::migrate::apply(&mut boot).await {
        Ok(v) => v,
        Err(e) => {
            t.fail(&e);
            return Err(e).context("применение миграций");
        }
    };
    drop(boot);
    t.ok();
    tracing::info!(
        applied = ?applied,
        already_up_to_date = applied.is_empty(),
        "миграции применены"
    );
    ph.step("migrations");

    // Executor создаётся до readiness: он единственный владелец весов. Токенизатор
    // грузится сразу, веса — при первом encode.
    let t = obs::start("executor_spawn");
    let embedder: Arc<dyn crate::infer::Embedder> =
        Arc::new(crate::embed::Candle::new(&cfg.model_dir).context("модель")?);
    let dim = embedder.dim();
    let infer = crate::infer::Executor::spawn(embedder, cfg.model_idle_ttl());
    t.ok();

    let t = obs::start("model_self_check");
    let probe = infer
        .encode(vec!["mnemo startup self-check".to_string()])
        .await
        .context("self-check encode")?
        .remove(0);
    anyhow::ensure!(
        probe.len() == dim,
        "размерность {} вместо {}",
        probe.len(),
        dim
    );
    anyhow::ensure!(
        probe.iter().all(|v| v.is_finite()),
        "в эмбеддинге есть не-finite значения"
    );
    let norm: f64 = probe
        .iter()
        .map(|v| (*v as f64) * (*v as f64))
        .sum::<f64>()
        .sqrt();
    anyhow::ensure!((norm - 1.0).abs() < 1e-4, "норма {} вместо 1.0", norm);
    t.ok();
    tracing::info!(dim = probe.len(), norm, "self-check пройден");
    ph.step("model");

    let state = Arc::new(AppState {
        db,
        infer,
        ready: AtomicBool::new(false),
        min_tokens: cfg.min_tokens(),
        max_tokens: cfg.max_tokens(),
        weak_cos: cfg.weak_cos(),
        max_pending_documents: cfg.max_pending_documents(),
        embed_batch_size: cfg.embed_batch_size(),
        cpu_threads: cfg.cpu_threads,
        started_at: std::time::Instant::now(),
        requests: std::sync::atomic::AtomicU64::new(0),
    });

    let app = api::router(state.clone());
    crate::worker::spawn(state.clone());

    state.ready.store(true, Ordering::SeqCst);
    let addr = cfg.http_addr();
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .with_context(|| format!("bind {addr}"))?;
    tracing::info!(addr, "сервис принимает соединения");
    ph.step("listen");

    // Readiness снимается по SIGTERM первым, до остановки listener'а:
    // новые запросы не принимаются, а активные доводятся до конца самим
    // graceful shutdown. Claim и drain воркера появятся на этапе 3.
    let st = state.clone();
    let shutdown = async move {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(e) => {
                tracing::warn!(error = %e, "подписка на SIGTERM не удалась, работаем до kill");
                return;
            }
        }
        st.ready.store(false, Ordering::SeqCst);
        tracing::info!("readiness снят");
    };
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await
        .context("HTTP сервер")?;

    tracing::info!("завершение работы");
    Ok(())
}
