use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag};

pub struct Chunk {
    ///Breadcrumb заголовков: "A > B > C". Повторяется в каждом чанке.
    pub heading_path: String,
    /// Исходный markdown-слайс (без изменений) + breadcrumb сверху.
    pub markdown: String,
    ///Тот же текст без разметки — для FTS.
    pub plain: String,
    pub tokens: usize,
}

struct Unit {
    start: usize,
    end: usize,
    plain: String,
    /// Some(level) — это заголовочный юнит.
    level: Option<usize>,
}

/// Разбивает markdown на чанки: границы — заголовки и блочные юниты, code blocks
/// и списки не разрезаются, размер меряется переданным счётчиком токенов.
///
/// Overlap намеренно отсутствует.
pub fn chunk_markdown(
    src: &str,
    count: &dyn Fn(&str) -> usize,
    // Границы кусков одной строки, каждый не длиннее budget токенов; нужна только
    // для единственной oversized-строки (§12 architecture.md).
    spans: &dyn Fn(&str, usize) -> Vec<std::ops::Range<usize>>,
    min_tokens: usize,
    max_tokens: usize,
) -> Vec<Chunk> {
    let units = units(src);
    let mut out: Vec<Chunk> = Vec::new();
    let mut path: Vec<String> = Vec::new();
    let mut buf: Vec<&str> = Vec::new();
    let mut buf_plain: Vec<String> = Vec::new();
    let mut tokens = 0usize;
    let mut breadcrumb = String::new();
    // Breadcrumb того заголовка, с которого начался текущий чанк.
    let mut start_crumb = String::new();
    let mut start_crumb_tokens = 0usize;
    let mut chunk_start_level: Option<usize> = None;
    let flush = |out: &mut Vec<Chunk>,
                 buf: &mut Vec<&str>,
                 buf_plain: &mut Vec<String>,
                 tokens: &mut usize,
                 start_crumb: &mut String,
                 start_crumb_tokens: &mut usize| {
        if buf.is_empty() {
            return;
        }
        let markdown = format!("{}\n\n{}", *start_crumb, buf.join("\n\n"));
        let plain = format!("{}\n{}", *start_crumb, buf_plain.join("\n"));
        out.push(Chunk {
            heading_path: start_crumb.clone(),
            markdown,
            plain,
            tokens: *tokens + *start_crumb_tokens,
        });
        buf.clear();
        buf_plain.clear();
        *tokens = 0;
    };

    for u in &units {
        let text = &src[u.start..u.end];
        if let Some(level) = u.level {
            // Граница секции: закрываем накопленное, только если оно уже набрало минимум.
            // Иначе короткие секции склеиваются, и чанки попадают в диапазон min..max.
            if tokens + start_crumb_tokens >= min_tokens {
                flush(
                    &mut out,
                    &mut buf,
                    &mut buf_plain,
                    &mut tokens,
                    &mut start_crumb,
                    &mut start_crumb_tokens,
                );
            }
            let l = level.saturating_sub(1).min(path.len());
            path.truncate(l);
            while path.len() < level {
                path.push(String::new());
            }
            path[level - 1] = u.plain.trim().to_string();
            path.retain(|s| !s.is_empty());
            breadcrumb = path.join(" > ");
            if buf.is_empty() {
                chunk_start_level = Some(level);
            }
        }
        if buf.is_empty() {
            // Заголовок, с которого начинается чанк, уже есть в теле — в breadcrumb
            // кладём только родительские уровни, иначе текст дублируется и раздувает
            // term frequency в FTS. Для h1 breadcrumb получается пустым.
            start_crumb = match chunk_start_level {
                Some(level) => path[..level - 1].join(" > "),
                _ => breadcrumb.clone(),
            };
            start_crumb_tokens = count(&start_crumb);
            chunk_start_level = None;
        }
        let t = count(text) + start_crumb_tokens;
        if t > max_tokens {
            // Юнит не укладывается в hard limit даже целиком. Резем детерминированно:
            // накопленное закрываем, каждый кусок становится отдельным чанком.
            flush(
                &mut out,
                &mut buf,
                &mut buf_plain,
                &mut tokens,
                &mut start_crumb,
                &mut start_crumb_tokens,
            );
            for piece in split_oversized(text, &start_crumb, count, spans, max_tokens) {
                out.push(piece);
            }
            continue;
        }
        // Hard limit не обсуждается: `min_tokens` может отсрочить закрытие чанка,
        // только пока мы в бюджете. С условием `>= min_tokens` здесь «молодой»
        // буфер не закрывался и раздувался за лимит (на корпусе — до 1114 токенов
        // при лимите 800).
        if !buf.is_empty() && tokens + t > max_tokens {
            flush(
                &mut out,
                &mut buf,
                &mut buf_plain,
                &mut tokens,
                &mut start_crumb,
                &mut start_crumb_tokens,
            );
        }
        buf.push(text);
        buf_plain.push(u.plain.trim().to_string());
        tokens += count(text);
    }
    flush(
        &mut out,
        &mut buf,
        &mut buf_plain,
        &mut tokens,
        &mut start_crumb,
        &mut start_crumb_tokens,
    );
    out
}

