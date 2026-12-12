//! Загрузка корпуса: файлы уходят в сервис, чанкуют и кодируют их там.

use crate::{cli, render, Opts};
use std::path::{Path, PathBuf};

/// Загрузка корпуса через API: файлы уходят как есть, чанкуют и кодируют их
/// на стороне сервиса.
pub async fn cmd(o: &Opts) -> anyhow::Result<()> {
    let cred = cli::resolve(o.url.clone(), o.key.clone(), o.bank.clone());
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
        let bank = bank_for(cred.bank.as_deref(), &rel)?;
        // Выжимку для пакетной загрузки некем написать, кроме как из самого файла:
        // заголовок плюс первый абзац. Агентская `summary` всегда точнее, но корпус
        // грузят пачкой, и молча отказать каждому файлу нельзя.
        let body = serde_json::json!({ "summary": derive_summary(&src), "text": src });
        match cli::call(
            "PUT",
            &cli::doc_url(base, &bank, &rel),
            key,
            Some(("application/json", body.to_string())),
        ) {
            Ok(res) => {
                if res["unchanged"].as_bool() == Some(true) {
                    skipped += 1;
                    progress("не менялся");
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

/// Выжимка для пакетной загрузки: заголовок и первый абзац, обрезанные до
/// `SUMMARY_CAP` символов. Это запасной вариант для корпуса в файлах; когда
/// документ пишет агент, он пишет выжимку сам.
const SUMMARY_CAP: usize = 300;

fn derive_summary(md: &str) -> String {
    let mut head = String::new();
    let mut body = String::new();
    for line in md.lines() {
        let l = line.trim();
        if l.is_empty() {
            continue;
        }
        if l.starts_with('#') {
            if head.is_empty() {
                head = l.trim_start_matches('#').trim().to_string();
            }
            continue;
        }
        // Реквизиты вида `Status: ready` и списки в выжимку не идут: из них
        // поисковая подсказка не получается.
        if l.starts_with('-') || is_meta(l) {
            continue;
        }
        body = l.to_string();
        break;
    }
    let mut out = if head.is_empty() {
        body.clone()
    } else {
        head.clone()
    };
    if !body.is_empty() && body != out {
        out.push_str(": ");
        out.push_str(&body);
    }
    out.chars().take(SUMMARY_CAP).collect()
}

/// Реквизит документа: «ключ: значение», где ключ — одно слово.
fn is_meta(l: &str) -> bool {
    l.split_once(':')
        .is_some_and(|(k, _)| !k.is_empty() && !k.contains(' '))
}

/// Банк для файла: явный (`--bank`/конфиг) — на все файлы; иначе первый сегмент
/// пути. Файл в корне корпуса банка не имеет — это ошибка, а не молчаливый банк
/// `_root`, которого никто не создаёт.
fn bank_for(explicit: Option<&str>, rel: &str) -> anyhow::Result<String> {
    match explicit {
        Some(b) => Ok(b.to_string()),
        None if rel.contains('/') => Ok(rel.split('/').next().unwrap_or_default().to_string()),
        None => anyhow::bail!("{rel} лежит в корне корпуса: укажите --bank B"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bank_for_file() {
        // Явный банк действует на все файлы, включая корень корпуса.
        assert_eq!(bank_for(Some("docs"), "a/b.md").unwrap(), "docs");
        assert_eq!(bank_for(Some("docs"), "root.md").unwrap(), "docs");
        // Без банка — первый сегмент пути; корень корпуса банка не имеет.
        assert_eq!(bank_for(None, "docs/a/b.md").unwrap(), "docs");
        assert!(bank_for(None, "root.md").is_err());
    }

    /// Выжимка для загрузки: заголовок плюс первый абзац, без разметки.
    #[test]
    fn derive_summary_takes_heading_and_first_paragraph() {
        let md = "# Настройка ADPG Control\n\nStatus: ready\n\nКластер восстановили из\nбэкапа.\n";
        assert_eq!(
            derive_summary(md),
            "Настройка ADPG Control: Кластер восстановили из"
        );
        assert_eq!(
            derive_summary("просто текст без заголовка\n"),
            "просто текст без заголовка"
        );
        assert_eq!(derive_summary("").len(), 0);
    }
}
