mod acceptance;
mod api;
mod auth;
mod chunk;
mod cli;
mod config;
mod db;
mod embed;
mod error;
mod infer;
mod migrate;
#[macro_use]
mod obs;
#[cfg(test)]
mod e2e;
mod render;
mod service;
#[cfg(test)]
mod testing;
mod worker;

use std::path::{Path, PathBuf};
use std::time::Instant;

const DEFAULT_MODEL: &str = "models/bge-m3";
/// URL базы по умолчанию; `MNEMO_DATABASE_URL` перекрывает его, `--db` — оба.
const DEFAULT_DB: &str = "postgres://127.0.0.1:5432/mnemo";

/// jemalloc глобальным аллокатором: см. комментарий к зависимости в Cargo.toml.
///
/// Конфиг (`dirty_decay_ms`, `background_thread`, `metadata_thp`) задаётся не
/// здесь, а на этапе сборки — `.cargo/config.toml`, ключ
/// `JEMALLOC_SYS_WITH_MALLOC_CONF`: jemalloc-sys вшивает его компиляцией.
///
/// Только на Linux: там jemalloc держит память процесса с гигабайтными весами
/// модели, а на macOS `background_thread` не поддерживается и аллокатор печатает
/// об этом в stderr при каждом запуске. Mac — рабочее место и клиент к сервису,
/// узкого места там нет, поэтому системный аллокатор.
#[cfg(target_os = "linux")]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    obs::init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (cmd, rest) = args
        .split_first()
        .map(|(c, r)| (c.as_str(), r.to_vec()))
        .unwrap_or(("help", vec![]));
    let o = Opts::parse(&rest);
    match cmd {
        "serve" => {
            let path = o
                .config
                .clone()
                .unwrap_or_else(|| PathBuf::from("mnemo.toml"));
            let cfg = config::load(&path)?;
            // Ошибку логирует сам service::run — здесь только код выхода.
            match service::run(&cfg).await {
                Ok(()) => Ok(()),
                Err(_) => std::process::exit(1),
            }
        }
        "bench" => bench(&o),
        "check" => check(&o),
        "md" => md_cmd(&o),
        "qvec" => qvec(&o),
        "qsql" => qsql(&o),
        "ingest" => ingest(&o).await,
        "search" => search_cmd(&o).await,
        "eval" => eval(&o).await,
        "admin" => admin_cmd(&o).await,
        _ => {
            eprintln!(
                "использование:\n  \
                 mnemo bench                     латентность и размерность (CPU/f32, batch=1)\n  \
                 mnemo check                     инварианты и cross-lingual связность\n  \
                 mnemo md <file.md>              границы чанков на реальном файле\n  \
                 mnemo qvec \"запрос\"             вектор запроса (для подстановки в SQL)\n  \
                 mnemo qsql \"запрос\" [--bank B] готовый SQL-запрос с вектором\n  \
                mnemo serve --config FILE        HTTP-сервис (document worker + поиск)\n  \
                 mnemo ingest --corpus DIR       загрузить корпус в базу\n  \
                 mnemo search ЗАПРОС [--bank B] [--limit N]    поиск из CLI\n  \n                 mnemo search --url URL --key K ЗАПРОС  поиск через сервис: модель не нужна\n  \
                 mnemo eval --labels F           Recall@k и nDCG@k по ручной разметке\n  \
                 mnemo admin create-key [--scope admin|bank] [--bank B] [--label L]\n  \
                 mnemo admin list-keys\n  \
                 mnemo admin revoke-key <UUID>\n\n\
                 общие: --model DIR --db URL --min N --max N --url URL --key K"
            );
            std::process::exit(2);
        }
    }
}

struct Opts {
    model: PathBuf,
    db: String,
    min: usize,
    max: usize,
    bank: Option<String>,
    limit: Option<usize>,
    corpus: Option<PathBuf>,
    labels: Option<PathBuf>,
    config: Option<PathBuf>,
    /// Адрес сервиса: если задан, CLI работает по сети и не грузит модель.
    url: Option<String>,
    key: Option<String>,
    /// --color / --no-color перетирают автоопределение: цвет по умолчанию,
    /// когда stdout — терминал.
    color: Option<bool>,
    scope: Option<String>,
    label: Option<String>,
    positional: Vec<String>,
    /// `--db` передан явно: прямой доступ к базе — только сервер и первый ключ.
    db_explicit: bool,
}