/// Блочные юниты исходника: (диапазон байтов, plain text, уровень заголовка).
///
/// pulldown-cmark 0.13 отдаёт диапазон исходника через `into_offset_iter`, поэтому
/// markdown сохраняется дословно, а парсер используется только как источник структуры.
fn units(src: &str) -> Vec<Unit> {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_GFM | Options::ENABLE_HEADING_ATTRIBUTES);

    let mut result: Vec<Unit> = Vec::new();
    let mut depth = 0usize;
    let mut start: Option<usize> = None;
    let mut plain = String::new();
    let mut level: Option<usize> = Option::None;

    for (event, range) in Parser::new_ext(src, options).into_offset_iter() {
        match event {
            Event::Start(tag) => {
                if depth == 0 {
                    start = Some(range.start);
                    plain.clear();
                    level = match tag {
                        Tag::Heading { level, .. } => Some(heading_level(level)),
                        _ => Option::None,
                    };
                }
                depth += 1;
            }
            Event::End(_) => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    if let Some(s) = start.take() {
                        let end = range.end.max(s);
                        let text = &src[s..end];
                        if !text.trim().is_empty() {
                            result.push(Unit {
                                start: s,
                                end,
                                plain: plain.clone(),
                                level: level.take(),
                            });
                        }
                    }
                    plain.clear();
                }
            }
            Event::Text(t) | Event::Code(t) | Event::InlineMath(t) | Event::DisplayMath(t) => {
                plain.push_str(&t);
                plain.push(' ');
            }
            Event::SoftBreak | Event::HardBreak => plain.push(' '),
            // Горизонтальная линия становится отдельным юнитом только на
            // верхнем уровне вложенности (внутри списка она — текст).
            Event::Rule if depth == 0 => result.push(Unit {
                start: range.start,
                end: range.end,
                plain: String::new(),
                level: Option::None,
            }),
            _ => {}
        }
    }
    // Хвост без закрывающего End (бывает у HTML-блоков в конце файла).
    if let Some(s) = start {
        let text = &src[s..];
        if !text.trim().is_empty() {
            result.push(Unit {
                start: s,
                end: src.len(),
                plain,
                level: Option::None,
            });
        }
    }
    result
}

