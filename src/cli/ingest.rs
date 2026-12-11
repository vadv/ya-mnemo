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