impl Opts {
    fn parse(args: &[String]) -> Self {
        let mut o = Self {
            model: PathBuf::from(DEFAULT_MODEL),
            db: std::env::var("MNEMO_DATABASE_URL").unwrap_or_else(|_| DEFAULT_DB.to_string()),
            db_explicit: std::env::var("MNEMO_DATABASE_URL").is_ok(),
            color: None,
            min: 400,
            max: 800,
            bank: None,
            limit: None,
            corpus: None,
            labels: None,
            config: None,
            url: None,
            key: None,
            scope: None,
            label: None,
            positional: vec![],
        };
        let mut it = args.iter();
        while let Some(a) = it.next() {
            let mut value = || it.next().cloned().unwrap_or_default();
            match a.as_str() {
                "--model" => o.model = PathBuf::from(value()),
                "--db" => {
                    o.db = value();
                    o.db_explicit = true;
                }
                "--min" => o.min = value().parse().unwrap(),
                "--max" => o.max = value().parse().unwrap(),
                "--bank" | "-b" => o.bank = Some(value()),
                "--limit" => o.limit = value().parse().ok(),
                "--corpus" => o.corpus = Some(PathBuf::from(value())),
                "--labels" => o.labels = Some(PathBuf::from(value())),
                "--scope" => o.scope = Some(value()),
                "--label" => o.label = Some(value()),
                "--config" | "-c" => o.config = Some(PathBuf::from(value())),
                "--url" => o.url = Some(value()),
                "--key" => o.key = Some(value()),
                "--color" => o.color = Some(true),
                "--no-color" => o.color = Some(false),
                other => o.positional.push(other.to_string()),
            }
        }
        o
    }

    fn arg(&self, i: usize) -> anyhow::Result<String> {
        self.positional
            .get(i)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("не задан аргумент #{i}"))
    }
}

fn spans_fn(t: &tokenizers::Tokenizer) -> impl Fn(&str, usize) -> Vec<std::ops::Range<usize>> + '_ {
    move |s: &str, b: usize| embed::line_spans(t, s, b)
}

fn count_fn(t: &tokenizers::Tokenizer) -> impl Fn(&str) -> usize + '_ {
    move |s: &str| t.encode(s, false).map(|e| e.get_ids().len()).unwrap_or(0)
}

/// `mnemo admin create-key | list-keys | revoke-key` — выдача и отзыв ключей.
///
/// По умолчанию всё идёт через API с ключом из `~/.config/mnemo/config.toml`: база
/// прикладному пользователю не нужна. Прямой путь в базу остаётся один — первый
/// админский ключ, и только когда `--db` передан явно (§10: у сервиса нет
/// ни bootstrap-токена, ни ключа по умолчанию).
async fn admin_cmd(o: &Opts) -> anyhow::Result<()> {
    let cred = cli::resolve(o.url.clone(), o.key.clone(), None);
    if cred.base_url.is_some() {
        return admin_via_api(&cred, o).await;
    }
    if !o.db_explicit {
        anyhow::bail!(
            "нужен адрес сервиса: base_url и api_key в {} (или MNEMO_BASE_URL/MNEMO_API_KEY);\n\
             прямой доступ к базе — только для первого ключа: добавьте --db URL",
            cli::config_path().display()
        );
    }
    admin_via_db(o).await
}

