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
async fn main() {
    obs::init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (cmd, rest) = args
        .split_first()
        .map(|(c, r)| (c.as_str(), r.to_vec()))
        .unwrap_or(("help", vec![]));

    // Справка и версия есть у любой команды и разбираются до строгих флагов.
    if cmd == "--version" || cmd == "-V" || rest.iter().any(|a| a == "--version" || a == "-V") {
        println!("mnemo {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if cmd == "--help" || cmd == "-h" || rest.iter().any(|a| a == "--help" || a == "-h") {
        help(cmd);
        return;
    }
    if cmd == "help" {
        help(rest.first().map(String::as_str).unwrap_or(""));
        return;
    }

    let o = match Opts::parse(cmd, &rest) {
        Ok(o) => o,
        Err(msg) => {
            let color = render::decide(None);
            eprintln!("{}", render::err(&msg, color));
            eprintln!("{}", render::meta(&format!("подсказка: mnemo {cmd} --help"), color));
            std::process::exit(2);
        }
    };

    let result = match cmd {
        "serve" => serve_cmd(&o).await,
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
            let color = render::decide(None);
            eprintln!("{}", render::err(&format!("неизвестная команда: {cmd}"), color));
            eprintln!("{}", render::meta("подсказка: mnemo --help", color));
            std::process::exit(2);
        }
    };

    if let Err(e) = result {
        let color = render::decide(o.color);
        eprintln!("{}", render::err(&format!("ошибка: {e}"), color));
        for cause in e.chain().skip(1) {
            eprintln!("{}", render::meta(&format!("  причина: {cause}"), color));
        }
        if let Some(hint) = error_hint(&e) {
            eprintln!("{}", render::meta(hint, color));
        }
        std::process::exit(1);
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
    /// --json: машинный вывод вместо человеческого (stdout — только данные).
    json: bool,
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
    fn parse(cmd: &str, args: &[String]) -> Result<Self, String> {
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
            json: false,
            positional: vec![],
        };
        let allowed = allowed_flags(cmd);
        let mut it = args.iter();
        while let Some(a) = it.next() {
            if a == "--color" {
                o.color = Some(true);
                continue;
            }
            if a == "--no-color" {
                o.color = Some(false);
                continue;
            }
            // Опечатка во флаге не должна молча менять поведение: неизвестный
            // флаг — ошибка использования, а не позиционный аргумент.
            if a.starts_with('-') && !allowed.contains(&a.as_str()) {
                let mut list = allowed.to_vec();
                list.extend(["--color", "--no-color", "--help"]);
                return Err(format!(
                    "неизвестный флаг {a} для команды {cmd}; допустимы: {}",
                    list.join(", ")
                ));
            }
            // Значение обязательно: `--bank` в конце строки — ошибка, а не пустой банк.
            let mut value = || -> Result<String, String> {
                it.next()
                    .cloned()
                    .ok_or_else(|| format!("флагу {a} нужно значение"))
            };
            match a.as_str() {
                "--model" => o.model = PathBuf::from(value()?),
                "--db" => {
                    o.db = value()?;
                    o.db_explicit = true;
                }
                "--min" => o.min = num(a, &value()?)?,
                "--max" => o.max = num(a, &value()?)?,
                "--bank" | "-b" => o.bank = Some(value()?),
                "--limit" => o.limit = Some(num(a, &value()?)?),
                "--corpus" => o.corpus = Some(PathBuf::from(value()?)),
                "--labels" => o.labels = Some(PathBuf::from(value()?)),
                "--scope" => o.scope = Some(value()?),
                "--label" => o.label = Some(value()?),
                "--config" | "-c" => o.config = Some(PathBuf::from(value()?)),
                "--url" => o.url = Some(value()?),
                "--key" => o.key = Some(value()?),
                "--json" => o.json = true,
                _ => o.positional.push(a.clone()),
            }
        }
        Ok(o)
    }
    fn arg(&self, i: usize) -> anyhow::Result<String> {
        self.positional
            .get(i)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("не задан аргумент #{i}"))
    }
}

