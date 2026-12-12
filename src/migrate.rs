use std::collections::BTreeMap;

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

/// Миграции, включённые в бинарь на компиляции: `имя файла`, SQL.
///
/// Файлы в `sql/migrations/` остаются единственным источником истины по
/// схеме, но читаются `include_str!` на компиляции, а не в рантайме:
/// `env!("CARGO_MANIFEST_DIR")` — это путь машины сборки, в проде его нет,
/// и релизный бинарь искал бы SQL в каталоге CI-раннера.
///
/// Новая миграция — новый файл и новая строка здесь; порядок задаёт номер
/// в имени файла, он же проверяется при разборе.
pub const MIGRATIONS: &[(&str, &str)] = &[
    (
        "0001_init.sql",
        include_str!("../sql/migrations/0001_init.sql"),
    ),
    (
        "0002_search_fn.sql",
        include_str!("../sql/migrations/0002_search_fn.sql"),
    ),
    (
        "0003_api_keys.sql",
        include_str!("../sql/migrations/0003_api_keys.sql"),
    ),
    (
        "0004_search_fn_filters.sql",
        include_str!("../sql/migrations/0004_search_fn_filters.sql"),
    ),
    (
        "0005_search_signals.sql",
        include_str!("../sql/migrations/0005_search_signals.sql"),
    ),
    (
        "0006_search_relaxed.sql",
        include_str!("../sql/migrations/0006_search_relaxed.sql"),
    ),
    (
        "0007_search_weights.sql",
        include_str!("../sql/migrations/0007_search_weights.sql"),
    ),
    (
        "0008_search_strict.sql",
        include_str!("../sql/migrations/0008_search_strict.sql"),
    ),
    (
        "0009_search_present_tokens.sql",
        include_str!("../sql/migrations/0009_search_present_tokens.sql"),
    ),
    (
        "0010_doc_search_meta.sql",
        include_str!("../sql/migrations/0010_doc_search_meta.sql"),
    ),
    (
        "0011_doc_branch.sql",
        include_str!("../sql/migrations/0011_doc_branch.sql"),
    ),
    (
        "0012_matched_terms.sql",
        include_str!("../sql/migrations/0012_matched_terms.sql"),
    ),
    (
        "0013_doc_dense_floor.sql",
        include_str!("../sql/migrations/0013_doc_dense_floor.sql"),
    ),
];

/// Разбирает встроенные миграции и проверяет, что версии не дублируются.
pub fn load() -> anyhow::Result<Vec<Migration>> {
    let mut out = Vec::new();
    let mut seen = BTreeMap::new();
    for (fname, sql) in MIGRATIONS {
        let version: i64 = fname
            .split('_')
            .next()
            .and_then(|v| v.parse().ok())
            .with_context(|| format!("имя миграции должно начинаться с номера: {fname}"))?;
        if let Some(prev) = seen.insert(version, fname.to_string()) {
            bail!("дублирующаяся версия миграции {version}: {prev} и {fname}");
        }
        out.push(Migration {
            version,
            name: (*fname).to_string(),
            checksum: sha256(sql.as_bytes()),
            sql: (*sql).to_string(),
        });
    }
    Ok(out)
}

/// Приводит схему к состоянию этого бинаря.
///
/// Forward-only: миграции с номерами выше последних известных — это БД новее
/// бинаря, и такой запуск считается неудачным, а не «продолжаем как ни в чём
/// не бывало». Downgrade не поддерживается в принципе.
pub async fn apply(client: &mut Client) -> anyhow::Result<Vec<i64>> {
    let migrations = load()?;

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
    let applied = match run(client, &migrations).await {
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

async fn run(client: &mut Client, migrations: &[Migration]) -> anyhow::Result<Vec<i64>> {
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
            "БД новее бинаря: применена миграция {v} ({name}), которой в этом бинаре нет. \
             Downgrade запрещён — обновите бинарь."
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

    /// Каждый .sql в каталоге обязан быть в списке: забыть строку — значит
    /// молча не применить миграцию, и база уедет в состояние «схемы нет».
    #[test]
    fn every_migration_file_is_listed() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("sql/migrations");
        let on_disk: Vec<String> = std::fs::read_dir(&dir)
            .expect("каталог миграций в дереве исходников")
            .flatten()
            .filter_map(|e| e.file_name().to_str().map(String::from))
            .filter(|n| n.ends_with(".sql"))
            .collect();
        assert!(!on_disk.is_empty(), "в каталоге нет миграций: {:?}", dir);
        for name in &on_disk {
            assert!(
                MIGRATIONS.iter().any(|(n, _)| n == name),
                "{name} лежит в sql/migrations, но её нет в migrate::MIGRATIONS"
            );
        }
        assert_eq!(
            MIGRATIONS.len(),
            on_disk.len(),
            "список разошёлся с каталогом"
        );
    }

    /// Версии уникальны и идут по возрастанию — порядок применения.
    #[test]
    fn versions_are_unique_and_ascending() {
        let migrations = load().expect("разбор встроенных миграций");
        let mut versions = migrations.iter().map(|m| m.version);
        let mut prev = versions.next().expect("миграции есть");
        for v in versions {
            assert!(v > prev, "порядок миграций нарушен: {v} идёт после {prev}");
            prev = v;
        }
    }

    #[test]
    fn checksum_is_stable_and_content_dependent() {
        assert_eq!(sha256(b"select 1;"), sha256(b"select 1;"));
        assert_ne!(sha256(b"select 1;"), sha256(b"select 2;"));
    }
}