/// Выдача и отзыв через API: тот же HTTP, что и у расширения pi.
async fn admin_via_api(cred: &cli::Credentials, o: &Opts) -> anyhow::Result<()> {
    let (base, key) = cred.service()?;
    match o.positional.first().map(String::as_str).unwrap_or("") {
        "create-key" => {
            let scope = o.scope.clone().unwrap_or_else(|| "admin".to_string());
            let bank = o.bank.clone();
            let label = o.label.clone().unwrap_or_default();
            if scope == "admin" && bank.is_some() {
                anyhow::bail!("админскому ключу банк не нужен");
            }
            if scope == "bank" && bank.is_none() {
                anyhow::bail!("для scope=bank нужен --bank B");
            }
            let body = serde_json::json!({ "scope": scope, "bank": bank, "label": label });
            let res = cli::call(
                "POST",
                &format!("{}/v1/admin/keys", base.trim_end_matches('/')),
                key,
                Some(("application/json", body.to_string())),
            )?;
            // Полный ключ печатается один раз и больше нигде не появляется.
            println!("{}", res["key"].as_str().unwrap_or_default());
            eprintln!(
                "key_id {}  scope {scope}  банк {}",
                res["key_id"].as_str().unwrap_or("-"),
                bank.unwrap_or_else(|| "-".into())
            );
        }
        "list-keys" => {
            let res = cli::call(
                "GET",
                &format!("{}/v1/admin/keys", base.trim_end_matches('/')),
                key,
                None,
            )?;
            let rows = res["keys"].as_array().cloned().unwrap_or_default();
            if rows.is_empty() {
                eprintln!(
                    "ключей нет; выдайте первый: mnemo admin create-key --db URL --scope admin"
                );
            }
            for k in &rows {
                let g = |f: &str| k[f].as_str().unwrap_or("-").to_string();
                println!(
                    "{}  {:<7}  банк {:<16}  {:<12}  создан {}  последний {}  {}",
                    g("key_id"),
                    g("scope"),
                    g("bank"),
                    g("label"),
                    g("created_at"),
                    g("last_used_at"),
                    if k["revoked_at"].is_null() {
                        ""
                    } else {
                        "ОТОЗВАН"
                    }
                );
            }
        }
        "revoke-key" => {
            let id = o
                .positional
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("нужен UUID: mnemo admin revoke-key <UUID>"))?;
            id.parse::<uuid::Uuid>()?;
            cli::call(
                "DELETE",
                &format!("{}/v1/admin/keys/{id}", base.trim_end_matches('/')),
                key,
                None,
            )?;
            eprintln!("ключ {id} отозван");
        }
        other => anyhow::bail!(
            "неизвестная команда admin: {other} (create-key | list-keys | revoke-key)"
        ),
    }
    Ok(())
}

/// Первый ключ и отладка на сервере: прямо в базу, адрес берётся только из `--db`.
async fn admin_via_db(o: &Opts) -> anyhow::Result<()> {
    let sub = o.positional.first().map(String::as_str).unwrap_or("");
    let url = o.db.clone();
    let mut client = db::connect_migrated(&url).await?;

    match sub {
        "create-key" => {
            let scope = o.scope.clone().unwrap_or_else(|| "admin".to_string());
            let bank = o.bank.clone();
            let label = o.label.clone().unwrap_or_default();
            let admin = match scope.as_str() {
                "admin" => true,
                "bank" => false,
                other => anyhow::bail!("scope должен быть admin или bank, получен {other}"),
            };
            if admin && bank.is_some() {
                anyhow::bail!("админскому ключу банк не нужен");
            }
            if !admin && bank.is_none() {
                anyhow::bail!("для scope=bank нужен --bank B");
            }
            let (id, key) =
                crate::auth::create(&mut client, admin, bank.as_deref(), &label).await?;
            // Полный ключ печатается один раз и больше нигде не появляется.
            println!("{key}");
            eprintln!(
                "key_id {id}  scope {scope}  bank {}  label {label}",
                bank.unwrap_or_else(|| "-".into())
            );
        }
        "list-keys" => {
            let rows = client
                .query(
                    "select k.id, k.prefix, k.scope, b.key, k.label, k.created_at, k.last_used_at, k.revoked_at
                       from api_keys k left join banks b on b.id = k.bank_id
                      order by k.created_at",
                    &[],
                )
                .await?;
            if rows.is_empty() {
                eprintln!("ключей нет; выдайте первый: mnemo admin create-key --scope admin");
            }
            for r in &rows {
                let fmt = |i: usize| -> String {
                    r.get::<_, Option<time::OffsetDateTime>>(i)
                        .map(|v| {
                            v.format(&time::macros::format_description!(
                                "[year]-[month]-[day] [hour]:[minute]"
                            ))
                            .unwrap_or_default()
                        })
                        .unwrap_or_else(|| "-".to_string())
                };
                println!(
                    "{}  {:<7}  банк {:<16}  создан {}  последний {}  {}",
                    r.get::<_, uuid::Uuid>(0),
                    r.get::<_, String>(2),
                    r.get::<_, Option<String>>(3).as_deref().unwrap_or("-"),
                    fmt(5),
                    fmt(6),
                    match r.get::<_, Option<time::OffsetDateTime>>(7) {
                        Some(_) => "ОТОЗВАН".to_string(),
                        None => String::new(),
                    },
                );
            }
        }
        "revoke-key" => {
            let id = o
                .positional
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("нужен UUID: mnemo admin revoke-key <UUID>"))?;
            let parsed: uuid::Uuid = id.parse()?;
            let n = client
                .execute(
                    "update api_keys set revoked_at = now() where id = $1 and revoked_at is null",
                    &[&parsed],
                )
                .await?;
            if n == 0 {
                anyhow::bail!("ключ {parsed} не найден или уже отозван");
            }
            eprintln!("ключ {parsed} отозван");
        }
        other => anyhow::bail!(
            "неизвестная команда admin: {other} (create-key | list-keys | revoke-key)"
        ),
    }
    Ok(())
}

