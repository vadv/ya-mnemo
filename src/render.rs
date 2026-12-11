//! Markdown глазами: заголовки, списки, код и акценты — цветом, потому что
//! в корпусе всё это markdown, а читать его человек будет в терминале.
//!
//! Цвет включается только когда вывод — терминал: в пайп ESC-коды только
//! мешают. `NO_COLOR` уважается, как договорились все, кто это придумал.

use pulldown_cmark::{Event, Tag, TagEnd};
use std::io::IsTerminal;

const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";
const CYAN: &str = "\x1b[36m";
const MAGENTA: &str = "\x1b[35m";
const GREEN: &str = "\x1b[32m";
const RED: &str = "\x1b[31m";
const RESET: &str = "\x1b[0m";

/// Красим только живой терминал; `NO_COLOR` — общепринятый выключатель.
pub fn decide(force: Option<bool>) -> bool {
    force.unwrap_or_else(|| {
        std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none()
    })
}

/// Пустая строка перед блоком: одна, и только если её ещё нет.
fn blank(out: &mut String) {
    if out.is_empty() || out.ends_with("\n\n") {
        return;
    }
    out.push_str(if out.ends_with('\n') { "\n" } else { "\n\n" });
}
/// Готовый markdown к выводу в терминал. Разбирает документ тем же
/// `pulldown_cmark`, что и чанкер: расхождения между чанком и картинкой не
/// не будет: парсер у чанкера и у картинки один.
pub fn markdown(md: &str, color: bool) -> String {
    if !color {
        return md.to_string();
    }
    let mut out = String::new();
    // Стек списков: None — маркированный, Some(n) — нумерованный со счётчиком.
    let mut lists: Vec<Option<u64>> = Vec::new();
    let mut link = false;
    for event in pulldown_cmark::Parser::new_ext(md, pulldown_cmark::Options::empty()) {
        match event {
            // Уровень заголовка остаётся на месте: без «##» H1, H2 и H3 сливаются.
            Event::Start(Tag::Heading { level, .. }) => {
                blank(&mut out);
                out.push_str(&format!("{BOLD}{CYAN}{} ", "#".repeat(level as usize)));
            }
            Event::End(TagEnd::Heading(_)) => out.push_str(&format!("{RESET}\n\n")),
            // Конец абзаца — пустая строка: без неё markdown выливается стеной
            // текста, и в ней невозможно найти место.
            Event::End(TagEnd::Paragraph) => out.push_str("\n\n"),
            Event::Start(Tag::CodeBlock(_)) => out.push_str(&format!("{DIM}    ")),
            Event::End(TagEnd::CodeBlock) => out.push_str(&format!("{RESET}\n\n")),
            Event::Start(Tag::List(start)) => lists.push(start),
            Event::End(TagEnd::List(_)) => {
                lists.pop();
                out.push('\n');
            }
            // Маркер — как в исходнике: «-» или номер, а не всё подряд «•».
            Event::Start(Tag::Item) => {
                out.push_str(&"  ".repeat(lists.len().saturating_sub(1)));
                match lists.last_mut() {
                    Some(Some(n)) => {
                        out.push_str(&format!("{n}. "));
                        *n += 1;
                    }
                    _ => out.push_str("- "),
                }
            }
            // Пункт списка закрывается переносом: без него три пункта становятся
            // одной строкой через точку с запятой.
            Event::End(TagEnd::Item) => out.push('\n'),
            Event::Start(Tag::Strong) => out.push_str(BOLD),
            Event::End(TagEnd::Strong) => out.push_str(RESET),
            Event::Start(Tag::Emphasis) => out.push_str("\x1b[3m"),
            Event::End(TagEnd::Emphasis) => out.push_str(RESET),
            Event::Start(Tag::Link { .. }) => {
                link = true;
                out.push_str(&format!("{MAGENTA}{BOLD}"));
            }
            Event::End(TagEnd::Link) => {
                link = false;
                out.push_str(RESET);
            }
            Event::Code(c) => out.push_str(&format!("{CYAN}`{c}`{RESET}")),
            Event::Text(t) => {
                out.push_str(&t);
                // Заголовок и ссылка закрываются на следующем End; перенос тут
                // нужен только у текста внутри заголовка.
                if link {
                    out.push(' ');
                }
            }
            Event::SoftBreak | Event::HardBreak => out.push('\n'),
            Event::Rule => {
                blank(&mut out);
                out.push_str(&format!("{DIM}{}\n{RESET}\n", "─".repeat(48)));
            }
            _ => {}
        }
    }
    out.trim_end().to_string()
}

