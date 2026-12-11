//! Реквизиты CLI: адрес сервиса, ключ и банк по умолчанию.
//!
//! Файл `~/.config/mnemo/config.toml` (0600) живёт на машине, а не в репозитории:
//! пароль базы здесь не появляется — он нужен только слушателю, а прикладному
//! пользователю достаточно ключа. Приоритет у каждого поля свой: флаг →
//! переменная окружения → файл.

pub mod admin;
pub mod diag;
pub mod help;
pub mod ingest;
pub mod search;

use std::path::PathBuf;

#[derive(Debug, Default)]
pub struct Credentials {
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub bank: Option<String>,
}

#[derive(Debug, Default, serde::Deserialize)]
struct File {
    base_url: Option<String>,
    api_key: Option<String>,
    bank: Option<String>,
}

pub fn config_path() -> PathBuf {
    std::env::var_os("HOME")
        .map(|h| {
            PathBuf::from(h)
                .join(".config")
                .join("mnemo")
                .join("config.toml")
        })
        .unwrap_or_else(|| PathBuf::from(".config/mnemo/config.toml"))
}

fn from_file() -> File {
    std::fs::read_to_string(config_path())
        .ok()
        .and_then(|s| toml::from_str::<File>(&s).ok())
        .unwrap_or_default()
}

/// Файл, окружение и флаги — по каждому полю отдельно, чтобы можно было
/// переопределить только банк, не задирая ключ.
pub fn resolve(
    flag_url: Option<String>,
    flag_key: Option<String>,
    flag_bank: Option<String>,
) -> Credentials {
    let file = from_file();
    let pick = |flag: Option<String>, var: &str, in_file: Option<String>| {
        flag.or_else(|| std::env::var(var).ok())
            .or(in_file)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    Credentials {
        base_url: pick(flag_url, "MNEMO_BASE_URL", file.base_url),
        api_key: pick(flag_key, "MNEMO_API_KEY", file.api_key),
        bank: pick(flag_bank, "MNEMO_BANK", file.bank),
    }
}

impl Credentials {
    /// Адрес и ключ: без них не работает ни одна сетевая команда.
    pub fn service(&self) -> anyhow::Result<(&str, &str)> {
        let url = self.base_url.as_deref().ok_or_else(|| {
            anyhow::anyhow!(
                "нужен адрес сервиса: base_url в {} (или MNEMO_BASE_URL)",
                config_path().display()
            )
        })?;
        let key = self.api_key.as_deref().ok_or_else(|| {
            anyhow::anyhow!("нужен ключ: api_key в том же файле (или MNEMO_API_KEY)")
        })?;
        Ok((url, key))
    }
}

/// Запрос к сервису. `body` — (mime, содержимое). Ошибку возвращаем текстом:
/// CLI — это то, что человек читает в терминале.
pub fn call(
    method: &str,
    url: &str,
    key: &str,
    body: Option<(&str, String)>,
) -> anyhow::Result<serde_json::Value> {
    let auth = format!("Bearer {key}");
    let mut res = match (method, body) {
        ("GET", None) => ureq::get(url).header("authorization", auth).call()?,
        ("DELETE", None) => ureq::delete(url).header("authorization", auth).call()?,
        ("POST", Some((mime, body))) => ureq::post(url)
            .header("authorization", auth)
            .header("content-type", mime)
            .send(body)?,
        ("PUT", Some((mime, body))) => ureq::put(url)
            .header("authorization", auth)
            .header("content-type", mime)
            .send(body)?,
        (m, b) => anyhow::bail!("несовместимая пара: {m} с телом {:?}", b.is_some()),
    };
    let status = res.status().as_u16();
    let text = res.body_mut().read_to_string()?;
    if status >= 400 {
        anyhow::bail!("{method} {url} → {status}: {}", text.trim());
    }
    Ok(serde_json::from_str(&text).unwrap_or_default())
}

/// Ключ документа в пути: слэши — часть ключа, кодируем каждый сегмент отдельно.
pub fn doc_url(base_url: &str, bank: &str, key: &str) -> String {
    // Слэш — часть ключа, поэтому кодируем посегментно; неэкранированные — только "безопасные".
    let esc = |s: &str| {
        s.bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
                    (b as char).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect::<String>()
    };
    format!(
        "{}/v1/banks/{}/documents/{}",
        base_url.trim_end_matches('/'),
        esc(bank),
        key.split('/').map(esc).collect::<Vec<_>>().join("/")
    )
}