/// Флаги, которые понимает команда. Всё прочее — ошибка использования.
fn allowed_flags(cmd: &str) -> &'static [&'static str] {
    match cmd {
        "serve" => &["--config", "-c"],
        "ingest" => &[
            "--corpus", "--bank", "-b", "--limit", "--db", "--model", "--min", "--max",
            "--url", "--key", "--json",
        ],
        "search" => &["--bank", "-b", "--limit", "--url", "--key", "--model", "--db", "--json"],
        "admin" => &["--scope", "--bank", "-b", "--label", "--url", "--key", "--db", "--json"],
        "eval" => &["--labels", "--model", "--db", "--bank", "-b", "--limit"],
        "check" | "bench" | "qvec" => &["--model"],
        "md" => &["--min", "--max"],
        "qsql" => &["--model", "--bank", "-b"],
        _ => &[],
    }
}

fn num(flag: &str, v: &str) -> Result<usize, String> {
    v.parse()
        .map_err(|_| format!("флаг {flag} ожидает число, получено '{v}'"))
}

async fn serve_cmd(o: &Opts) -> anyhow::Result<()> {
    let path = o
        .config
        .clone()
        .unwrap_or_else(|| PathBuf::from("mnemo.toml"));
    let cfg = config::load(&path)?;
    match service::run(&cfg).await {
        Ok(()) => Ok(()),
        Err(_) => std::process::exit(1),
    }
}

/// Подсказка к частым ошибкам: смотрим всю цепочку причин, не только верх.
fn error_hint(e: &anyhow::Error) -> Option<&'static str> {
    let text = e
        .chain()
        .map(|c| c.to_string())
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    if text.contains("refused") || text.contains("timed out") || text.contains("timeout") {
        Some("подсказка: сервис запущен? mnemo serve --config FILE, либо проверьте --url/--db")
    } else if text.contains("safetensors") || text.contains("tokenizer") || text.contains("model") {
        Some("подсказка: для поиска без весов модели используйте --url и --key (или ~/.config/mnemo/config.toml)")
    } else {
        None
    }
}

