//! Ключи API: выдача, проверка и права (§10 architecture.md).
//!
//! Модель одноуровневая: ни сервисного токена, ни второго пароля. Ключ либо
//! админский (банки, ключи, все данные), либо банковский (только свой банк).
//!
//! Полный ключ не хранится: в PostgreSQL лежит sha256 и префикс. Проверка —
//! два коротких запроса к unique-индексу; кэш в памяти не нужен, потому что
//! encode запроса стоит на два порядка дороже.

use std::sync::Arc;

use anyhow::Context as _;
use axum::extract::Request;
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use sha2::{Digest, Sha256};

/// Кто сделал запрос. Кладётся в extensions роутера и читается обработчиком.
#[derive(Debug, Clone)]
pub struct Identity {
    pub prefix: String,
    pub admin: bool,
    /// Банк банковского ключа; `None` у админского.
    pub bank: Option<String>,
}

impl Identity {
    /// Операция доступна этому ключу? Чужой банк отдаёт 404, а не 403:
    /// существование чужого банка не раскрывается.
    pub fn require_bank(&self, bank: &str) -> Result<(), crate::error::ApiError> {
        if self.admin {
            return Ok(());
        }
        if self.bank.as_deref() == Some(bank) {
            return Ok(());
        }
        Err(crate::error::ApiError::NotFound(
            "bank_not_found",
            format!("банк {bank} не найден"),
        ))
    }

    /// Операция только для админского ключа.
    pub fn require_admin(&self) -> Result<(), crate::error::ApiError> {
        if self.admin {
            return Ok(());
        }
        Err(crate::error::ApiError::Forbidden(
            "admin_required",
            "операция доступна только админскому ключу".to_string(),
        ))
    }
}

/// Новый ключ: `mnemo_` + 64 hex-символа (32 байта случайности).
///
/// Случайность берётся из `uuid` v4 — он уже в зависимостях и использует
/// системный CSPRNG; отдельного `rand` ради 32 байт не заводим.
pub fn generate() -> String {
    let mut bytes = [0u8; 32];
    bytes[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    bytes[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    let mut hex = String::with_capacity(70);
    hex.push_str("mnemo_");
    for b in bytes {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}

/// sha256 полного ключа — то, что лежит в `api_keys.hash`.
pub fn hash(key: &str) -> Vec<u8> {
    Sha256::digest(key.as_bytes()).to_vec()
}

/// Префикс для логов и списка ключей: полный ключ не печатаем никогда.
pub fn prefix_of(key: &str) -> String {
    key.chars().take(13).collect()
}

/// Ключ из заголовка `Authorization: Bearer <key>`.
fn bearer(req: &Request) -> Option<&str> {
    req.headers()
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::trim)
        .filter(|k| !k.is_empty())
}

/// Аутентификация: 401 без ключа, при мусорном и при отозванном.
///
/// Ставится **внутри** `observe` (чтобы 401 тоже попал в лог) и **до**
/// обработчика: `PUT /documents` синхронно режет markdown, поэтому
/// неаутентифицированный запрос иначе был бы бесплатным CPU-DoS.
pub async fn authenticate(
    axum::extract::State(s): axum::extract::State<Arc<crate::service::AppState>>,
    req: Request,
    next: Next,
) -> Response {
    let Some(key) = bearer(&req).map(str::to_string) else {
        return crate::error::ApiError::Unauthorized(
            "missing_key",
            "нужен заголовок Authorization: Bearer <ключ>".to_string(),
        )
        .into_response();
    };

    let identity = match lookup(&s, &key).await {
        Ok(Some(id)) => id,
        Ok(None) => {
            // Полный ключ в лог не пишем: только префикс.
            tracing::warn!(key_prefix = %prefix_of(&key), "отказ: ключ не найден или отозван");
            return crate::error::ApiError::Unauthorized(
                "invalid_key",
                "ключ не найден или отозван".to_string(),
            )
            .into_response();
        }
        Err(e) => return crate::error::ApiError::Internal(e).into_response(),
    };

    let mut req = req;
    req.extensions_mut().insert(identity.clone());
    next.run(req).await
}

/// Ключ → Identity: unique-индекс по хэшу, отозванные не проходят.
async fn lookup(s: &crate::service::AppState, key: &str) -> anyhow::Result<Option<Identity>> {
    let client = &mut s.client().await?;
    let row = client
        .query_opt(
            "select k.scope, k.prefix, b.key
               from api_keys k
               left join banks b on b.id = k.bank_id
              where k.hash = $1 and k.revoked_at is null",
            &[&hash(key)],
        )
        .await?;
    let Some(row) = row else { return Ok(None) };

    // last_used_at обновляем не чаще раза в минуту: на каждый запрос это
    // лишняя запись в тот же инстанс, где живёт поиск.
    let touched = client
        .execute(
            "update api_keys set last_used_at = now()
              where hash = $1
                and (last_used_at is null or last_used_at < now() - interval '1 minute')",
            &[&hash(key)],
        )
        .await?;
    let _ = touched;

    let scope: String = row.get(0);
    Ok(Some(Identity {
        prefix: row.get(1),
        admin: scope == "admin",
        bank: row.get(2),
    }))
}

/// Выдача ключа: возвращает полный ключ один раз, в БД уходит только хэш.
pub async fn create(
    client: &mut tokio_postgres::Client,
    admin: bool,
    bank: Option<&str>,
    label: &str,
) -> anyhow::Result<(uuid::Uuid, String)> {
    let key = generate();
    let bank_id: Option<i64> = match bank {
        Some(b) => Some(
            client
                .query_one("select id from banks where key = $1", &[&b])
                .await
                .with_context(|| format!("банк {b} не найден"))?
                .get(0),
        ),
        None => None,
    };
    if admin && bank_id.is_some() {
        anyhow::bail!("админский ключ не привязывается к банку");
    }
    if !admin && bank_id.is_none() {
        anyhow::bail!("банковский ключ обязан указывать банк");
    }

    let id: uuid::Uuid = client
        .query_one(
            "insert into api_keys (prefix, hash, scope, bank_id, label)
             values ($1, $2, $3, $4, $5)
             returning id",
            &[
                &prefix_of(&key),
                &hash(&key),
                &(if admin { "admin" } else { "bank" }),
                &bank_id,
                &label,
            ],
        )
        .await?
        .get(0);
    Ok((id, key))
}