/// Куски oversized-юнита, каждый не длиннее `max_tokens` вместе с breadcrumb.
///
/// Fenced-блок режется по строкам с закрытием fence в конце куска и повторным
/// открытием дословно в начале следующего (§12): иначе у агента на выходе
/// остаётся битый markdown. Единственная oversized-строка режется по границам
/// токенов через переданный `spans`.
fn split_oversized(
    text: &str,
    crumb: &str,
    count: &dyn Fn(&str) -> usize,
    spans: &dyn Fn(&str, usize) -> Vec<std::ops::Range<usize>>,
    max_tokens: usize,
) -> Vec<Chunk> {
    let crumb_tokens = count(crumb);
    let lines: Vec<&str> = text.split('\n').collect();

    // Fenced-блок: первая и последняя строки — маркеры, режется только середина.
    let fence = lines
        .first()
        .map(|l| l.trim_start())
        .filter(|l| l.starts_with("```") || l.starts_with("~~~"));
    let (open, body, close): (Option<&str>, Vec<&str>, Option<String>) = match fence {
        Some(_) if lines.len() >= 2 => {
            let open = lines[0];
            // Закрывающий marker — тот же символ, но без info string: по CommonMark
            // у закрывающего fence его быть не должно.
            let marker: String = open
                .trim_start()
                .chars()
                .take_while(|c| *c == '`' || *c == '~')
                .collect();
            // Если исходник закрыт блок — последняя строка и есть closer;
            // если нет — закрываем сами тем же маркером.
            let closed = lines
                .last()
                .map(|l| l.trim_start().starts_with(marker.as_str()))
                .unwrap_or(false);
            let body_end = if closed { lines.len() - 1 } else { lines.len() };
            (Some(open), lines[1..body_end].to_vec(), Some(marker))
        }
        _ => (None, lines, None),
    };

    // Бюджет тела уменьшают и breadcrumb, и обвязка fence: иначе decorated
    // кусок вылезает за hard limit на длину маркеров.
    let decoration = count(&format!(
        "{}\n{}\n{}",
        open.unwrap_or(""),
        "",
        close.as_deref().unwrap_or("")
    ));
    let budget = max_tokens.saturating_sub(crumb_tokens + decoration).max(1);

    // Куски по строкам; строка, сама не помещающаяся в budget, режется по токенам.
    let mut pieces: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_tokens = 0usize;
    for line in body {
        if count(line) > budget {
            if !cur.is_empty() {
                pieces.push(std::mem::take(&mut cur));
                cur_tokens = 0;
            }
            for r in spans(line, budget) {
                pieces.push(line[r].to_string());
            }
            continue;
        }
        let n = count(line);
        if !cur.is_empty() && cur_tokens + n > budget {
            pieces.push(std::mem::take(&mut cur));
            cur_tokens = 0;
        }
        if !cur.is_empty() {
            cur.push('\n');
        }
        cur.push_str(line);
        cur_tokens += n;
    }
    if !cur.is_empty() {
        pieces.push(cur);
    }

    pieces
        .into_iter()
        .map(|body| {
            let markdown_body = match open {
                Some(open) => match &close {
                    Some(c) => format!("{open}\n{body}\n{c}"),
                    None => format!("{open}\n{body}"),
                },
                None => body,
            };
            let tokens = count(&markdown_body) + crumb_tokens;
            Chunk {
                heading_path: crumb.to_string(),
                markdown: if crumb.is_empty() {
                    markdown_body.clone()
                } else {
                    format!("{crumb}\n\n{markdown_body}")
                },
                // Для разрезанных юнитов plain = сам срез: разметка в FTS и так
                // разбивается на лексемы, а парсер по кускам уже не прогоняется.
                plain: markdown_body,
                tokens,
            }
        })
        .collect()
}

