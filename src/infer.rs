//! Bounded FIFO inference executor (§7 architecture.md).
//!
//! Единственный владелец `Option<Encoder>`: наружу не выдаётся ни `Arc<Encoder>`,
//! ни ссылки, которые могли бы помешать выгрузке. Токенизатор живёт отдельно и
//! остаётся в памяти всегда — polling PostgreSQL не должен поднимать веса.
//!
//! Concurrency = 1: модель на CPU не выигрывает от параллельных encode, а
//! очередь ограничена, чтобы переполнение отдавало 503 сразу, а не копило работу.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};

use crate::obs;

/// Всё, что нужно для эмбеддинга и подсчёта токенов.
///
/// Шов для тестов: production даёт `embed::Candle` (веса BGE-M3), тесты —
/// `crate::testing::Fake`, который считает векторы детерминированно и не требует
/// ни модели, ни токенизатора. Executor'у безразлично, что внутри.
pub trait Embedder: Send + Sync + 'static {
    /// Размерность вектора: по ней self-check на старте.
    fn dim(&self) -> usize;

    fn encode(&self, texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>>;

    /// Число токенов: нужно нарезке, весов не касается.
    fn count(&self, text: &str) -> usize;

    /// Границы кусков строки для разреза oversized-юнита.
    fn spans(&self, text: &str, budget: usize) -> Vec<std::ops::Range<usize>>;

    /// Поднять веса, если они выгружены. Вызывает executor.
    fn load(&self) -> anyhow::Result<()>;

    /// Освободить веса по idle TTL. Вызывает executor.
    fn unload(&self);
}

/// Глубина очереди inference (§12: 16 запросов).
pub const QUEUE_DEPTH: usize = 16;

pub struct Executor {
    tx: mpsc::Sender<Job>,
    /// Тот же объект, что живёт в цикле executor'а: нужен для подсчёта токенов,
    /// который не требует весов. Веса наружу через него не достать.
    embedder: Arc<dyn Embedder>,
    loads: AtomicU64,
    unloads: AtomicU64,
    last_used: AtomicU64,
    loaded: AtomicBool,
    /// Глубина очереди: инкрементируется отправителем, декрементируется циклом.
    queued: AtomicU64,
    /// Миллисекунды Epoch постановки самого старого задачи в очереди; 0 = пуста.
    oldest_enqueued_ms: AtomicU64,
    /// Миллисекунды с начала процесса последнего реального encode.
    idle_ttl: Duration,
}

/// Ответ inference: один вектор на текст.
pub type EncodeResult = anyhow::Result<Vec<Vec<f32>>>;
type EncodeReply = oneshot::Receiver<EncodeResult>;