fn bench(o: &Opts) -> anyhow::Result<()> {
    let t0 = Instant::now();
    let (tok, enc) = embed::load_pair(&o.model)?;
    let load = t0.elapsed();
    let cases = [
        ("запрос", "Как восстановить задачи после падения воркера?"),
        ("короткий", &repeated("Короткий запрос о состоянии документа. ", 12)),
        ("абзац", &repeated("PostgreSQL хранит embedding в vector(1024), а поиск использует cosine distance. ", 60)),
        ("длинный", &repeated("После истечения срока обработки воркер повторно ставит документ в очередь и увеличивает счётчик попыток. ", 120)),
    ];
    println!("загрузка модели: {:.0} ms", load.as_millis());
    println!(
        "{:<12} {:>8} {:>10} {:>10} {:>12}",
        "случай", "tokens", "p50 (ms)", "прогон", "tok/s"
    );
    for (name, text) in cases {
        let text: &str = text;
        let tokens = count_fn(&tok)(text);
        let mut times = Vec::new();
        for _ in 0..3 {
            let t = Instant::now();
            let v = enc.encode(&tok, text)?;
            times.push(t.elapsed().as_secs_f64() * 1000.0);
            anyhow::ensure!(v.len() == 1024, "ожидалась размерность 1024");
        }
        times.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let p50 = times[1];
        println!(
            "{name:<10} {tokens:>8} {p50:>10.1} {:>10} {:>12.1}",
            "3",
            tokens as f64 / (p50 / 1000.0)
        );
    }
    Ok(())
}

fn repeated(s: &str, n: usize) -> String {
    s.repeat(n)
}

/// Без внешнего эталона проверяем только то, что ломается демонстративно:
/// норму, детерминизм, инвариантность к паддингу и cross-lingual связность.
fn check(o: &Opts) -> anyhow::Result<()> {
    let (tok, enc) = embed::load_pair(&o.model)?;
    let d1 = "The worker requeues documents after a stale processing lease expires.";
    let d2 = "После истечения аренды обработки воркер возвращает документ в очередь.";
    let d3 = "Use a transaction-level advisory lock to claim a pending document.";
    let d4 = "PostgreSQL использует GIN-индекс для полнотекстового поиска по tsvector.";
    let d5 =
        "Функция pg_try_advisory_xact_lock немедленно возвращает false, если lock уже захвачен.";

    let v = |s: &str| enc.encode(&tok, s).unwrap();
    let (a1, a2, a3, a4, a5) = (v(d1), v(d2), v(d3), v(d4), v(d5));

    let norm = |x: &[f32]| {
        x.iter()
            .map(|f| (*f as f64) * (*f as f64))
            .sum::<f64>()
            .sqrt()
    };
    println!("норма ‖v‖₂: {:.6} (ожидается 1.0)", norm(&a1));
    println!("размерность: {}", a1.len());

    let det = v(d1);
    println!(
        "детерминизм (тот же текст дважды): cos = {:.9}",
        embed::cosine(&a1, &det)
    );

    // Паддинг справа не должен менять вектор: сравниваем одиночный encode и батч.
    let batch = enc.encode_batch(
        &tok,
        &[
            d1.to_string(),
            repeated("Длинный текст-наполнитель дляCreation паддинга. ", 40),
            d3.to_string(),
        ],
    )?;
    println!(
        "инвариантность к паддингу: cos(alone, in batch) = {:.9} / {:.9}",
        embed::cosine(&a1, &batch[0]),
        embed::cosine(&a3, &batch[2])
    );

    println!();
    println!("cross-lingual и тематическая связность:");
    let pairs = [
        ("D1 EN ↔ D2 RU (перевод)", embed::cosine(&a1, &a2)),
        ("D1 EN ↔ D3 EN (разные темы)", embed::cosine(&a1, &a3)),
        ("D4 RU ↔ D5 RU (оба про PG)", embed::cosine(&a4, &a5)),
        ("D1 EN ↔ D5 MIX (разные темы)", embed::cosine(&a1, &a5)),
        (
            "D3 EN ↔ D5 MIX (оба про advisory lock)",
            embed::cosine(&a3, &a5),
        ),
    ];
    for (name, c) in pairs {
        println!("  {name:<42} {c:+.4}");
    }
    Ok(())
}

