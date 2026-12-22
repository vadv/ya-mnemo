//! Реквизиты CLI: адрес сервиса, ключ и банк по умолчанию.
//!
//! Файл `~/.config/mnemo/config.toml` (0600) живёт на машине, а не в репозитории:
//! пароль базы здесь не появляется — он нужен только слушателю, а прикладному
//! пользователю достаточно ключа. Приоритет у каждого поля свой: флаг →
//! переменная окружения → файл.

pub mod bank;
pub mod diag;
pub mod help;
pub mod ingest;
pub mod install;
pub mod key;
pub mod search;
pub mod ui;

use std::path::PathBuf;

#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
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
    Ok(call_status(method, url, key, body)?.1)
}

/// Запрос как есть: статус и тело, без разбора ошибок.
fn send(
    method: &str,
    url: &str,
    key: &str,
    body: Option<(&str, String)>,
) -> anyhow::Result<(u16, String)> {
    let auth = format!("Bearer {key}");
    let mut res = match (method, body) {
        ("GET", None) => agent().get(url).header("authorization", auth).call()?,
        ("DELETE", None) => agent().delete(url).header("authorization", auth).call()?,
        ("POST", Some((mime, body))) => agent()
            .post(url)
            .header("authorization", auth)
            .header("content-type", mime)
            .send(body)?,
        ("PUT", Some((mime, body))) => agent()
            .put(url)
            .header("authorization", auth)
            .header("content-type", mime)
            .send(body)?,
        (m, b) => anyhow::bail!("несовместимая пара: {m} с телом {:?}", b.is_some()),
    };
    Ok((res.status().as_u16(), res.body_mut().read_to_string()?))
}

/// То же со статусом: bank create различает «создан» (201) и «уже существует» (200).
pub fn call_status(
    method: &str,
    url: &str,
    key: &str,
    body: Option<(&str, String)>,
) -> anyhow::Result<(u16, serde_json::Value)> {
    let (status, text) = send(method, url, key, body)?;
    if status >= 400 {
        // Сообщение API, а не голое «http status: 404»: код нужен подсказкам.
        let e = serde_json::from_str::<serde_json::Value>(&text).ok();
        let code = e
            .as_ref()
            .and_then(|v| v["error"]["code"].as_str())
            .unwrap_or("http_error");
        let msg = e
            .as_ref()
            .and_then(|v| v["error"]["message"].as_str())
            .unwrap_or(text.trim());
        anyhow::bail!("{method} {url} → {status} {code}: {msg}");
    }
    Ok((status, serde_json::from_str(&text).unwrap_or_default()))
}

/// Статус без ошибки на 4xx: 403 и 404 — разные ответы, а не сбой (install-ext
/// так узнаёт, что ключ от другого банка или банка ещё нет).
pub fn probe(url: &str, key: &str) -> anyhow::Result<u16> {
    Ok(send("GET", url, key, None)?.0)
}

/// Общий агент: 4xx/5xx не превращаются в ошибку ureq — статус и тело API
/// разбираем сами, иначе вместо сообщения сервиса виден «http status: 404».
fn agent() -> &'static ureq::Agent {
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .new_agent()
    })
}

/// Ключ банка в пути: кодируем как один сегмент.
pub fn bank_url(base_url: &str, bank: &str) -> String {
    format!(
        "{}/v1/banks/{}",
        base_url.trim_end_matches('/'),
        esc_path(bank)
    )
}

/// Percent-encoding сегмента пути: неэкранированные — только "безопасные".
pub fn esc_path(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// Ключ документа в пути: слэши — часть ключа, кодируем каждый сегмент отдельно.
pub fn doc_url(base_url: &str, bank: &str, key: &str) -> String {
    // Слэш — часть ключа документа, поэтому кодируем посегментно.
    format!(
        "{}/v1/banks/{}/documents/{}",
        base_url.trim_end_matches('/'),
        esc_path(bank),
        key.split('/').map(esc_path).collect::<Vec<_>>().join("/")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_escape_segments() {
        assert_eq!(bank_url("http://x/", "demo"), "http://x/v1/banks/demo");
        assert_eq!(bank_url("http://x", "a b"), "http://x/v1/banks/a%20b");
        // слэш — часть ключа документа, но не банка
        assert_eq!(
            doc_url("http://x", "demo", "hr/leave.md"),
            "http://x/v1/banks/demo/documents/hr/leave.md"
        );
        assert_eq!(
            doc_url("http://x", "demo", "a b.md"),
            "http://x/v1/banks/demo/documents/a%20b.md"
        );
    }
}