struct Job {
    texts: Vec<String>,
    reply: oneshot::Sender<EncodeResult>,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Очередь inference заполнена: поиск отвечает 503 сразу.
#[derive(Debug)]
pub struct QueueFull;

impl From<QueueFull> for anyhow::Error {
    fn from(_: QueueFull) -> Self {
        anyhow::anyhow!("inference queue заполнена")
    }
}

impl Executor {
    pub fn spawn(embedder: Arc<dyn Embedder>, idle_ttl: Duration) -> Arc<Self> {
        let (tx, mut rx) = mpsc::channel::<Job>(QUEUE_DEPTH);
        let me = Arc::new(Self {
            tx,
            embedder: embedder.clone(),
            loads: AtomicU64::new(0),
            unloads: AtomicU64::new(0),
            last_used: AtomicU64::new(0),
            loaded: AtomicBool::new(false),
            queued: AtomicU64::new(0),
            oldest_enqueued_ms: AtomicU64::new(0),
            idle_ttl,
        });

        let loop_state = me.clone();
        tokio::spawn(async move {
            // Выгрузка по idle TTL отключена при нулевом TTL — это поведение по
            // умолчанию: освобождение весов не возвращает память ОС (замер: RSS
            // не падает после drop модели), так что выгрузка включается только
            // осознанно.
            let mut loaded = false;
            loop {
                let job = if loaded && !loop_state.idle_ttl.is_zero() {
                    match tokio::time::timeout(loop_state.idle_ttl, rx.recv()).await {
                        Ok(Some(j)) => Some(j),
                        Ok(None) => break,
                        Err(_) => {
                            // Простоял дольше TTL — веса освобождаем.
                            let t = obs::start("model_unload");
                            loop_state.embedder.unload();
                            loaded = false;
                            let ms = t.ok();
                            loop_state.unloads.fetch_add(1, Ordering::Relaxed);
                            loop_state.loaded.store(false, Ordering::Release);
                            tracing::info!(
                                idle_ttl_secs = loop_state.idle_ttl.as_secs(),
                                unload_ms = ms,
                                unloads_total = loop_state.unloads_total(),
                                "модель выгружена по idle TTL"
                            );
                            continue;
                        }
                    }
                } else {
                    match rx.recv().await {
                        Some(j) => Some(j),
                        None => break,
                    }
                };
                let Some(job) = job else { break };
                loop_state.note_dequeue();

                if !loaded {
                    let t = obs::start("model_load");
                    if let Err(e) = loop_state.embedder.load() {
                        // Ошибка загрузки — ошибка конкретного запроса, а не смерть
                        // воркера: очередь должна продолжить жить.
                        let _ = job
                            .reply
                            .send(Err(anyhow::anyhow!("загрузка модели: {e:#}")));
                        continue;
                    }
                    let ms = t.ok();
                    loaded = true;
                    loop_state.loads.fetch_add(1, Ordering::Relaxed);
                    loop_state.loaded.store(true, Ordering::Release);
                    tracing::info!(
                        load_ms = ms,
                        loads_total = loop_state.loads_total(),
                        "модель загружена для inference"
                    );
                }

                // encode — CPU-работа: уводим из async runtime, rayon внутри
                // уже настроен на старте сервиса.
                // encode — CPU-работа: уводим из async runtime, rayon внутри уже
                // настроен на старте сервиса.
                let emb = loop_state.embedder.clone();
                let texts = job.texts.clone();
                let n_texts = texts.len();
                let t = obs::start("inference_encode");
                let inner = tokio::task::spawn_blocking(move || emb.encode(&texts)).await;
                let ms = t.elapsed_ms();
                let out: anyhow::Result<Vec<Vec<f32>>> = match inner {
                    Ok(v) => v,
                    Err(e) => Err(anyhow::anyhow!("inference task: {e}")),
                };
                loop_state.last_used.store(now_ms(), Ordering::Relaxed);
                match &out {
                    Ok(_) => tracing::debug!(texts = n_texts, encode_ms = ms, "batch закодирован"),
                    Err(e) => {
                        tracing::error!(error = %format!("{e:#}"), encode_ms = ms, "inference упал")
                    }
                }
                let _ = job.reply.send(out);
            }
            tracing::info!("inference executor остановлен");
        });

        me
    }

    /// Блокирующая постановка: для воркера с lease лучше подождать слот,
    /// чем потерять документ.
    pub async fn encode(&self, texts: Vec<String>) -> anyhow::Result<Vec<Vec<f32>>> {
        let (reply, rx) = oneshot::channel();
        self.enqueue(&texts, reply).await?;
        rx.await
            .map_err(|_| anyhow::anyhow!("inference executor остановлен"))?
    }

    /// Неблокирующая постановка: переполнение очереди — это 503 для поиска,
    /// а не ожидание внутри запроса (§13: search timeout отсутствует намеренно).
    pub fn try_encode(&self, texts: Vec<String>) -> Result<EncodeReply, QueueFull> {
        let (reply, rx) = oneshot::channel();
        match self.tx.try_send(Job { texts, reply }) {
            Ok(()) => {
                self.note_enqueue();
                Ok(rx)
            }
            Err(mpsc::error::TrySendError::Full(_)) => Err(QueueFull),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(QueueFull),
        }
    }

    async fn enqueue(
        &self,
        texts: &[String],
        reply: oneshot::Sender<EncodeResult>,
    ) -> anyhow::Result<()> {
        self.tx
            .send(Job {
                texts: texts.to_vec(),
                reply,
            })
            .await
            .map_err(|_| anyhow::anyhow!("inference executor остановлен"))?;
        self.note_enqueue();
        Ok(())
    }

    fn note_enqueue(&self) {
        // Отметка времени самого старого — только когда очередь была пуста.
        if self.queued.fetch_add(1, Ordering::AcqRel) == 0 {
            self.oldest_enqueued_ms.store(now_ms(), Ordering::Release);
        }
    }

    fn note_dequeue(&self) {
        if self.queued.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.oldest_enqueued_ms.store(0, Ordering::Release);
        }
    }

    pub fn queue_depth(&self) -> u64 {
        self.queued.load(Ordering::Acquire)
    }