fn md_cmd(o: &Opts) -> anyhow::Result<()> {
    let path = o.arg(0)?;
    let src = std::fs::read_to_string(&path)?;
    let (tok, _enc) = embed::load_pair(&o.model)?;
    let count = count_fn(&tok);
    let spans = spans_fn(&tok);
    let chunks = chunk::chunk_markdown(&src, &count, &spans, o.min, o.max);
    println!(
        "{} → {} чанков (min={} max={})",
        path,
        chunks.len(),
        o.min,
        o.max
    );
    for (i, c) in chunks.iter().enumerate() {
        let first = c.markdown.lines().nth(1).unwrap_or("").trim();
        println!(
            "  #{:<3} {:>5} tok  {:<46} {}",
            i + 1,
            c.tokens,
            c.heading_path.chars().take(40).collect::<String>(),
            first.chars().take(60).collect::<String>()
        );
    }
    let code = src.matches("```").count() / 2;
    println!("fenced code blocks в исходнике: {code}");
    Ok(())
}

fn qvec(o: &Opts) -> anyhow::Result<()> {
    let text = o.arg(0)?;
    let (tok, enc) = embed::load_pair(&o.model)?;
    println!("{}", db::vector_literal(&enc.encode(&tok, &text)?));
    Ok(())
}

fn qsql(o: &Opts) -> anyhow::Result<()> {
    let text = o.arg(0)?;
    let (tok, enc) = embed::load_pair(&o.model)?;
    let q = enc.encode(&tok, &text)?;
    let bank = match &o.bank {
        Some(b) => format!("'{}'", b.replace('\'', "''")),
        None => "null".to_string(), // все банки
    };
    let limit = o.limit.unwrap_or(10);
    println!(
        "select * from hybrid_search(\n  {bank},\n  '{}',\n  '{}'::vector,\n  {limit}\n);",
        text.replace('\'', "''"),
        db::vector_literal(&q)
    );
    Ok(())
}

/// Загрузка корпуса через API: файлы уходят как есть, чанкуют и кодируют их на
/// стороне сервиса. Локальный путь ниже остаётся для dev — он гоняет чанкер сам.
async fn ingest_via_api(cred: &cli::Credentials, o: &Opts) -> anyhow::Result<()> {
    let (base, key) = cred.service()?;
    let corpus = o
        .corpus
        .clone()
        .ok_or_else(|| anyhow::anyhow!("укажи --corpus DIR"))?;
    anyhow::ensure!(corpus.is_dir(), "{} не директория", corpus.display());

    let mut files = walk(&corpus, "md")?;
    files.sort();
    if let Some(n) = o.limit {
        files.truncate(n);
    }
    let mut ok = 0usize;
    let mut failed = 0usize;
    for path in &files {
        let Ok(src) = std::fs::read_to_string(path) else {
            tracing::warn!(file = %path.display(), "файл пропущен: не utf-8");
            failed += 1;
            continue;
        };
        let rel = path
            .strip_prefix(&corpus)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        // Банк по умолчанию — первый сегмент пути; корневые файлы не имеют банка.
        let bank = cred
            .bank
            .clone()
            .unwrap_or_else(|| rel.split('/').next().unwrap_or("_root").to_string());
        let bank = if rel.contains('/') {
            bank
        } else {
            "_root".to_string()
        };
        match cli::call(
            "PUT",
            &cli::doc_url(base, &bank, &rel),
            key,
            Some(("text/markdown", src)),
        ) {
            Ok(_) => ok += 1,
            Err(e) => {
                failed += 1;
                tracing::error!(file = %rel, "не принято: {e}");
            }
        }
    }
    println!("принято {ok}, с ошибкой {failed}");
    Ok(())
}

