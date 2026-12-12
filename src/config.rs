use std::path::PathBuf;

use anyhow::{bail, Context};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct Config {
    pub database_url: Option<String>,
    pub model_dir: PathBuf,
    pub http_addr: Option<String>,
    pub cpu_threads: usize,
    pub db_max_connections: Option<usize>,
    pub model_idle_ttl_secs: Option<u64>,
    pub embed_batch_size: Option<usize>,
    pub max_pending_documents: Option<usize>,
    pub min_tokens: Option<usize>,
    pub max_tokens: Option<usize>,
    pub weak_cos: Option<f64>,
}

impl Config {
    pub fn http_addr(&self) -> String {
        self.http_addr
            .clone()
            .unwrap_or_else(|| "127.0.0.1:8090".into())
    }
    pub fn db_max_connections(&self) -> usize {
        self.db_max_connections.unwrap_or(10)
    }
    /// Простой до выгрузки весов; 0 — не выгружать (значение по умолчанию).
    /// Выгрузка по умолчанию выключена: drop весов не возвращает память ОС,
    /// поэтому включается только осознанно и под замер RSS.
    pub fn model_idle_ttl(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.model_idle_ttl_secs.unwrap_or(0))
    }
    /// Лимиты нарезки. Значения по умолчанию — из §7 architecture.md.
    pub fn min_tokens(&self) -> usize {
        self.min_tokens.unwrap_or(200)
    }
    pub fn max_tokens(&self) -> usize {
        self.max_tokens.unwrap_or(800)
    }
    /// Порог «точных совпадений нет»: FTS пуст и лучший cosine ниже этого.
    /// shortcut: дефолт до калибровки на пробах, upgrade — заменить на измеренный.
    pub fn weak_cos(&self) -> f64 {
        self.weak_cos.unwrap_or(0.5)
    }
    pub fn embed_batch_size(&self) -> usize {
        self.embed_batch_size.unwrap_or(8)
    }
    pub fn max_pending_documents(&self) -> i64 {
        self.max_pending_documents.unwrap_or(1000) as i64
    }
}

/// Читает TOML и применяет правила из §4 architecture.md.
///
/// `MNEMO_DATABASE_URL` переопределяет `database_url`, чтобы секрет не лежал
/// в файле. Остальных override'ов нет намеренно: один источник — TOML.
pub fn load(path: &PathBuf) -> anyhow::Result<Config> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("чтение конфига {}", path.display()))?;
    let mut cfg: Config =
        toml::from_str(&raw).with_context(|| format!("разбор {}", path.display()))?;

    if let Ok(from_env) = std::env::var("MNEMO_DATABASE_URL") {
        if !from_env.trim().is_empty() {
            cfg.database_url = Some(from_env);
        }
    }
    cfg.validate()?;
    Ok(cfg)
}

impl Config {
    pub fn validate(&self) -> anyhow::Result<()> {
        match self.database_url.as_deref() {
            None => bail!("database_url обязателен (или MNEMO_DATABASE_URL в окружении)"),
            Some(u) if !u.starts_with("postgres://") && !u.starts_with("postgresql://") => {
                bail!("database_url должен начинаться с postgres:// или postgresql://")
            }
            _ => {}
        }
        if !self.model_dir.is_dir() {
            bail!("model_dir {} — не директория", self.model_dir.display());
        }
        for f in [
            "model.safetensors",
            "config.json",
            "tokenizer.json",
            "1_Pooling/config.json",
        ] {
            if !self.model_dir.join(f).is_file() {
                bail!("в model_dir нет {f}");
            }
        }
        if self.cpu_threads == 0 || self.cpu_threads > 256 {
            bail!(
                "cpu_threads должен быть в 1..=256, получено {}",
                self.cpu_threads
            );
        }
        if self.db_max_connections == Some(0) {
            bail!("db_max_connections должен быть больше нуля");
        }
        if self.embed_batch_size == Some(0) {
            bail!("embed_batch_size должен быть больше нуля");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(name: &str, body: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("mnemo_cfg_{name}.toml"));
        std::fs::write(&p, body).unwrap();
        p
    }

    const BASE: &str = r#"
database_url = "postgres://u@127.0.0.1:5432/mnemo"
model_dir = "/nonexistent-model-dir"
cpu_threads = 8
"#;

    #[test]
    fn missing_and_malformed_config_are_rejected() {
        let p = write("bad", "cpu_threads = 0\n");
        assert!(load(&p).is_err(), "database_url и model_dir обязательны");

        let p = write("unknown", &format!("{BASE}\nsearch_timeout_ms = 10000\n"));
        assert!(
            load(&p).is_err(),
            "неизвестный ключ должен отклоняться, а не молча игнорироваться"
        );
    }

    #[test]
    fn cpu_threads_bounds_are_enforced() {
        let p = write("threads", &format!("{BASE}\ncpu_threads = 257\n"));
        assert!(load(&p).is_err(), "cpu_threads > 256 отклоняется");

        let p = write("threads0", &format!("{BASE}\ncpu_threads = 0\n"));
        assert!(load(&p).is_err(), "cpu_threads = 0 отклоняется");
    }

    #[test]
    fn defaults_match_the_documented_table() {
        let dir = std::env::temp_dir();
        // model_dir без весов должен отклоняться на проверке состава,
        // но значения по умолчанию читаются до этого.
        let cfg = Config {
            database_url: Some("postgres://u@127.0.0.1/mnemo".into()),
            model_dir: dir.clone(),
            http_addr: None,
            cpu_threads: 8,
            db_max_connections: None,
            model_idle_ttl_secs: None,
            embed_batch_size: None,
            max_pending_documents: None,
            min_tokens: None,
            max_tokens: None,
            weak_cos: None,
        };
        assert_eq!(cfg.http_addr(), "127.0.0.1:8090");
        assert_eq!(cfg.db_max_connections(), 10);
        assert_eq!(cfg.model_idle_ttl(), std::time::Duration::ZERO);
        assert_eq!(cfg.embed_batch_size(), 8);
        assert_eq!(cfg.max_pending_documents(), 1000);
        assert_eq!(cfg.min_tokens(), 200);
        assert_eq!(cfg.max_tokens(), 800);
        assert_eq!(cfg.weak_cos(), 0.5);
    }
}