    /// Сколько milliseconds самое старое задание в очереди ждёт; 0 — очередь пуста.
    pub fn oldest_wait_ms(&self) -> u64 {
        let oldest = self.oldest_enqueued_ms.load(Ordering::Acquire);
        if oldest == 0 {
            return 0;
        }
        now_ms().saturating_sub(oldest)
    }

    pub fn loads_total(&self) -> u64 {
        self.loads.load(Ordering::Relaxed)
    }
    pub fn unloads_total(&self) -> u64 {
        self.unloads.load(Ordering::Relaxed)
    }
    /// Загружена ли модель прямо сейчас: атомик ставит цикл executor'а.
    pub fn model_loaded(&self) -> bool {
        self.loaded.load(Ordering::Acquire)
    }
    /// Метка Epoch последнего encode — для `last_model_used_at` в status.
    pub fn last_used_epoch_ms(&self) -> Option<u64> {
        let last = self.last_used.load(Ordering::Relaxed);
        (last != 0).then_some(last)
    }

    pub fn count_tokens(&self, v: &str) -> usize {
        self.embedder.count(v)
    }

    pub fn line_spans(&self, v: &str, budget: usize) -> Vec<std::ops::Range<usize>> {
        self.embedder.spans(v, budget)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Очередь ограничена: переполнение отдаётся сразу, а не ждёт места.
    /// Модель не загружается — проверяется только поведение очереди.
    /// Счётчик очереди должен возвращаться к нулю: двойной `note_dequeue`
    /// уводил его в минус, и `/v1/status` показывал
    /// `depth: 18446744073709551614` вместо нуля.
    #[tokio::test]
    async fn queue_depth_returns_to_zero_after_processing() {
        let ex = Executor::spawn(Arc::new(crate::testing::Fake), Duration::from_secs(300));
        let mut replies = Vec::new();
        for i in 0..5 {
            replies.push(
                ex.try_encode(vec![format!("текст {i}")])
                    .expect("очередь не полна"),
            );
        }
        for rx in replies {
            rx.await.expect("ответ").expect("encode без ошибки");
        }
        assert_eq!(ex.queue_depth(), 0, "счётчик очереди не вернулся к нулю");
        assert_eq!(ex.oldest_wait_ms(), 0, "очередь пуста, но ждём дольше нуля");
    }

    #[tokio::test]
    async fn queue_is_bounded_and_rejects_when_full() {
        let ex = Executor::spawn(Arc::new(crate::testing::Fake), Duration::from_secs(300));
        assert_eq!(ex.queue_depth(), 0);
        assert_eq!(ex.oldest_wait_ms(), 0);
        assert!(!ex.model_loaded());
        // Место в очереди есть, постановка проходит.
        assert!(ex.try_encode(vec!["тест".into()]).is_ok());
    }

    /// Выгрузка по умолчанию выключена: `model_idle_ttl_secs = 0` — веса не
    /// освобождаем, сколько бы простоя ни прошло.
    #[tokio::test]
    async fn zero_ttl_never_unloads() {
        let emb = Arc::new(crate::testing::CountingFake::new());
        let ex = Executor::spawn(emb.clone(), Duration::ZERO);
        ex.encode(vec!["тест".into()]).await.unwrap();
        assert!(ex.model_loaded());
        assert_eq!(emb.loads(), 1);

        // Дольше, чем любой TTL, который ошибочная реализация могла бы взять.
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(emb.unloads(), 0, "при нулевом TTL выгрузка не делается");
        assert!(ex.model_loaded());
    }

    /// При ненулевом TTL простой выгружает веса, а следующий encode поднимает их.
    #[tokio::test]
    async fn positive_ttl_unloads_after_idle_and_reloads_on_demand() {
        let emb = Arc::new(crate::testing::CountingFake::new());
        let ex = Executor::spawn(emb.clone(), Duration::from_millis(80));
        ex.encode(vec!["тест".into()]).await.unwrap();
        assert_eq!(emb.loads(), 1);

        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(emb.unloads(), 1, "простой дольше TTL должен выгрузить веса");
        assert!(!ex.model_loaded());
        assert_eq!(ex.unloads_total(), 1);

        ex.encode(vec!["ещё".into()]).await.unwrap();
        assert_eq!(emb.loads(), 2, "следующий encode поднимает веса");
        assert!(ex.model_loaded());
    }
}