/// Справка: общая — по группам команд, per-command — флаги и примеры.
/// Группы не случайны: qvec не равноправен search, и справка должна это говорить.
fn help(cmd: &str) {
    let color = render::decide(None);
    let dim = |s: &str| render::meta(s, color);
    match cmd {
        "serve" => {
            println!("{}", render::rule("mnemo serve — запустить HTTP-сервис", color));
            println!("API + очередь обработки документов + поиск. К нему подключаются агент и CLI.\n");
            println!("использование: mnemo serve [--config FILE]");
            println!("  --config, -c FILE   конфиг (по умолчанию mnemo.toml)\n");
            println!("{}", dim("пример: mnemo serve --config /ya-mnemo/etc/mnemo.toml"));
        }
        "ingest" => {
            println!("{}", render::rule("mnemo ingest — загрузить корпус в базу знаний", color));
            println!("Markdown → чанки → векторы → индекс. Без этого искать нечего.\n");
            println!("использование: mnemo ingest --corpus DIR [--bank B] [--limit N]");
            println!("  --corpus DIR        каталог с .md (обязателен)");
            println!("  --bank, -b B        банк (по умолчанию default)");
            println!("  --limit N           только первые N файлов");
            println!("  --url URL --key K   через сервис; иначе прямо в базу (--db)");
            println!("  --json              итоговая сводка объектом\n");
            println!("{}", dim("пример: mnemo ingest --corpus ./docs --bank docs"));
        }
        "search" => {
            println!("{}", render::rule("mnemo search — найти по смыслу", color));
            println!("Ищет в том числе между языками: русский запрос находит английский текст.\n");
            println!("использование: mnemo search ЗАПРОС [--bank B] [--limit N]");
            println!("  --bank, -b B        банк (по умолчанию из конфига)");
            println!("  --limit N           сколько чанков (по умолчанию 8, максимум 50)");
            println!("  --url URL --key K   через сервис: модель не нужна");
            println!("  --json              результат объектом (те же поля, что у HTTP API)\n");
            println!("примеры:");
            println!("{}", dim("  mnemo search \"как настроить репликацию\" --limit 5"));
            println!("{}", dim("  mnemo search --json \"pooler\" | jq '.items[0].markdown'"));
        }
        "admin" => {
            println!("{}", render::rule("mnemo admin — API-ключи", color));
            println!("Выдать, посмотреть, отозвать. Ключ показывается один раз.\n");
            println!("использование: mnemo admin create-key [--scope admin|bank] [--bank B] [--label L]");
            println!("               mnemo admin list-keys [--json]");
            println!("               mnemo admin revoke-key UUID");
            println!("  --scope admin|bank  область ключа (по умолчанию bank)");
            println!("  --bank, -b B        банк для bank-ключа");
            println!("  --label L           человекочитаемая метка");
            println!("  --json              list-keys объектом\n");
            println!("{}", dim("пример: mnemo admin create-key --scope bank --bank docs --label 'агент поддержки'"));
        }
        "check" => {
            println!("{}", render::rule("mnemo check — модель здорова?", color));
            println!("Инварианты векторов и cross-lingual связность. Прогоняйте после установки.\n");
            println!("использование: mnemo check [--model DIR] [--json]");
            println!("код возврата 3, если инварианты провалены");
        }
        "bench" => {
            println!("{}", render::rule("mnemo bench — как быстро?", color));
            println!("Загрузка модели и латентность кодирования на CPU.\n");
            println!("использование: mnemo bench [--model DIR] [--json]");
        }
        "eval" => {
            println!("{}", render::rule("mnemo eval — как хорошо ищет?", color));
            println!("Recall@k и nDCG@k по ручной разметке: качество поиска на вашем корпусе.\n");
            println!("использование: mnemo eval --labels FILE [--bank B] [--limit N] [--json]");
            println!("  --labels FILE       разметка: запрос → релевантные документы");
        }
        "md" => {
            println!("{}", render::rule("mnemo md — как чанкер режет файл (dev)", color));
            println!("Границы чанков и токены на реальном файле: отладка чанкера.\n");
            println!("использование: mnemo md FILE [--min N] [--max N]");
        }
        "qvec" => {
            println!("{}", render::rule("mnemo qvec — вектор запроса числом (dev)", color));
            println!("Для подстановки в SQL руками.\n");
            println!("использование: mnemo qvec \"запрос\" [--model DIR]");
        }
        "qsql" => {
            println!("{}", render::rule("mnemo qsql — готовый SQL с вектором (dev)", color));
            println!("Выполните в базе напрямую, в обход сервиса.\n");
            println!("использование: mnemo qsql \"запрос\" [--bank B]");
        }
        _ => {
            println!("mnemo {} — база знаний для AI-агентов: Markdown → поиск по смыслу\n", env!("CARGO_PKG_VERSION"));
            println!("использование: mnemo КОМАНДА [флаги]      mnemo КОМАНДА --help — подробнее");
            println!("{}", render::rule("Повседневные", color));
            println!("  serve     запустить HTTP-сервис (API + очередь + поиск)");
            println!("  ingest    загрузить корпус Markdown в базу знаний");
            println!("  search    найти по смыслу, в том числе между языками");
            println!("  admin     выдать/посмотреть/отозвать API-ключи");
            println!("{}", render::rule("Диагностика и качество", color));
            println!("  check     модель здорова? инварианты и cross-lingual");
            println!("  bench     как быстро? латентность кодирования на CPU");
            println!("  eval      как хорошо ищет? Recall@k и nDCG@k по разметке");
            println!("{}", render::rule("Отладка внутренностей (dev)", color));
            println!("  md        как чанкер режет файл на фрагменты");
            println!("  qvec      вектор запроса числом (для ручного SQL)");
            println!("  qsql      готовый SQL-запрос с вектором\n");
            println!("общие: --color / --no-color   цвет (по умолчанию в TTY; NO_COLOR уважается)");
            println!("       --json                 машинный вывод: search, admin list-keys,");
            println!("                              check, bench, eval, ingest");
            println!("{}", dim("реквизиты: ~/.config/mnemo/config.toml или --url/--key; прямой доступ к базе — --db"));
            println!("{}", dim("коды возврата: 0 успех, 1 ошибка, 2 неверное использование, 3 провал инвариантов check"));
        }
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
    if o.json && o.positional.first().map(String::as_str) != Some("list-keys") {
        eprintln!("{}", render::err("--json поддерживает только admin list-keys", render::decide(None)));
        std::process::exit(2);
    }
    // Явный --db важнее конфига: иначе «первый ключ» уходит в чужой сервис, а
    // молча — ровно та ошибка, из-за которой ключей в базе не оказывается.
    let cred = cli::resolve(o.url.clone(), o.key.clone(), None);
    if !o.db_explicit && cred.base_url.is_some() {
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
    let color = render::decide(o.color);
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
                "{}",
                render::ok(
                    &format!(
                        "key_id {}  scope {scope}  банк {}",
                        res["key_id"].as_str().unwrap_or("-"),
                        bank.unwrap_or_else(|| "-".into())
                    ),
                    color
                )
            );
        }
        "list-keys" => {
            let res = cli::call(
                "GET",
                &format!("{}/v1/admin/keys", base.trim_end_matches('/')),
                key,
                None,
            )?;
            if o.json {
                println!("{}", serde_json::to_string(&res)?);
                return Ok(());
            }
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
            eprintln!("{}", render::ok(&format!("ключ {id} отозван"), color));
        }
        other => anyhow::bail!(
            "неизвестная команда admin: {other} (create-key | list-keys | revoke-key)"
        ),
    }
    Ok(())
}