async fn ingest(o: &Opts) -> anyhow::Result<()> {
    let cred = cli::resolve(o.url.clone(), o.key.clone(), o.bank.clone());
    if cred.base_url.is_some() {
        return ingest_via_api(&cred, o).await;
    }
    let corpus = o
        .corpus
        .clone()
        .ok_or_else(|| anyhow::anyhow!("укажи --corpus DIR"))?;
    anyhow::ensure!(corpus.is_dir(), "{} не директория", corpus.display());

    let (tok, enc) = embed::load_pair(&o.model)?;
    let count = count_fn(&tok);
    let spans = spans_fn(&tok);
    let mut client = db::connect_migrated(&o.db).await?;

    let mut files: Vec<PathBuf> = walk(&corpus, "md")?;
    files.sort();
    if let Some(n) = o.limit {
        files.truncate(n);
    }
    tracing::info!(
        files = files.len(),
        min_tokens = o.min,
        max_tokens = o.max,
        corpus = %corpus.display(),
        "индексация корпуса"
    );

    let total_t0 = Instant::now();
    let mut totals = Stats::default();
    let mut skipped = 0usize;
    for (i, path) in files.iter().enumerate() {
        let Ok(src) = std::fs::read_to_string(path) else {
            tracing::warn!(file = %path.display(), "файл пропущен: не utf-8");
            continue;
        };
        let rel = path
            .strip_prefix(&corpus)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let bank = o
            .bank
            .clone()
            .unwrap_or_else(|| rel.split('/').next().unwrap_or("_root").to_string());
        let bank = if rel.contains('/') {
            bank
        } else {
            "_root".to_string()
        };

        let t0 = Instant::now();
        let chunks = chunk::chunk_markdown(&src, &count, &spans, o.min, o.max);
        let chunk_ms = t0.elapsed().as_millis() as u64;

        let mut rows: Vec<db::ChunkRow> = Vec::with_capacity(chunks.len());
        let mut vectors: Vec<Vec<f32>> = Vec::with_capacity(chunks.len());
        let t1 = Instant::now();
        for batch in chunks.chunks(8) {
            let texts: Vec<String> = batch.iter().map(|c| c.markdown.clone()).collect();
            vectors.extend(enc.encode_batch(&tok, &texts)?);
        }
        let embed_ms = t1.elapsed().as_millis() as u64;

        for (c, v) in chunks.iter().zip(&vectors) {
            rows.push(db::ChunkRow {
                heading_path: &c.heading_path,
                markdown: &c.markdown,
                plain: &c.plain,
                tokens: c.tokens,
                embedding: v,
            });
        }
        let title = src
            .lines()
            .find(|l| l.starts_with('#'))
            .map(|l| l.trim_start_matches('#').trim().to_string())
            .unwrap_or_default();
        let hash = sha256(src.as_bytes());
        let doc = db::NewDocument {
            bank: &bank,
            key: &rel,
            markdown: &src,
            title: &title,
            bytes: src.len(),
            content_hash: &hash,
        };
        // Тот же контент уже лежит готовой ревизией — эмбеддинги не считаем.
        if db::ready_hash(&mut client, &bank, &rel).await?.as_deref() == Some(hash.as_str()) {
            tracing::info!(file = %rel, "no-op: тот же hash, ревизия готова");
            skipped += 1;
            continue;
        }
        let t2 = Instant::now();
        if !db::bank_exists(&mut client, &bank).await? {
            anyhow::bail!("банк {bank} не найден; создайте его командой POST /v1/banks");
        }
        let dref = db::begin_document(&mut client, &doc).await?;
        db::finalize_document(&mut client, &dref, &rows).await?;
        let db_ms = t2.elapsed().as_millis() as u64;

        totals.files += 1;
        totals.chunks += rows.len();
        let file_tokens: u64 = rows.iter().map(|r| r.tokens as u64).sum();
        totals.tokens += file_tokens;
        totals.chunk_ms += chunk_ms;
        totals.embed_ms += embed_ms;
        totals.db_ms += db_ms;
        let embed_tps = if embed_ms > 0 {
            file_tokens as f64 / (embed_ms as f64 / 1000.0)
        } else {
            0.0
        };
        tracing::info!(
            progress = format!("{}/{}", i + 1, files.len()),
            file = %rel,
            bank = %bank,
            generation = dref.generation,
            tokens = file_tokens,
            chunks = rows.len(),
            chunk_ms,
            embed_ms,
            db_ms,
            embed_tokens_per_s = (embed_tps * 10.0).round() / 10.0,
            "документ проиндексирован"
        );
    }
    let wall_s = total_t0.elapsed().as_secs_f64();
    tracing::info!(
        files = totals.files,
        chunks = totals.chunks,
        tokens = totals.tokens,
        skipped_unchanged = skipped,
        chunk_ms = totals.chunk_ms,
        embed_ms = totals.embed_ms,
        db_ms = totals.db_ms,
        embed_tokens_per_s = if totals.embed_ms > 0 {
            (totals.tokens as f64 / (totals.embed_ms as f64 / 1000.0) * 10.0).round() / 10.0
        } else {
            0.0
        },
        end_to_end_tokens_per_s = if wall_s > 0.0 {
            (totals.tokens as f64 / wall_s * 10.0).round() / 10.0
        } else {
            0.0
        },
        wall_s = (wall_s * 10.0).round() / 10.0,
        "индексация корпуса завершена"
    );
    Ok(())
}

