use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use sha2::{Digest, Sha256};
use tokio_postgres::{Client, NoTls};

/// Keyspace для migration lock. Отдельный от рабочего keyspace claim'а документов.
const LOCK_CLASS: i32 = 64_736_110;
const LOCK_ENTITY: i32 = 1;
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(30);
const LOCK_POLL: std::time::Duration = std::time::Duration::from_millis(200);

pub struct Migration {
    pub version: i64,
    pub name: String,
    pub checksum: String,
    pub sql: String,
}

/// Читает каталог миграций и проверяет, что версии не дублируются.
pub fn load(dir: &Path) -> anyhow::Result<Vec<Migration>> {
    let mut entries: Vec<PathBuf> = Vec::new();
    let rd =
        std::fs::read_dir(dir).with_context(|| format!("каталог миграций {}", dir.display()))?;
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().and_then(|s| s.to_str()) == Some("sql") {
            entries.push(p);
        }
    }
    entries.sort();

    let mut out = Vec::new();
    let mut seen = BTreeMap::new();
    for p in entries {
        let fname = p
            .file_name()
            .and_then(|s| s.to_str())
            .context("имя файла")?;
        let version: i64 = fname
            .split('_')
            .next()
            .and_then(|v| v.parse().ok())
            .with_context(|| format!("имя миграции должно начинаться с номера: {fname}"))?;
        if let Some(prev) = seen.insert(version, fname.to_string()) {
            bail!("дублирующаяся версия миграции {version}: {prev} и {fname}");
        }
        let sql = std::fs::read_to_string(&p).with_context(|| format!("чтение {fname}"))?;
        out.push(Migration {
            version,
            name: fname.to_string(),
            checksum: sha256(sql.as_bytes()),
            sql,
        });
    }
    Ok(out)
}

/// Приводит схему к состоянию этого бинаря.
///
/// Forward-only: миграции с номерами выше последних известных — это БД новее
/// бинаря, и такой запуск считается неудачным, а не «продолжаем как ни в чём
/// не бывало». Downgrade не поддерживается в принципе.
pub async fn apply(client: &mut Client, dir: &Path) -> anyhow::Result<Vec<i64>> {
    let migrations = load(dir)?;

    // Миграции применяются под session-level advisory lock: два процесса,
    // стартовавших одновременно, не применяют одну и ту же миграцию дважды.
    // Ждём ограниченное время и падаем, а не висим: pg_try_advisory_lock в
    // цикле безопаснее blocking-версии, потому что отмена по timeout не
    // оставляет запрос висеть в соединении.
    let deadline = tokio::time::Instant::now() + LOCK_WAIT;
    loop {
        let ok: bool = client
            .query_one(
                "select pg_try_advisory_lock($1, $2) as ok",
                &[&LOCK_CLASS, &LOCK_ENTITY],
            )
            .await
            .context("взятие migration lock")?
            .get("ok");
        if ok {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            bail!(
                "миграция уже выполняется другим процессом более {} s",
                LOCK_WAIT.as_secs()
            );
        }
        tokio::time::sleep(LOCK_POLL).await;
    }
    // Lock снимается вручную: session-level, сам по себе он не освобождается.
    let applied = match run(client, dir, &migrations).await {
        Ok(v) => v,
        Err(e) => {
            let _ = client
                .simple_query(&format!(
                    "select pg_advisory_unlock({LOCK_CLASS}, {LOCK_ENTITY})"
                ))
                .await;
            return Err(e);
        }
    };
    client
        .simple_query(&format!(
            "select pg_advisory_unlock({LOCK_CLASS}, {LOCK_ENTITY})"
        ))
        .await
        .context("снятие migration lock")?;
    Ok(applied)
}

async fn run(
    client: &mut Client,
    dir: &Path,
    migrations: &[Migration],
) -> anyhow::Result<Vec<i64>> {
    client
        .batch_execute(
            "create table if not exists schema_migrations (
               version    bigint primary key,
               name       text not null,
               checksum   text not null,
               applied_at timestamptz not null default now()
             )",
        )
        .await
        .context("создание schema_migrations")?;

    let done: Vec<(i64, String)> = client
        .query(
            "select version, checksum from schema_migrations order by version",
            &[],
        )
        .await?
        .into_iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();

    if let Some((v, name)) = done
        .iter()
        .find(|(v, _)| migrations.iter().all(|m| m.version != *v))
    {
        // В БД есть версия, которой нет в бинаре: значит бинарь старше схемы.
        bail!(
            "БД новее бинаря: применена миграция {v} ({name}), \
             которой нет в {}. Downgrade запрещён — обновите бинарь.",
            dir.display()
        );
    }
    for (v, cs) in &done {
        if let Some(m) = migrations.iter().find(|m| m.version == *v) {
            if &m.checksum != cs {
                bail!(
                    "checksum миграции {} разошёлся: в БД {cs}, в файле {}",
                    m.name,
                    m.checksum
                );
            }
        }
    }

    let mut applied = Vec::new();
    for m in migrations
        .iter()
        .filter(|m| !done.iter().any(|(v, _)| v == &m.version))
    {
        let tx = client.transaction().await.context("начало транзакции")?;
        tx.batch_execute(&m.sql)
            .await
            .with_context(|| format!("применение {}", m.name))?;
        tx.execute(
            "insert into schema_migrations (version, name, checksum) values ($1, $2, $3)",
            &[&m.version, &m.name, &m.checksum],
        )
        .await
        .with_context(|| format!("запись {} в schema_migrations", m.name))?;
        tx.commit().await.context("commit миграции")?;
        applied.push(m.version);
    }
    Ok(applied)
}

pub fn sha256(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Открывает соединение без применения миграций.
pub async fn connect_raw(url: &str) -> anyhow::Result<Client> {
    let (client, conn) = tokio_postgres::connect(url, NoTls).await?;
    tokio::spawn(async move {
        if let Err(e) = conn.await {
            tracing::error!(error = %e, "соединение с PostgreSQL закрыто");
        }
    });
    Ok(client)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_rejects_duplicate_versions_and_bad_names() {
        let dir = std::env::temp_dir().join(format!("mnemo_mig_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("0001_a.sql"), "select 1;").unwrap();
        std::fs::write(dir.join("0002_b.sql"), "select 2;").unwrap();
        std::fs::write(dir.join("not_a_migration.sql"), "select 3;").unwrap();
        assert!(load(&dir).is_err(), "файл без номера должен отклоняться");
        std::fs::remove_file(dir.join("not_a_migration.sql")).unwrap();
        std::fs::write(dir.join("0001_dup.sql"), "select 9;").unwrap();
        assert!(
            load(&dir).is_err(),
            "дублирующаяся версия должна отклоняться"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn checksum_is_stable_and_content_dependent() {
        assert_eq!(sha256(b"select 1;"), sha256(b"select 1;"));
        assert_ne!(sha256(b"select 1;"), sha256(b"select 2;"));
    }
}