/// Первый ключ и отладка на сервере: прямо в базу, адрес берётся только из `--db`.
async fn admin_via_db(o: &Opts) -> anyhow::Result<()> {
    let color = render::decide(o.color);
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
                "{}",
                render::ok(
                    &format!(
                        "key_id {id}  scope {scope}  bank {}  label {label}",
                        bank.unwrap_or_else(|| "-".into())
                    ),
                    color
                )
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
            if o.json {
                let ts = |v: Option<time::OffsetDateTime>| {
                    v.map(|t| {
                        t.format(&time::format_description::well_known::Rfc3339)
                            .unwrap_or_default()
                    })
                };
                let keys: Vec<serde_json::Value> = rows
                    .iter()
                    .map(|r| {
                        serde_json::json!({
                            "key_id": r.get::<_, uuid::Uuid>(0).to_string(),
                            "prefix": r.get::<_, String>(1),
                            "scope": r.get::<_, String>(2),
                            "bank": r.get::<_, Option<String>>(3),
                            "label": r.get::<_, String>(4),
                            "created_at": ts(r.get(5)),
                            "last_used_at": ts(r.get(6)),
                            "revoked": r.get::<_, Option<time::OffsetDateTime>>(7).is_some(),
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string(&serde_json::json!({ "keys": keys }))?);
                return Ok(());
            }
            if rows.is_empty() {
                eprintln!("{}", render::warn("ключей нет; выдайте первый: mnemo admin create-key --scope admin", color));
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
            eprintln!("{}", render::ok(&format!("ключ {parsed} отозван"), color));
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
    let mut results = Vec::new();
    if !o.json {
        println!("загрузка модели: {:.0} ms", load.as_millis());
        println!(
            "{:<12} {:>8} {:>10} {:>10} {:>12}",
            "случай", "tokens", "p50 (ms)", "прогон", "tok/s"
        );
    }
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
        let tps = tokens as f64 / (p50 / 1000.0);
        results.push(serde_json::json!({
            "case": name, "tokens": tokens, "p50_ms": p50, "runs": 3, "tokens_per_s": tps
        }));
        if !o.json {
            println!("{name:<10} {tokens:>8} {p50:>10.1} {:>10} {tps:>12.1}", "3");
        }
    }
    if o.json {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({ "load_ms": load.as_millis(), "cases": results }))?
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
    let n1 = norm(&a1);
    let det = embed::cosine(&a1, &v(d1));
    // Паддинг справа не должен менять вектор: сравниваем одиночный encode и батч.
    let batch = enc.encode_batch(
        &tok,
        &[
            d1.to_string(),
            repeated("Длинный текст-наполнитель дляCreation паддинга. ", 40),
            d3.to_string(),
        ],
    )?;
    let pad1 = embed::cosine(&a1, &batch[0]);
    let pad3 = embed::cosine(&a3, &batch[2]);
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

    // Инварианты с порогами: проверка должна уметь провалиться, иначе это не проверка.
    let mut failed: Vec<&str> = Vec::new();
    if (n1 - 1.0).abs() > 1e-3 {
        failed.push("норма вектора ≠ 1");
    }
    if a1.len() != 1024 {
        failed.push("размерность ≠ 1024");
    }
    if det < 0.999999 {
        failed.push("encode не детерминирован");
    }
    if pad1 < 0.9999 || pad3 < 0.9999 {
        failed.push("паддинг меняет вектор");
    }
    if pairs[0].1 <= pairs[1].1 || pairs[4].1 <= pairs[3].1 {
        failed.push("cross-lingual связность нарушена");
    }
    let ok = failed.is_empty();

    if o.json {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "norm": n1,
                "dim": a1.len(),
                "determinism_cos": det,
                "padding_cos": [pad1, pad3],
                "pairs": pairs.iter().map(|(name, c)| serde_json::json!({"name": name, "cosine": c})).collect::<Vec<_>>(),
                "failed": failed,
                "ok": ok,
            }))?
        );
    } else {
        let color = render::decide(o.color);
        println!("норма ‖v‖₂: {n1:.6} (ожидается 1.0)");
        println!("размерность: {}", a1.len());
        println!("детерминизм (тот же текст дважды): cos = {det:.9}");
        println!("инвариантность к паддингу: cos(alone, in batch) = {pad1:.9} / {pad3:.9}");
        println!();
        println!("cross-lingual и тематическая связность:");
        for (name, c) in pairs {
            println!("  {name:<42} {c:+.4}");
        }
        if ok {
            println!("{}", render::ok("инварианты пройдены", color));
        } else {
            for f in &failed {
                println!("{}", render::err(&format!("ПРОВАЛ: {f}"), color));
            }
        }
    }
    if !ok {
        std::process::exit(3);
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
    let mut skipped = 0usize;
    let color = render::decide(o.color);
    let total = files.len();
    for (i, path) in files.iter().enumerate() {
        let rel = path
            .strip_prefix(&corpus)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        // Прогресс — в stderr: stdout остаётся чистым для --json и пайпов.
        let progress = |status: &str| {
            eprintln!(
                "{} {status}",
                render::meta(&format!("[{}/{total}] {rel} …", i + 1), color)
            );
        };
        let Ok(src) = std::fs::read_to_string(path) else {
            tracing::warn!(file = %path.display(), "файл пропущен: не utf-8");
            failed += 1;
            progress(&render::err("ошибка: не utf-8", color));
            continue;
        };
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
            Ok(res) => {
                if res["unchanged"].as_bool() == Some(true) {
                    skipped += 1;
                    progress("пропущен: не менялся");
                } else {
                    ok += 1;
                    progress(&render::ok("ok", color));
                }
            }
            Err(e) => {
                failed += 1;
                tracing::error!(file = %rel, "не принято: {e}");
                progress(&render::err(&format!("ошибка: {e}"), color));
            }
        }
    }
    if o.json {
        println!(
            "{}",
            serde_json::to_string(
                &serde_json::json!({"accepted": ok, "failed": failed, "skipped": skipped})
            )?
        );
    } else {
        let line = format!("принято {ok}, пропущено {skipped}, с ошибкой {failed}");
        println!(
            "{}",
            if failed > 0 {
                render::err(&line, color)
            } else {
                render::ok(&line, color)
            }
        );
    }
    Ok(())
}