#[derive(Default)]
struct Stats {
    files: usize,
    chunks: usize,
    tokens: u64,
    chunk_ms: u64,
    embed_ms: u64,
    db_ms: u64,
}

fn walk(dir: &Path, ext: &str) -> anyhow::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            out.extend(walk(&path, ext)?);
        } else if path.extension().is_some_and(|e| e == ext) {
            out.push(path);
        }
    }
    Ok(out)
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}
/// Оценка качества поиска по ручной разметке (§15, этап 6).
///
/// Формат файла — TSV: `запрос <TAB> ключ1,ключ2` (ключи как в API, слэши
/// внутри разрешены). Релевантность размечается человеком по содержимому банка,
/// а не выбирается по текущей выдаче: иначе метрика меряет саму себя.
async fn eval(o: &Opts) -> anyhow::Result<()> {
    let path = o
        .labels
        .clone()
        .ok_or_else(|| anyhow::anyhow!("нужен --labels FILE"))?;
    let raw = std::fs::read_to_string(&path)
        .map_err(|e| anyhow::anyhow!("чтение разметки {}: {e}", path.display()))?;

    let mut cases: Vec<(String, Vec<String>)> = Vec::new();
    for (n, line) in raw.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (q, keys) = line
            .split_once('\t')
            .ok_or_else(|| anyhow::anyhow!("строка {}: нужен разделитель TAB", n + 1))?;
        let relevant: Vec<String> = keys
            .split(',')
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .collect();
        if relevant.is_empty() {
            anyhow::bail!("строка {}: нет релевантных ключей", n + 1);
        }
        cases.push((q.to_string(), relevant));
    }
    if cases.is_empty() {
        anyhow::bail!("в разметке нет ни одного запроса");
    }

    let (tok, enc) = embed::load_pair(&o.model)?;
    let client = &mut db::connect_migrated(&o.db).await?;

    let k_recall = 20;
    let k_gain = 10;
    let mut recalls: Vec<f64> = Vec::new();
    let mut ndcg: Vec<f64> = Vec::new();

    for (q, relevant) in &cases {
        let texts = vec![q.clone()];
        let qvec = enc.encode_batch(&tok, &texts)?;
        let rows = client
            .query(
                "select document_key from hybrid_search($1::text, $2::text, $3::text::vector, $4::integer, 60, 50)",
                &[&None::<String>, q, &db::vector_literal(&qvec[0]), &k_recall],
            )
            .await?;
        let got: Vec<String> = rows.iter().map(|r| r.get(0)).collect();

        // Recall@k_recall: какая доля размеченно релевантного попала в выдачу.
        let hit = relevant.iter().filter(|k| got.contains(k)).count();
        let recall = hit as f64 / relevant.len() as f64;

        // nDCG@k_gain при бинарной релевантности: IDCG — все релевантные в начале.
        let dcg: f64 = got
            .iter()
            .take(k_gain)
            .enumerate()
            .filter(|(_, key)| relevant.contains(key))
            .map(|(i, _)| 1.0 / ((i as f64 + 1.0).log2()))
            .sum();
        let idcg: f64 = (1..=k_gain.min(relevant.len()))
            .map(|i| 1.0 / ((i as f64 + 1.0).log2()))
            .sum();
        let score = if idcg > 0.0 { dcg / idcg } else { 1.0 };

        recalls.push(recall);
        ndcg.push(score);
        let missing: Vec<&str> = relevant
            .iter()
            .filter(|k| !got.contains(k))
            .map(|k| k.as_str())
            .collect();
        println!(
            "recall@{k_recall}={recall:.3} nDCG@{k_gain}={score:.3}  {q}\n    в выдаче {} из {} чанков; не нашли: {}",
            got.len(),
            relevant.len(),
            if missing.is_empty() { "—".to_string() } else { missing.join(", ") }
        );
    }

    let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
    println!(
        "\nзапросов: {}  средний recall@{k_recall}: {:.3}  средний nDCG@{k_gain}: {:.3}",
        cases.len(),
        mean(&recalls),
        mean(&ndcg)
    );
    Ok(())
}