fn heading_level(level: HeadingLevel) -> usize {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

#[cfg(test)]
mod tests {
    // vec![0..n] здесь — намеренно один диапазон на весь текст, а не
    // `(0..n).collect()`; clippy путает эти намерения.
    #![allow(clippy::single_range_in_vec_init)]
    use super::*;

    // Счётчик-заглушка: логика chunker'а структурная, точный tokenizer для теста не нужен.
    fn count(s: &str) -> usize {
        s.chars().count().div_ceil(4)
    }

    const SRC: &str = "\
# Заголовок верхнего уровня

Вступление, объясняющее контекст достаточно длинное, чтобы набрать токены.

## Секция A

Абзац A1 с достаточным объёмом текста для проверки накопления чанков.

```sql
select 1;

-- пустая строка внутри code block не должна рвать чанк
select 2;
```

- пункт списка
- второй пункт

## Секция B

Заключительный абзац B, тоже достаточно длинный для проверки.
";

    #[test]
    fn code_blocks_stay_intact_and_bounds_hold() {
        let chunks = chunk_markdown(SRC, &count, &|_, _| vec![0..1], 40, 80);

        assert!(!chunks.is_empty());
        for (i, c) in chunks.iter().enumerate() {
            // Чётное число fence-маркеров = ни один блок не разрезан.
            assert_eq!(
                c.markdown.matches("```").count() % 2,
                0,
                "чанк #{}: code block разрезан",
                i
            );
            assert!(
                c.tokens <= 80 || c.markdown.matches("```").count() > 0,
                "чанк #{}={} токенов",
                i,
                c.tokens
            );
        }
        let joined: Vec<&str> = chunks.iter().map(|c| c.markdown.as_str()).collect();
        assert!(
            joined
                .iter()
                .any(|c| c.contains("-- пустая строка внутри code block")),
            "содержимое code block потеряно"
        );
        // Breadcrumb повторяется в каждом чанке: это заголовок, с которого чанк начался.
        for c in &chunks {
            assert!(c.markdown.starts_with(&c.heading_path));
            let body_first = c.markdown.lines().nth(2).unwrap_or("");
            if body_first.starts_with('#') {
                let title = body_first.trim_start_matches('#').trim();
                assert!(
                    c.plain.matches(title).count() <= 1,
                    "заголовок продублирован в чанке: {title}"
                );
            }
        }
        // Потерь нет: каждое содержательное предложение исходника где-то оказалось.
        for fragment in [
            "Вступление",
            "Абзац A1",
            "select 2;",
            "пункт списка",
            "Заключительный абзац B",
        ] {
            assert!(
                joined.iter().any(|c| c.contains(fragment)),
                "фрагмент потерян: {fragment}"
            );
        }
    }

    /// Заглушка-разрез: режет строку по символам так, чтобы каждый кусок
    /// укладывался в budget по заглушечному `count`.
    fn char_spans(s: &str, budget: usize) -> Vec<std::ops::Range<usize>> {
        let mut v = Vec::new();
        let mut start = 0usize;
        for (i, c) in s.char_indices() {
            if i > start && count(&s[start..i + c.len_utf8()]) > budget {
                v.push(start..i);
                start = i;
            }
        }
        v.push(start..s.len());
        v.retain(|r| r.start < r.end);
        v
    }

    /// Hard limit держится и на юните, который не помещается целиком;
    /// fence при разрезе закрывается и открывается заново, содержимое не теряется.
    #[test]
    fn oversized_units_are_cut_and_fences_survive() {
        let body = "select 1; -- ".repeat(60);
        let src = format!("```sql\n{body}\n```\n");
        let chunks = chunk_markdown(&src, &count, &char_spans, 10, 100);
        assert!(!chunks.is_empty());
        for c in &chunks {
            assert!(
                c.tokens <= 100,
                "чанк на {} токенов превышает hard limit",
                c.tokens
            );
        }
        // Каждый кусок самодостаточен: маркеры сбалансированы, открывающая
        // строка повторяется дословно, закрывающая присутствует.
        for c in &chunks {
            assert_eq!(
                c.markdown.matches("```").count() % 2,
                0,
                "fence не сбалансирован:\n{}",
                c.markdown
            );
            assert!(
                c.markdown.contains("```sql\n"),
                "открывающая строка не повторяется:\n{}",
                c.markdown
            );
            assert!(
                c.markdown.ends_with("```"),
                "fence не закрыт в конце куска:\n{}",
                c.markdown
            );
        }
        // Склейка внутренних тел воспроизводит исходное содержимое дословно.
        let rejoined: String = chunks
            .iter()
            .map(|c| {
                c.plain
                    .lines()
                    .filter(|l| !l.starts_with("```"))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .collect::<Vec<_>>()
            .join("");
        assert_eq!(rejoined, body, "содержимое code block изменено при разрезе");
    }

    /// Единственная oversized-строка режется, и склейка кусков даёт исходник.
    #[test]
    fn oversized_line_is_rejoined_verbatim() {
        let long = "словобезпробелов".repeat(80);
        let chunks = chunk_markdown(&long, &count, &char_spans, 10, 120);
        assert!(chunks.len() > 1, "длинная строка не была разрезана");
        let joined: String = chunks.iter().map(|c| c.plain.as_str()).collect();
        assert_eq!(joined, long, "склейка кусков не воспроизводит строку");
    }
}

#[cfg(test)]
mod limit_tests {
    #![allow(clippy::single_range_in_vec_init)]
    use super::*;

    fn count(s: &str) -> usize {
        s.chars().count().div_ceil(4)
    }

    /// Hard limit не обсуждается: `min_tokens` может отсрочить закрытие чанка,
    /// только пока мы в бюджете.
    ///
    /// Сценарий из корпуса: в буфере только заголовок (3 токена, меньше
    /// min_tokens), и следующий юнит на 78 токенов выталкивает его за лимит 80.
    /// С условием `>= min_tokens` в flush такой буфер не закрывался и раздувался
    /// — на корпусе это давало чанки до 1114 токенов при лимите 800.
    #[test]
    fn min_tokens_never_buys_a_chunk_over_the_hard_limit() {
        // 312 символов → 78 токенов; заголовок → 3. Вместе 81 > max_tokens = 80,
        // при этом 78 ≤ 80, поэтому ветка разреза oversized-юнита не участвует.
        let unit = "ъ".repeat(312);
        let src = format!("# Заголовок\n\n{unit}\n\n{unit}\n");

        let chunks = chunk_markdown(&src, &count, &|s, _| vec![0..s.len()], 40, 80);
        assert!(!chunks.is_empty());
        for (i, c) in chunks.iter().enumerate() {
            assert!(
                c.tokens <= 80,
                "чанк #{} на {} токенов при лимите 80",
                i,
                c.tokens
            );
        }
        // Содержимое не потерялось: оба юнита где-то оказались.
        let joined = chunks
            .iter()
            .map(|c| c.markdown.clone())
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            joined.matches(&unit).count(),
            2,
            "юниты потерялись при закрытии чанка"
        );
    }
}
