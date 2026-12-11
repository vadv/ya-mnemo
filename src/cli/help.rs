//! Справка: общая — по группам команд, per-command — флаги и примеры.

use crate::render;

/// Справка: общая — по группам команд, per-command — флаги и примеры.
/// Группы не случайны: диагностика не равноправна повседневным командам.
pub fn help(cmd: &str) {
    let color = render::decide(None);
    let dim = |s: &str| render::meta(s, color);
    match cmd {
        "serve" => {
            println!(
                "{}",
                render::rule("mnemo serve — запустить HTTP-сервис", color)
            );
            println!(
                "API + очередь обработки документов + поиск. К нему подключаются агент и CLI.\n"
            );
            println!("использование: mnemo serve [--config FILE]");
            println!("  --config, -c FILE   конфиг (по умолчанию mnemo.toml)\n");
            println!(
                "{}",
                dim("пример: mnemo serve --config /ya-mnemo/etc/mnemo.toml")
            );
        }
        "ingest" => {
            println!(
                "{}",
                render::rule("mnemo ingest — загрузить корпус в базу знаний", color)
            );
            println!("Markdown → чанки → векторы → индекс. Без этого искать нечего.\n");
            println!("использование: mnemo ingest --corpus DIR [--bank B] [--limit N]");
            println!("  --corpus DIR        каталог с .md (обязателен)");
            println!("  --bank, -b B        банк (иначе из конфига или первый каталог пути)");
            println!("  --limit N           только первые N файлов");
            println!("  --url URL --key K   адрес сервиса, если не из конфига");
            println!("  --json              итоговая сводка объектом\n");
            println!(
                "{}",
                dim("пример: mnemo ingest --corpus ./docs --bank docs")
            );
        }
        "search" => {
            println!("{}", render::rule("mnemo search — найти по смыслу", color));
            println!("Ищет в том числе между языками: русский запрос находит английский текст.\n");
            println!("использование: mnemo search ЗАПРОС [--bank B] [--limit N]");
            println!("  --bank, -b B        банк (по умолчанию из конфига)");
            println!("  --limit N           сколько чанков (по умолчанию 8, максимум 50)");
            println!("  --url URL --key K   адрес сервиса, если не из конфига");
            println!("  --json              результат объектом (те же поля, что у HTTP API)\n");
            println!("примеры:");
            println!(
                "{}",
                dim("  mnemo search \"как настроить репликацию\" --limit 5")
            );
            println!(
                "{}",
                dim("  mnemo search --json \"pooler\" | jq '.items[0].markdown'")
            );
        }
        "admin" => {
            println!("{}", render::rule("mnemo admin — банки и API-ключи", color));
            println!("Банки: создать/посмотреть/удалить (каскадно). Ключи: выдать/отозвать, ключ показывается один раз.\n");
            println!("использование: mnemo admin create-bank KEY");
            println!("               mnemo admin list-banks [--json]");
            println!("               mnemo admin delete-bank KEY   (удаляет документы и чанки, необратимо)");
            println!(
                "               mnemo admin create-key [--scope admin|bank] [--bank B] [--label L]"
            );
            println!("               mnemo admin list-keys [--json]");
            println!("               mnemo admin revoke-key UUID");
            println!("  --scope admin|bank  область ключа (по умолчанию admin)");
            println!("  --bank, -b B        банк для bank-ключа");
            println!("  --label L           человекочитаемая метка");
            println!("  --json              list-keys / list-banks объектом\n");
            println!(
                "{}",
                dim("первый ключ, пока сервиса нет: mnemo admin create-key --db URL --scope admin")
            );
            println!("{}", dim("примеры:"));
            println!(
                "{}",
                dim("  mnemo admin create-bank docs && mnemo admin list-banks")
            );
            println!(
                "{}",
                dim("  mnemo admin create-key --scope bank --bank docs --label 'агент поддержки'")
            );
        }
        "install-ext" => {
            println!(
                "{}",
                render::rule(
                    "mnemo install-ext — поставить или обновить pi-расширение в репозитории",
                    color
                )
            );
            println!("Файлы расширения зашиты в бинарник: повторный запуск ОБНОВЛЯЕТ их (код и навык).\nГотовит банк, выдаёт банковский ключ и пишет .pi/mnemo.json (600); валидный конфиг\nс тем же банком сохраняется — ключ не плодится. Ничего вне репозитория не трогается.\n");
            println!("использование: mnemo install-ext BANK [DIR] [--bank B] [--dir REPO] [--url URL --key K]");
            println!("  BANK [DIR]          имя банка и каталог проекта (порядок любой)");
            println!("  --bank B            банк, если не позиционным аргументом");
            println!("  --dir REPO          корень проекта (иначе: вверх от cwd до .git/.pi)");
            println!("  --url URL --key K   адрес и админский ключ, если не из конфига\n");
            println!("примеры:");
            println!("{}", dim("  mnemo install-ext chatops"));
            println!("{}", dim("  mnemo install-ext ~/Projects/chat -b chatops"));
        }
        "check" => {
            println!("{}", render::rule("mnemo check — модель здорова?", color));
            println!(
                "Инварианты векторов и cross-lingual связность. Прогоняйте после установки.\n"
            );
            println!("использование: mnemo check [--model DIR] [--json]");
            println!("код возврата 3, если инварианты провалены");
        }
        "bench" => {
            println!("{}", render::rule("mnemo bench — как быстро?", color));
            println!("Загрузка модели и латентность кодирования на CPU.\n");
            println!("использование: mnemo bench [--model DIR] [--json]");
        }
        _ => {
            println!(
                "mnemo {} — база знаний для AI-агентов: Markdown → поиск по смыслу\n",
                env!("CARGO_PKG_VERSION")
            );
            println!("использование: mnemo КОМАНДА [флаги]      mnemo КОМАНДА --help — подробнее");
            println!("{}", render::rule("Повседневные", color));
            println!("  serve     запустить HTTP-сервис (API + очередь + поиск)");
            println!("  ingest    загрузить корпус Markdown в базу знаний");
            println!("  search    найти по смыслу, в том числе между языками");
            println!("  admin     банки и API-ключи: создать/посмотреть/удалить");
            println!("  install-ext  поставить/обновить pi-расширение в репозитории (банк + ключ)");
            println!("{}", render::rule("Диагностика", color));
            println!("  check     модель здорова? инварианты и cross-lingual");
            println!("  bench     как быстро? латентность кодирования на CPU");
            println!("общие: --color / --no-color   цвет (по умолчанию в TTY; NO_COLOR уважается)");
            println!(
                "       --json                 машинный вывод: search, admin list-keys/list-banks,"
            );
            println!("                              check, bench, ingest");
            println!("{}", dim("реквизиты: ~/.config/mnemo/config.toml или --url/--key; первый ключ: admin create-key --db URL"));
            println!("{}", dim("коды возврата: 0 успех, 1 ошибка, 2 неверное использование, 3 провал инвариантов check"));
        }
    }
}