/// Поиск через слушателя: веса модели нужны только там, где он работает.
async fn search_via_api(
    url: &str,
    key: &str,
    bank: Option<&str>,
    color: Option<bool>,
    text: &str,
    limit: i32,
) -> anyhow::Result<()> {
    let bank = bank.ok_or_else(|| anyhow::anyhow!("нужен банк: --bank или -b"))?;
    let body = serde_json::json!({ "query": text, "limit": limit });
    let res = cli::call(
        "POST",
        &format!("{}/v1/banks/{bank}/search", url.trim_end_matches('/')),
        key,
        Some(("application/json", body.to_string())),
    )?;
    let items = res["items"].as_array().cloned().unwrap_or_default();
    if items.is_empty() {
        println!("ничего не найдено");
        return Ok(());
    }
    println!("запрос: {text}");
    let color_on = render::decide(color);
    for (i, it) in items.iter().enumerate() {
        println!(
            "\n{}",
            render::rule(
                &format!("{} · {}", i + 1, it["document_key"].as_str().unwrap_or("?")),
                color_on
            )
        );
        // Место в документе печатаем только у вложенного breadcrumb: одиночный
        // заголовок и так первой строкой идёт в теле чанка.
        let head = it["heading_path"].as_str().unwrap_or("");
        let nested = if head.contains(" > ") {
            format!(" · {head}")
        } else {
            String::new()
        };
        println!(
            "{}",
            render::meta(
                &format!(
                    "чанк {} · {} токенов{nested}",
                    it["chunk_no"].as_i64().unwrap_or(0),
                    it["tokens"].as_i64().unwrap_or(0)
                ),
                color_on
            )
        );
        println!(
            "{}",
            render::markdown(it["markdown"].as_str().unwrap_or("").trim(), color_on)
        );
    }
    Ok(())
}

/// Поиск из CLI: через сервис по сети, если задан `--url` (или `MNEMO_BASE_URL`), иначе локально.
///
/// Локальный путь годится для отладки и проверок «находит ли корпус»; он требует веса модели
/// рядом. Сетевой работает там, где модели нет: запрос кодирует сервис.
async fn search_cmd(o: &Opts) -> anyhow::Result<()> {
    let text = o.arg(0)?;
    let limit = o.limit.unwrap_or(8).min(50) as i32;

    let cred = cli::resolve(o.url.clone(), o.key.clone(), o.bank.clone());
    if cred.base_url.is_some() {
        let (url, key) = cred.service()?;
        return search_via_api(url, key, cred.bank.as_deref(), o.color, &text, limit).await;
    }

    let (tok, enc) = embed::load_pair(&o.model)?;
    let t0 = std::time::Instant::now();
    let qvec = enc.encode(&tok, text.as_str())?;
    let encode_ms = t0.elapsed().as_millis();

    let client = &mut db::connect_migrated(&o.db).await?;
    let t0 = std::time::Instant::now();
    let rows = client
        .query(
            "select rank, document_key, chunk_no, tokens, score::float8 as score, heading_path, snippet \
             from hybrid_search($1::text, $2::text, $3::text::vector, $4::integer, 60, 50)",
            &[&o.bank.as_deref(), &text, &db::vector_literal(&qvec), &limit],
        )
        .await?;
    let search_ms = t0.elapsed().as_millis();

    if rows.is_empty() {
        println!("ничего не найдено (encode {encode_ms} ms, поиск {search_ms} ms)");
        return Ok(());
    }
    println!("запрос: {text}");
    println!(
        "найдено {} чанков; encode {encode_ms} ms, поиск {search_ms} ms",
        rows.len()
    );
    for r in rows.iter() {
        let rank: i32 = r.get("rank");
        let key: &str = r.get("document_key");
        let head: &str = r.get("heading_path");
        let snip: &str = r.get("snippet");
        println!(
            "\n#{:<2} {} #{} — {} токенов, score {:.6}",
            rank,
            key,
            r.get::<_, i32>("chunk_no"),
            r.get::<_, i32>("tokens"),
            r.get::<_, f64>("score")
        );
        if !head.is_empty() {
            println!("     {}", head.replace('\n', " / "));
        }
        let one_line: String = snip.chars().take(160).collect();
        println!("     {}", one_line.replace('\n', " "));
    }
    Ok(())
}