async fn ingest(o: &Opts) -> anyhow::Result<()> {
    let cred = cli::resolve(o.url.clone(), o.key.clone(), o.bank.clone());
    // --db передан явно — заливаем в базу, а не в сервис из конфига.
    if !o.db_explicit && cred.base_url.is_some() {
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
    let color = render::decide(o.color);
    let total = files.len();
    for (i, path) in files.iter().enumerate() {
        let Ok(src) = std::fs::read_to_string(path) else {
            tracing::warn!(file = %path.display(), "файл пропущен: не utf-8");
            eprintln!("{}", render::err(&format!("ошибка: {} не utf-8", path.display()), color));
            continue;
        };
        let rel = path
            .strip_prefix(&corpus)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        // Прогресс — в stderr: stdout остаётся чистым для --json и пайпов.
        let progress = |status: &str| {
            eprintln!(
                "{} {status}",
                render::meta(&format!("[{}/{total}] {rel} …", i + 1), color)
            );
        };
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
            progress("пропущен: не менялся");
            continue;
        }
        let t2 = Instant::now();
        if !db::bank_exists(&mut client, &bank).await? {
            anyhow::bail!("банк {bank} не найден; создайте его командой POST /v1/banks");
        }
        let dref = db::begin_document(&mut client, &doc).await?;
        db::finalize_document(&mut client, &dref, &rows).await?;
        let db_ms = t2.elapsed().as_millis() as u64;
        progress(&render::ok("ok", color));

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
    if o.json {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "accepted": totals.files,
                "failed": 0,
                "skipped": skipped,
                "chunks": totals.chunks,
                "tokens": totals.tokens,
                "seconds": (wall_s * 10.0).round() / 10.0,
            }))?
        );
    } else {
        let line = format!(
            "принято {}, пропущено {}, чанков {}, токенов {} за {:.1} с",
            totals.files, skipped, totals.chunks, totals.tokens, wall_s
        );
        println!("{}", render::ok(&line, color));
    }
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
        if !o.json {
            println!(
                "recall@{k_recall}={recall:.3} nDCG@{k_gain}={score:.3}  {q}\n    в выдаче {} из {} чанков; не нашли: {}",
                got.len(),
                relevant.len(),
                if missing.is_empty() { "—".to_string() } else { missing.join(", ") }
            );
        }
    }

    let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
    if o.json {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "queries": cases.len(),
                "k_recall": k_recall,
                "k_gain": k_gain,
                "recall": mean(&recalls),
                "ndcg": mean(&ndcg),
            }))?
        );
    } else {
        println!(
            "\nзапросов: {}  средний recall@{k_recall}: {:.3}  средний nDCG@{k_gain}: {:.3}",
            cases.len(),
            mean(&recalls),
            mean(&ndcg)
        );
    }
    Ok(())
}

