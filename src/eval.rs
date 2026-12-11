//! Замер качества поиска на размеченных пробах: Recall@5/20, nDCG@10, латентность.
//!
//! Проба — строка `запрос<TAB>ключ1,ключ2` в `eval/probes.tsv`; `#` — комментарий.
//! Разметка ручная: ожидаемые документы выбирает человек, а не текущий вывод
//! модели — иначе замер закрепляет то, что модель уже выдаёт.
//!
//! Тест игнорируется по умолчанию и требует живой сервис:
//!
//! ```text
//! MNEMO_EVAL_URL=http://host:8090 MNEMO_EVAL_KEY=… MNEMO_EVAL_BANK=arenadata \
//!   cargo test -- --ignored eval --nocapture
//! ```

#[cfg(test)]
mod tests {
    use std::time::Instant;

    /// Глубина выдачи для замера: больше, чем нужно агенту, чтобы видеть, где
    /// нужный документ оказывается на самом деле.
    const K: usize = 20;

    fn env(name: &str) -> String {
        std::env::var(name).unwrap_or_else(|_| panic!("{name} не задан"))
    }

    fn probes() -> Vec<(String, Vec<String>)> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("eval/probes.tsv");
        let body = std::fs::read_to_string(&path).expect("eval/probes.tsv");
        body.lines()
            .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
            .map(|l| {
                let (q, docs) = l.split_once('\t').expect("проба: запрос<TAB>документы");
                (
                    q.to_string(),
                    docs.split(',').map(|d| d.trim().to_string()).collect(),
                )
            })
            .collect()
    }

    /// Документы выдачи по порядку и время ответа. Бюджет токенов — максимум:
    /// замеряем ранжирование, а не обрезку.
    fn search(url: &str, key: &str, bank: &str, query: &str) -> (Vec<String>, u128) {
        let body =
            serde_json::json!({ "query": query, "limit": K, "max_tokens": 20000 }).to_string();
        let t = Instant::now();
        let res = ureq::post(format!("{url}/v1/banks/{bank}/search"))
            .header("authorization", format!("Bearer {key}"))
            .header("content-type", "application/json")
            .send(body)
            .expect("поиск");
        let ms = t.elapsed().as_millis();
        let v: serde_json::Value = res.into_body().read_json().expect("json");
        let docs = v["items"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|i| i["document_key"].as_str().unwrap_or_default().to_string())
                    .collect()
            })
            .unwrap_or_default();
        (docs, ms)
    }

    /// Доля ожидаемых документов, попавших в первые k чанков.
    fn recall(docs: &[String], expected: &[String], k: usize) -> f64 {
        let found = docs.iter().take(k).filter(|d| expected.contains(d)).count();
        found as f64 / expected.len() as f64
    }

    /// nDCG@k с бинарной релевантностью по документам.
    fn ndcg(docs: &[String], expected: &[String], k: usize) -> f64 {
        let gain = |i: usize| 1.0 / ((i + 2) as f64).log2();
        let dcg: f64 = docs
            .iter()
            .take(k)
            .enumerate()
            .filter(|(_, d)| expected.contains(d))
            .map(|(i, _)| gain(i))
            // fold с нуля: пустой sum даёт -0.0 и печатается как «-0.00».
            .fold(0.0, |a, b| a + b);
        let idcg: f64 = (0..expected.len().min(k)).map(gain).sum();
        if idcg == 0.0 {
            0.0
        } else {
            dcg / idcg
        }
    }

    #[test]
    #[ignore = "нужен живой сервис: MNEMO_EVAL_URL, MNEMO_EVAL_KEY, MNEMO_EVAL_BANK"]
    fn eval() {
        let url = env("MNEMO_EVAL_URL");
        let url = url.trim_end_matches('/');
        let (key, bank) = (env("MNEMO_EVAL_KEY"), env("MNEMO_EVAL_BANK"));
        let probes = probes();
        assert!(!probes.is_empty(), "в eval/probes.tsv нет проб");
        println!(
            "{:<40} {:>6} {:>6} {:>8} {:>6}",
            "запрос", "R@5", "R@20", "nDCG@10", "ms"
        );
        let (mut r5, mut r20, mut nd, mut ms) = (0.0, 0.0, 0.0, 0u128);
        for (q, expected) in &probes {
            let (docs, t) = search(url, &key, &bank, q);
            let (a, b, c) = (
                recall(&docs, expected, 5),
                recall(&docs, expected, 20),
                ndcg(&docs, expected, 10),
            );
            let short: String = q.chars().take(40).collect();
            println!("{short:<40} {a:>6.2} {b:>6.2} {c:>8.2} {t:>6}");
            r5 += a;
            r20 += b;
            nd += c;
            ms += t;
        }
        let n = probes.len() as f64;
        println!(
            "{:<40} {:>6.2} {:>6.2} {:>8.2} {:>6}",
            "среднее",
            r5 / n,
            r20 / n,
            nd / n,
            ms / probes.len() as u128
        );
    }
}
