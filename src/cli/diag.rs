//! Диагностика модели: check — инварианты, bench — латентность.

use crate::{embed, render, Opts};
use std::time::Instant;

pub fn bench(o: &Opts) -> anyhow::Result<()> {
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
            "{:<12} {:>8} {:>10} {:>12}",
            "случай", "tokens", "p50 (ms)", "tok/s"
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
            println!("{name:<12} {tokens:>8} {p50:>10.1} {tps:>12.1}");
        }
    }
    if o.json {
        println!(
            "{}",
            serde_json::to_string(
                &serde_json::json!({ "load_ms": load.as_millis(), "cases": results })
            )?
        );
    }
    Ok(())
}

fn repeated(s: &str, n: usize) -> String {
    s.repeat(n)
}

/// Без внешнего эталона проверяем только то, что ломается демонстративно:
/// норму, детерминизм, инвариантность к паддингу и cross-lingual связность.
pub fn check(o: &Opts) -> anyhow::Result<()> {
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
            repeated("Длинный текст-наполнитель для создания паддинга. ", 40),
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
        println!("  {:<42} cos", "пара");
        for (name, c) in pairs {
            println!("  {name:<42} {c:+.4}");
        }
        if ok {
            println!("{}", render::ok("инварианты пройдены", color));
        } else {
            for f in &failed {
                println!("{}", render::err(&format!("не пройдено: {f}"), color));
            }
        }
    }
    if !ok {
        std::process::exit(3);
    }
    Ok(())
}

fn count_fn(t: &tokenizers::Tokenizer) -> impl Fn(&str) -> usize + '_ {
    move |s: &str| t.encode(s, false).map(|e| e.get_ids().len()).unwrap_or(0)
}
