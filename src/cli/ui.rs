//! Локальный клиент одного банка. Браузер не получает сервисный ключ или произвольный URL.
use crate::{cli, Opts};
use anyhow::Context;
use axum::{
    extract::{DefaultBodyLimit, Request, State},
    http::{header, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use pulldown_cmark::{html, Event, Options, Parser, Tag, TagEnd};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use uuid::Uuid;

struct Ui {
    host: String,
    ticket: String,
    used: AtomicBool,
    session: String,
    bank_url: String,
    key: String,
    client: ureq::Agent,
}

fn credentials(o: &Opts) -> anyhow::Result<cli::Credentials> {
    // Не смешиваем ключ из домашнего каталога с адресом из чужого репозитория.
    let explicit = o.url.is_some()
        || o.key.is_some()
        || std::env::var_os("MNEMO_BASE_URL").is_some()
        || std::env::var_os("MNEMO_API_KEY").is_some();
    if !explicit {
        if let Some(root) = cli::install::find_root(&std::env::current_dir()?) {
            let path = root.join(".pi/mnemo.json");
            if path.try_exists()? {
                let mut c: cli::Credentials = serde_json::from_slice(&std::fs::read(&path)?)
                    .with_context(|| format!("не удалось разобрать {}", path.display()))?;
                c.bank = o
                    .bank
                    .clone()
                    .or_else(|| std::env::var("MNEMO_BANK").ok())
                    .or(c.bank);
                return Ok(c);
            }
        }
    }
    Ok(cli::resolve(o.url.clone(), o.key.clone(), o.bank.clone()))
}

pub async fn cmd(o: &Opts) -> anyhow::Result<()> {
    let creds = credentials(o)?;
    let (url, key) = creds.service()?;
    let bank = creds
        .bank
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .context("не задан банк: укажите --bank или настройте .pi/mnemo.json")?;
    anyhow::ensure!(
        !matches!(bank, "." | "..") && !key.trim().is_empty(),
        "проверьте банк и ключ"
    );
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", o.port))
        .await
        .context("не удалось открыть локальный порт для mnemo ui")?;
    let ui = Arc::new(Ui::new(
        listener.local_addr()?.to_string(),
        cli::bank_url(url, bank),
        key,
    ));
    let link = format!("http://{}/#{}", ui.host, ui.ticket);
    println!("Одноразовая ссылка: {link}");
    eprintln!("Только чтение. Не передавайте ссылку. Остановить: Ctrl+C.");
    if !o.no_open {
        let open = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        std::thread::spawn(move || {
            if !std::process::Command::new(open)
                .arg(link)
                .status()
                .is_ok_and(|s| s.success())
            {
                eprintln!("Откройте ссылку из терминала в браузере.");
            }
        });
    }
    axum::serve(listener, router(ui)).await?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase", deny_unknown_fields)]
enum Action {
    Stats {},
    Documents {
        status: Option<String>,
        since: Option<String>,
        before: Option<String>,
    },
    Document {
        key: String,
    },
    Outline {
        key: String,
    },
    Search {
        query: String,
        path_prefix: Option<String>,
        since: Option<String>,
        limit: Option<u16>,
        max_tokens: Option<u16>,
    },
}

impl Ui {
    fn new(host: String, bank_url: String, key: &str) -> Self {
        Self {
            host,
            bank_url,
            key: key.into(),
            ticket: Uuid::new_v4().to_string(),
            session: Uuid::new_v4().to_string(),
            used: AtomicBool::new(false),
            client: ureq::Agent::config_builder()
                .http_status_as_error(false)
                .max_redirects(0)
                .timeout_global(Some(Duration::from_secs(45)))
                .build()
                .new_agent(),
        }
    }

    fn request(&self, action: Action) -> Result<Json<Value>, StatusCode> {
        let auth = format!("Bearer {}", self.key);
        let base = &self.bank_url;
        let doc = matches!(action, Action::Document { .. });
        let search = matches!(action, Action::Search { .. });
        let get = |url: String| self.client.get(&url).header("authorization", &auth).call();
        let mut response = match action {
            Action::Stats {} => get(format!("{base}/stats")),
            Action::Documents { status, since, before } => {
                let mut url = format!("{base}/documents?limit=1000");
                for (field, value) in [("status", status), ("since", since), ("before", before)] {
                    if let Some(value) = value {
                        url.push_str(&format!("&{field}={}", cli::esc_path(&value)));
                    }
                }
                get(url)
            }
            Action::Document { key } | Action::Outline { key } => {
                if key.len() > crate::api::MAX_KEY_BYTES || key.split('/').any(|p| matches!(p, "" | "." | "..")) {
                    return Err(StatusCode::BAD_REQUEST);
                }
                let route = if doc { "documents" } else { "outline" };
                get(format!("{base}/{route}/{}", cli::esc_path(&key)))
            }
            Action::Search { query, path_prefix, since, limit, max_tokens } => {
                let body = json!({"query":query, "path_prefix":path_prefix, "since":since,
                    "limit":limit.unwrap_or(20).clamp(1,50), "max_tokens":max_tokens.unwrap_or(20000).clamp(1,20000)});
                self.client.post(format!("{base}/search")).header("authorization", auth).send_json(body)
            }
        }.map_err(|_| StatusCode::BAD_GATEWAY)?;
        let status = response.status();
        if !status.is_success() {
            return Err(if status.is_redirection() {
                StatusCode::BAD_GATEWAY
            } else {
                status
            });
        }
        let mut data: Value = response
            .body_mut()
            .read_json()
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        if doc {
            let text = data["markdown"].as_str().ok_or(StatusCode::BAD_GATEWAY)?;
            data["html"] = markdown(text).into();
        }
        if search {
            let hits = data["items"]
                .as_array_mut()
                .ok_or(StatusCode::BAD_GATEWAY)?;
            for hit in hits {
                let text = hit["markdown"].as_str().ok_or(StatusCode::BAD_GATEWAY)?;
                let heading = hit["heading_path"].as_str().unwrap_or("");
                hit["html"] = passage_html(text, heading).into();
            }
        }
        Ok(Json(data))
    }
}

// Чанкер добавляет путь заголовков перед текстом. UI показывает его отдельно.
fn passage_html(text: &str, heading: &str) -> String {
    let body = text
        .strip_prefix(heading)
        .and_then(|s| s.strip_prefix("\n\n"))
        .unwrap_or(text);
    markdown(body)
}

// Сырой HTML становится текстом. Ссылки и изображения оставляют подпись, но не URL.
fn markdown(text: &str) -> String {
    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH;
    let events = Parser::new_ext(text, options).filter_map(|event| match event {
        Event::Html(s) | Event::InlineHtml(s) => Some(Event::Text(s)),
        Event::Start(Tag::Link { .. } | Tag::Image { .. })
        | Event::End(TagEnd::Link | TagEnd::Image) => None,
        other => Some(other),
    });
    let mut out = String::new();
    html::push_html(&mut out, events);
    out
}

async fn guard(State(ui): State<Arc<Ui>>, req: Request, next: Next) -> Response {
    let headers = req.headers();
    if headers.get(header::HOST).and_then(|v| v.to_str().ok()) != Some(&ui.host) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if req.method() == axum::http::Method::POST {
        let token = headers.get("x-mnemo-session").and_then(|v| v.to_str().ok());
        let login = req.uri().path() == "/session";
        let expected = if login { &ui.ticket } else { &ui.session };
        if headers.get(header::ORIGIN).and_then(|v| v.to_str().ok())
            != Some(&format!("http://{}", ui.host))
            || token != Some(expected)
            || (login && ui.used.swap(true, Ordering::AcqRel))
        {
            return StatusCode::FORBIDDEN.into_response();
        }
    }
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(
        "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' data:; base-uri 'none'; frame-ancestors 'none'; form-action 'none'"
    ));
    res
}

async fn api(
    State(ui): State<Arc<Ui>>,
    Json(action): Json<Action>,
) -> Result<Json<Value>, StatusCode> {
    tokio::task::spawn_blocking(move || ui.request(action))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
}

fn router(ui: Arc<Ui>) -> Router {
    Router::new()
        .route("/", get(|| async { Html(include_str!("ui/index.html")) }))
        .route(
            "/ui.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css")],
                    include_str!("ui/ui.css"),
                )
            }),
        )
        .route(
            "/ui.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    include_str!("ui/ui.js"),
                )
            }),
        )
        .route(
            "/session",
            post(|State(ui): State<Arc<Ui>>| async move { Json(json!({"session":ui.session})) }),
        )
        .route("/api", post(api))
        .layer(DefaultBodyLimit::max(96 * 1024))
        .layer(middleware::from_fn_with_state(ui.clone(), guard))
        .with_state(ui)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use tower::ServiceExt;

    #[test]
    fn local_flags_are_strict() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let opts =
            Opts::parse("ui", &args(&["-b", "wiki", "--port", "9999", "--no-open"])).unwrap();
        assert!(opts.no_open);
        assert_eq!(opts.port, 9999);
        assert_eq!(opts.bank.as_deref(), Some("wiki"));
        for invalid in [
            &["--port", "65536"],
            &["--port", "-1"],
            &["--host", "0.0.0.0"],
        ] {
            assert!(Opts::parse("ui", &args(invalid)).is_err());
        }
        assert!(Opts::parse("search", &args(&["--no-open"])).is_err());
    }

    #[test]
    fn passage_omits_only_the_generated_breadcrumb() {
        let text = "A > B\n\n    code\n\n## C";
        assert_eq!(passage_html(text, "A > B"), markdown("    code\n\n## C"));
        assert_eq!(passage_html(text, "A"), markdown(text));
    }

    #[test]
    fn markdown_is_inert() {
        let out = markdown("# Test\n\n<script>alert(1)</script>\n\n[click](javascript:alert) ![alt](https://invalid) <img src=x onerror=alert(1)>");
        assert!(out.contains("<h1>Test</h1>") && out.contains("click") && out.contains("alt"));
        for markup in ["<script", "<img", "href=", "src=\""] {
            assert!(!out.contains(markup), "{out}");
        }
    }

    #[tokio::test]
    async fn session_is_loopback_and_single_use() {
        let ui = Arc::new(Ui::new(
            "127.0.0.1:1234".into(),
            "http://invalid".into(),
            "private-api-key",
        ));
        let app = router(ui.clone());
        let origin = format!("http://{}", ui.host);
        let call = |path: &str, host: &str, source: &str, token: &str, body: &'static str| {
            let req = Request::post(path)
                .header("host", host)
                .header("origin", source)
                .header("x-mnemo-session", token)
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap();
            app.clone().oneshot(req)
        };
        for (host, src, token) in [
            ("example.org", &origin[..], &ui.ticket[..]),
            (&ui.host, "http://elsewhere", &ui.ticket),
            (&ui.host, &origin, "wrong"),
        ] {
            assert_eq!(
                call("/session", host, src, token, "")
                    .await
                    .unwrap()
                    .status(),
                403
            );
        }
        let login = || call("/session", &ui.host, &origin, &ui.ticket, "");
        let res = login().await.unwrap();
        assert_eq!(res.status(), 200);
        let bytes = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({"session":ui.session})
        );
        assert_eq!(login().await.unwrap().status(), 403);
        assert_eq!(
            call("/api", &ui.host, &origin, &ui.ticket, r#"{"op":"stats"}"#)
                .await
                .unwrap()
                .status(),
            403
        );
        for body in [
            r#"{"op":"delete"}"#,
            r#"{"op":"stats","bank":"other"}"#,
            r#"{"op":"outline","key":"a","bank":"other"}"#,
            r#"{"op":"search","query":"a","url":"https://other"}"#,
        ] {
            assert_eq!(
                call("/api", &ui.host, &origin, &ui.session, body)
                    .await
                    .unwrap()
                    .status(),
                422
            );
        }
        assert_eq!(
            call(
                "/api",
                &ui.host,
                &origin,
                &ui.session,
                r#"{"op":"document","key":"../stats"}"#
            )
            .await
            .unwrap()
            .status(),
            400
        );
    }
}
