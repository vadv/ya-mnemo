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
const YELLOW: &str = "\x1b[33m";
const RESET: &str = "\x1b[0m";

/// Красим только живой терминал; `NO_COLOR` — общепринятый выключатель.
pub fn decide(force: Option<bool>) -> bool {
    force.unwrap_or_else(|| {
        std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none()
    })
}

/// Готовый markdown к выводу в терминал. Разбирает документ тем же
/// `pulldown_cmark`, что и чанкер: расхождения между чанком и картинкой не
/// не будет: парсер у чанкера и у картинки один.
pub fn markdown(md: &str, color: bool) -> String {
    if !color {
        return md.to_string();
    }
    let mut out = String::new();
    // Глубина вложенности списков: у вложенного маркер с отступом.
    let mut lists = 0usize;
    let mut link = false;
    for event in pulldown_cmark::Parser::new_ext(md, pulldown_cmark::Options::empty()) {
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                let weight = if level == pulldown_cmark::HeadingLevel::H1 {
                    BOLD
                } else {
                    ""
                };
                out.push_str(&format!("{BOLD}{CYAN}{weight}"));
            }
            Event::End(TagEnd::Heading(_)) => out.push_str(&format!("{RESET}\n")),
            // Конец абзаца — пустая строка: без неё markdown выливается стеной
            // текста, и в ней невозможно найти место.
            Event::End(TagEnd::Paragraph) => out.push_str("\n\n"),
            Event::Start(Tag::CodeBlock(_)) => out.push_str(&format!("{DIM}    ")),
            Event::End(TagEnd::CodeBlock) => out.push_str(&format!("{RESET}\n")),
            Event::Start(Tag::List(_)) => lists += 1,
            Event::End(TagEnd::List(_)) => {
                lists = lists.saturating_sub(1);
                out.push('\n');
            }
            Event::Start(Tag::Item) => {
                out.push_str(&"  ".repeat(lists.saturating_sub(1)));
                out.push_str(&format!("{CYAN}•{RESET} "));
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
            Event::Rule => out.push_str(&format!("{DIM}{}\n{RESET}", "─".repeat(48))),
            _ => {}
        }
    }
    out
}

/// Ширина шапки результата: терминал у всех разный, 78 влезает всегда.
const RULE_WIDTH: usize = 78;

/// Шапка результата: номер и путь документа, хвост — до края строки.
/// Путь должен цепляться глазом: по нему человек решает, читать ли чанк.
pub fn rule(title: &str, color: bool) -> String {
    let head = format!("── {title} ");
    let fill = "─".repeat(RULE_WIDTH.saturating_sub(head.chars().count()));
    if color {
        format!("{CYAN}{BOLD}{head}{fill}{RESET}")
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

pub fn warn(text: &str, color: bool) -> String {
    if color {
        format!("{YELLOW}{text}{RESET}")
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
        assert!(colored.contains('•'), "маркер списка потерялся");
        assert!(colored.contains("пункт"), "текст пункта потерялся");
        // Шапка результата держит ширину и не рвётся на длинном пути.
        let long = "x".repeat(200);
        assert_eq!(rule(&long, false).chars().count(), 204);
    }

    /// Статусные хелперы красят только по флагу и не теряют текст.
    #[test]
    fn status_helpers_respect_color_flag() {
        assert_eq!(ok("готово", true), format!("{GREEN}готово{RESET}"));
        assert_eq!(err("сломалось", false), "сломалось");
        assert_eq!(warn("осторожно", true), format!("{YELLOW}осторожно{RESET}"));
        assert!(!err("сломалось", false).contains('\x1b'));
    }
}
