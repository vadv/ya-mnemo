use std::time::Instant;

use tracing_subscriber::{fmt, layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

/// Логи под потребителя: `serve` — структурированный JSON для мониторинга
/// (§11 architecture.md), CLI — компактные строки для человека и только warn+:
/// прогресс команд идёт через eprintln, логи не должны шуметь в терминале.
///
/// Писатель — stderr: stdout остаётся свободным под данные (например,
/// `mnemo search --json` отдаёт результат в stdout для пайпов).
/// Уровень в обоих режимах перекрывается `RUST_LOG`.
pub fn init(service: bool) {
    let default = if service {
        "info,mnemo=debug,tokio_postgres=warn"
    } else {
        "warn"
    };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default));
    let layer = fmt::layer().with_writer(std::io::stderr);
    if service {
        tracing_subscriber::registry()
            .with(filter)
            .with(layer.json())
            .init();
    } else {
        tracing_subscriber::registry()
            .with(filter)
            .with(layer.compact().without_time().with_target(false))
            .init();
    }
}

/// Пофазный таймер старта: каждая фаза логируется с собственной длительностью
/// и с временем от начала процесса. По этому логу видно, куда ушло время
/// холодного старта — конфиг, пул, миграции или загрузка весов.
pub struct Phases {
    boot: Instant,
    last: Instant,
    last_phase: &'static str,
}

impl Phases {
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            boot: now,
            last: now,
            last_phase: "(none)",
        }
    }

    /// Последняя завершённая фаза: печатается при падении, чтобы было видно,
    /// на чём встал процесс.
    pub fn last(&self) -> &'static str {
        self.last_phase
    }

    pub fn step(&mut self, phase: &'static str) {
        let now = Instant::now();
        tracing::info!(
            phase,
            phase_ms = now.duration_since(self.last).as_millis() as u64,
            since_start_ms = now.duration_since(self.boot).as_millis() as u64,
            "фаза старта: {phase}"
        );
        self.last = now;
        self.last_phase = phase;
    }
}

/// Начало измеренной операции. Пара `started` + `log` — вместо макроса:
/// макрос с произвольным списком полей `tracing` упирается в `tt`-повторы,
/// а явная строка на месте чтения понятнее.
#[must_use = "результат надо залогировать через log()"]
pub fn start(op: &'static str) -> OpTimer {
    OpTimer {
        op,
        started: Instant::now(),
    }
}

pub struct OpTimer {
    op: &'static str,
    started: Instant,
}

impl OpTimer {
    /// Длительность в миллисекундах — для подстановки в свои поля.
    pub fn elapsed_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    /// Логирует удачу операции.
    pub fn ok(&self) -> u64 {
        let ms = self.elapsed_ms();
        tracing::info!(op = self.op, elapsed_ms = ms, "{} завершена", self.op);
        ms
    }

    /// Логирует неудачу: дорогих сбоев обычно как раз и не видно в логах.
    pub fn fail(&self, e: &anyhow::Error) -> u64 {
        let ms = self.elapsed_ms();
        tracing::error!(op = self.op, elapsed_ms = ms, error = %e, "{} не удалась", self.op);
        ms
    }
}