/// Поиск через слушателя: веса модели нужны только там, где он работает.
async fn search_via_api(
    url: &str,
    key: &str,
    bank: Option<&str>,
    color: Option<bool>,
    json: bool,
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
    // --json: отдаём ответ сервиса как есть — та же форма, что у HTTP API.
    if json {
        println!("{}", serde_json::to_string(&res)?);
        return Ok(());
    }
    let items = res["items"].as_array().cloned().unwrap_or_default();
    if items.is_empty() {
        println!("ничего не найдено");
        println!("{}", render::meta("подсказка: проверьте --bank и что корпус загружен (mnemo ingest)", render::decide(color)));
        return Ok(());
    }
    println!("запрос: {text}");
    let color_on = render::decide(color);
    for (i, it) in items.iter().enumerate() {
        println!(
            "\n{}",
            render::rule(
                &format!(
                    "[{}] {}/{} · чанк {}",
                    i + 1,
                    res["bank"].as_str().unwrap_or("?"),
                    it["document_key"].as_str().unwrap_or("?"),
                    it["chunk_no"].as_i64().unwrap_or(0)
                ),
                color_on
            )
        );
        println!(
            "{}",
            render::meta(
                &format!(
                    "чанк #{} · {} токенов",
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
    if !o.db_explicit && cred.base_url.is_some() {
        let (url, key) = cred.service()?;
        return search_via_api(url, key, cred.bank.as_deref(), o.color, o.json, &text, limit).await;
    }

    let (tok, enc) = embed::load_pair(&o.model)?;
    let t0 = std::time::Instant::now();
    let qvec = enc.encode(&tok, text.as_str())?;
    let encode_ms = t0.elapsed().as_millis();

    let client = &mut db::connect_migrated(&o.db).await?;
    let t0 = std::time::Instant::now();
    let rows = client
        .query(
            "select rank, document_key, chunk_no, tokens, score::float8 as score, heading_path, snippet, markdown \
             from hybrid_search($1::text, $2::text, $3::text::vector, $4::integer, 60, 50)",
            &[&o.bank.as_deref(), &text, &db::vector_literal(&qvec), &limit],
        )
        .await?;
    let search_ms = t0.elapsed().as_millis();
    if o.json {
        let hits: Vec<LocalHit> = rows
            .iter()
            .map(|r| LocalHit {
                rank: r.get("rank"),
                key: r.get("document_key"),
                chunk_no: r.get("chunk_no"),
                heading: r.get("heading_path"),
                tokens: r.get("tokens"),
                score: r.get("score"),
                snippet: r.get("snippet"),
                markdown: r.get("markdown"),
            })
            .collect();
        println!("{}", serde_json::to_string(&local_search_json(o.bank.as_deref(), &text, &hits))?);
        return Ok(());
    }

    if rows.is_empty() {
        println!("ничего не найдено (encode {encode_ms} ms, поиск {search_ms} ms)");
        println!("{}", render::meta("подсказка: проверьте --bank и что корпус загружен (mnemo ingest)", render::decide(o.color)));
        return Ok(());
    }
    println!("запрос: {text}");
    println!(
        "найдено {} чанков; encode {encode_ms} ms, поиск {search_ms} ms",
        rows.len()
    );
    let color_on = render::decide(o.color);
    for r in rows.iter() {
        let rank: i32 = r.get("rank");
        let key: &str = r.get("document_key");
        let chunk_no: i32 = r.get("chunk_no");
        let bank = o.bank.as_deref().unwrap_or("*");
        println!(
            "\n{}",
            render::rule(&format!("[{rank}] {bank}/{key} · чанк {chunk_no}"), color_on)
        );
        println!(
            "{}",
            render::meta(
                &format!(
                    "чанк #{chunk_no} · {} токенов · score {:.6}",
                    r.get::<_, i32>("tokens"),
                    r.get::<_, f64>("score")
                ),
                color_on
            )
        );
        println!("{}", render::markdown(r.get::<_, &str>("markdown"), color_on));
    }
    Ok(())
}

/// Форма ответа HTTP API (SearchResponse), насколько локальный путь знает поля:
/// без updated_at/generation — локальный поиск их не выбирает. bank=null — все банки.
struct LocalHit<'a> {
    rank: i32,
    key: &'a str,
    chunk_no: i32,
    heading: &'a str,
    tokens: i32,
    score: f64,
    snippet: &'a str,
    markdown: &'a str,
}

fn local_search_json(bank: Option<&str>, query: &str, hits: &[LocalHit]) -> serde_json::Value {
    let items: Vec<serde_json::Value> = hits
        .iter()
        .map(|h| {
            serde_json::json!({
                "rank": h.rank,
                "document_key": h.key,
                "chunk_no": h.chunk_no,
                "heading_path": h.heading,
                "section": if h.heading.is_empty() {
                    format!("чанк {}", h.chunk_no)
                } else {
                    h.heading.replace('\n', " / ")
                },
                "tokens": h.tokens,
                "score": h.score,
                "snippet": h.snippet,
                "markdown": h.markdown,
            })
        })
        .collect();
    let mut keys: Vec<&str> = hits.iter().map(|h| h.key).collect();
    keys.sort_unstable();
    keys.dedup();
    serde_json::json!({
        "bank": bank,
        "query": query,
        "returned_tokens": hits.iter().map(|h| h.tokens).sum::<i32>(),
        "truncated": false,
        "doc_count": keys.len(),
        "items": items,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn unknown_flag_is_usage_error() {
        let err = Opts::parse("search", &args(&["запрос", "--limt", "5"]))
            .err()
            .expect("ожидалась ошибка использования");
        assert!(err.contains("--limt"), "ошибка должна называть флаг: {err}");
        assert!(err.contains("--limit"), "ошибка должна перечислять допустимые: {err}");
    }

    #[test]
    fn flag_needs_value() {
        assert!(Opts::parse("search", &args(&["запрос", "--bank"])).is_err());
    }

    #[test]
    fn number_flag_rejects_garbage() {
        let err = Opts::parse("search", &args(&["запрос", "--limit", "abc"]))
            .err()
            .expect("ожидалась ошибка использования");
        assert!(err.contains("--limit") && err.contains("abc"), "{err}");
    }

    #[test]
    fn valid_flags_parse() {
        let o = Opts::parse(
            "search",
            &args(&["запрос", "--bank", "demo", "--limit", "5", "--json"]),
        )
        .unwrap();
        assert_eq!(o.bank.as_deref(), Some("demo"));
        assert_eq!(o.limit, Some(5));
        assert!(o.json);
        assert_eq!(o.positional, vec!["запрос".to_string()]);
    }

    #[test]
    fn foreign_flag_rejected_per_command() {
        // --corpus понимает ingest, но не search.
        assert!(Opts::parse("search", &args(&["запрос", "--corpus", "docs"])).is_err());
        assert!(Opts::parse("ingest", &args(&["--corpus", "docs"])).is_ok());
    }

    #[test]
    fn local_json_mirrors_api_shape() {
        let hits = vec![
            LocalHit {
                rank: 1,
                key: "hr/leave.md",
                chunk_no: 1,
                heading: "",
                tokens: 99,
                score: 0.03,
                snippet: "s",
                markdown: "# Отпуск",
            },
            LocalHit {
                rank: 2,
                key: "hr/leave.md",
                chunk_no: 2,
                heading: "# A\n## B",
                tokens: 50,
                score: 0.02,
                snippet: "s",
                markdown: "...",
            },
        ];
        let v = local_search_json(Some("hr"), "отпуск", &hits);
        assert_eq!(v["bank"], "hr");
        assert_eq!(v["doc_count"], 1);
        assert_eq!(v["returned_tokens"], 149);
        assert_eq!(v["truncated"], false);
        assert_eq!(v["items"][0]["section"], "чанк 1");
        assert_eq!(v["items"][1]["section"], "# A / ## B");
        assert_eq!(v["items"][0]["markdown"], "# Отпуск");
    }
}