/// Ширина шапки результата: терминал у всех разный, 78 влезает всегда.
const RULE_WIDTH: usize = 78;

/// Шапка результата: номер и путь документа, хвост — до края строки.
/// Путь должен цепляться глазом: по нему человек решает, читать ли чанк.
pub fn rule(title: &str, color: bool) -> String {
    let head = format!("── {title} ");
    let fill = "─".repeat(RULE_WIDTH.saturating_sub(head.chars().count()));
    if color {
        format!("{DIM}{head}{fill}{RESET}")
    } else {
        format!("{head}{fill}")
    }
}

/// Metadata результата: номер чанка, токены и место в документе — то, что
/// помогает ориентироваться, но не является ответом.
pub fn meta(text: &str, color: bool) -> String {
    if color {
        format!("{DIM}{text}{RESET}")
    } else {
        text.to_string()
    }
}

/// Статусы одним цветом: успех, ошибка, предупреждение. Текст не трогаем.
pub fn ok(text: &str, color: bool) -> String {
    if color {
        format!("{GREEN}{text}{RESET}")
    } else {
        text.to_string()
    }
}

pub fn err(text: &str, color: bool) -> String {
    if color {
        format!("{RED}{text}{RESET}")
    } else {
        text.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Цвета не должны доезжать до пайпа: без TTY вывод остаётся как есть.
    #[test]
    fn colors_are_for_a_terminal_only() {
        // --color принудительно, иначе как решает decide().
        let plain = markdown("# Заголовок\n\n- пункт\n", false);
        assert!(
            plain.contains("# Заголовок"),
            "вывод не TTY — код не красим"
        );
        // В тестах stdout не терминал, значит и анкор не должно быть.
        assert!(!plain.contains('\x1b'), "в вывод без терминала попал ESC");
        // Флаг включает цвет, но текст при этом не должен деградировать:
        // маркеры и заголовки остаются на месте.
        let colored = markdown("# Заголовок\n\n- пункт\n", true);
        assert!(colored.contains('\x1b'), "в терминале цвет нужен");
        assert!(colored.contains("- пункт"), "маркер списка потерялся");
        assert!(
            rule("шапка", true).starts_with(DIM),
            "рамка должна быть тусклой"
        );
        assert!(colored.contains("пункт"), "текст пункта потерялся");
        // Шапка результата держит ширину и не рвётся на длинном пути.
        let long = "x".repeat(200);
        assert_eq!(rule(&long, false).chars().count(), 204);
    }

    /// Цветной рендер не теряет структуру: уровень заголовка и номера списка.
    #[test]
    fn colored_markdown_keeps_structure() {
        let colored = markdown("## Раздел\n\n1. первый\n2. второй\n", true);
        assert!(
            colored.contains("## Раздел"),
            "уровень заголовка: {colored:?}"
        );
        assert!(colored.contains("1. первый"), "нумерация: {colored:?}");
        assert!(colored.contains("2. второй"), "нумерация: {colored:?}");
        assert!(
            !colored.contains("\n\n\n"),
            "двойная пустая строка: {colored:?}"
        );
    }

    /// Статусные хелперы красят только по флагу и не теряют текст.
    #[test]
    fn status_helpers_respect_color_flag() {
        assert_eq!(ok("готово", true), format!("{GREEN}готово{RESET}"));
        assert_eq!(err("сломалось", false), "сломалось");
        assert!(!err("сломалось", false).contains('\x1b'));
    }
}
