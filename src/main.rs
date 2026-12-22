mod acceptance;
mod api;
mod auth;
mod chunk;
mod cli;
mod config;
mod db;
mod embed;
mod error;
#[cfg(test)]
mod eval;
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

use std::path::PathBuf;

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
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (cmd, rest) = args
        .split_first()
        .map(|(c, r)| (c.as_str(), r.to_vec()))
        .unwrap_or(("help", vec![]));

    obs::init(cmd == "serve");
    // Справка и версия есть у любой команды и разбираются до строгих флагов.
    if cmd == "--version" || cmd == "-V" || rest.iter().any(|a| a == "--version" || a == "-V") {
        println!("mnemo {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if cmd == "--help" || cmd == "-h" || rest.iter().any(|a| a == "--help" || a == "-h") {
        cli::help::help(cmd);
        return;
    }
    if cmd == "help" {
        cli::help::help(rest.first().map(String::as_str).unwrap_or(""));
        return;
    }

    let o = match Opts::parse(cmd, &rest) {
        Ok(o) => o,
        Err(msg) => {
            let color = render::decide(None);
            eprintln!("{}", render::err(&msg, color));
            eprintln!("{}", render::meta(&format!("mnemo {cmd} --help"), color));
            std::process::exit(2);
        }
    };

    let result = match cmd {
        "serve" => serve_cmd(&o).await,
        "bench" => cli::diag::bench(&o),
        "check" => cli::diag::check(&o),
        "ingest" => cli::ingest::cmd(&o).await,
        "search" => cli::search::cmd(&o).await,
        "ui" => cli::ui::cmd(&o).await,
        "bank" => cli::bank::cmd(&o).await,
        "key" => cli::key::cmd(&o).await,
        "install-ext" => cli::install::cmd(&o).await,
        _ => {
            let color = render::decide(None);
            eprintln!(
                "{}",
                render::err(&format!("неизвестная команда: {cmd}"), color)
            );
            eprintln!("{}", render::meta("mnemo --help", color));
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
    bank: Option<String>,
    limit: Option<usize>,
    corpus: Option<PathBuf>,
    config: Option<PathBuf>,
    /// Адрес сервиса: если задан, CLI работает по сети и не грузит модель.
    url: Option<String>,
    key: Option<String>,
    port: u16,
    no_open: bool,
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
        // Подкоманда — первое слово после группы: опечатка в ней видна сразу.
        let sub = args
            .first()
            .map(String::as_str)
            .filter(|a| !a.starts_with('-'))
            .unwrap_or("");
        let subs = subcommands(cmd);
        if !subs.is_empty() && !sub.is_empty() && !subs.contains(&sub) {
            return Err(format!(
                "неизвестная подкоманда {cmd} {sub}; допустимы: {}",
                subs.join(", ")
            ));
        }
        let mut o = Self {
            model: PathBuf::from(DEFAULT_MODEL),
            db: std::env::var("MNEMO_DATABASE_URL").unwrap_or_else(|_| DEFAULT_DB.to_string()),
            db_explicit: std::env::var("MNEMO_DATABASE_URL").is_ok(),
            color: None,
            bank: None,
            limit: None,
            corpus: None,
            config: None,
            url: None,
            key: None,
            scope: None,
            label: None,
            json: false,
            port: 0,
            no_open: false,
            positional: vec![],
        };
        let allowed = allowed_flags(cmd, sub);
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
                let name = if sub.is_empty() {
                    cmd.to_string()
                } else {
                    format!("{cmd} {sub}")
                };
                return Err(format!(
                    "неизвестный флаг {a} для {name}; допустимы: {}",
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
                "--bank" | "-b" => o.bank = Some(value()?),
                "--limit" => o.limit = Some(num(a, &value()?)?),
                "--corpus" => o.corpus = Some(PathBuf::from(value()?)),
                "--scope" => o.scope = Some(value()?),
                "--label" => o.label = Some(value()?),
                "--config" | "-c" => o.config = Some(PathBuf::from(value()?)),
                "--url" => o.url = Some(value()?),
                "--key" => o.key = Some(value()?),
                "--port" => o.port = value()?.parse().map_err(|_| "--port ожидает 0–65535")?,
                "--no-open" => o.no_open = true,
                _ if cmd == "ui" => return Err(format!("лишний аргумент ui: {a}")),
                "--json" => o.json = true,
                _ if a.is_empty() => {
                    // пустой позиционный — ошибка использования, а не «банк с пустым именем»
                    return Err(format!("пустой аргумент команды {cmd}"));
                }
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

/// Подкоманды групп. Пусто — команда без подкоманд.
fn subcommands(cmd: &str) -> &'static [&'static str] {
    match cmd {
        "bank" => &["list", "create", "delete"],
        "key" => &["list", "create", "revoke"],
        _ => &[],
    }
}

/// Флаги, которые понимает команда (и её подкоманда). Всё прочее — ошибка использования.
fn allowed_flags(cmd: &str, sub: &str) -> &'static [&'static str] {
    match (cmd, sub) {
        ("serve", _) => &["--config", "-c"],
        ("ingest", _) => &[
            "--corpus", "--bank", "-b", "--limit", "--url", "--key", "--json",
        ],
        ("search", _) => &["--bank", "-b", "--limit", "--url", "--key", "--json"],
        ("ui", _) => &["--bank", "-b", "--url", "--key", "--port", "--no-open"],
        // --json обещан только спискам.
        ("bank", "list") | ("key", "list") => &["--url", "--key", "--json"],
        ("key", "create") => &[
            "--scope", "--bank", "-b", "--label", "--url", "--key", "--db",
        ],
        ("bank", _) | ("key", _) => &["--url", "--key"],
        ("install-ext", _) => &["--bank", "-b", "--url", "--key"],
        ("check" | "bench", _) => &["--model", "--json"],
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
        Some("сервис запущен? mnemo serve --config FILE; проверьте --url")
    } else if text.contains("forbidden") {
        Some("операция требует админского ключа (scope=admin)")
    } else if text.contains("bank_not_found") {
        Some("банк создаётся админским ключом: mnemo bank create <имя>")
    } else if text.contains("safetensors") || text.contains("tokenizer") || text.contains("model") {
        Some("веса модели нужны только check и bench; search и ingest ходят через сервис")
    } else {
        None
    }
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
        assert!(
            err.contains("--limit"),
            "ошибка должна перечислять допустимые: {err}"
        );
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
    fn local_paths_are_gone() {
        // search/ingest ходят только через API: флаги локального пути — ошибка.
        assert!(Opts::parse("search", &args(&["запрос", "--db", "postgres://x"])).is_err());
        assert!(Opts::parse("search", &args(&["запрос", "--model", "m"])).is_err());
        assert!(Opts::parse("ingest", &args(&["--corpus", "d", "--min", "400"])).is_err());
        // --json обещан справкой check/bench — парсер обязан его принимать.
        assert!(Opts::parse("check", &args(&["--json"])).is_ok());
        assert!(Opts::parse("bench", &args(&["--json"])).is_ok());
    }

    #[test]
    fn subcommands_own_their_flags() {
        assert!(Opts::parse("bank", &args(&["list", "--json"])).is_ok());
        // --json обещан только спискам.
        assert!(Opts::parse("bank", &args(&["create", "docs", "--json"])).is_err());
        assert!(Opts::parse("key", &args(&["create", "--db", "postgres://x"])).is_ok());
        // Подкоманда — первое слово: флаг перед ней не делает её подкомандой.
        assert!(Opts::parse("key", &args(&["--json", "list"])).is_err());
        let err = Opts::parse("bank", &args(&["ls"]))
            .err()
            .expect("опечатка в подкоманде — ошибка использования");
        assert!(
            err.contains("list"),
            "ошибка должна перечислять подкоманды: {err}"
        );
    }
}
