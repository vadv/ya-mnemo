//! Справка: общая — по группам команд, per-command — флаги и примеры.
//!
//! Тексты сухие: одна строка на команду, без риторических вопросов и маркетинга.

use crate::render;

/// Справка по команде; неизвестное имя — общая справка.
pub fn help(cmd: &str) {
    let color = render::decide(None);
    let dim = |s: &str| render::meta(s, color);
    match cmd {
        "serve" => {
            println!("{}", render::rule("mnemo serve — HTTP-сервис", color));
            println!("API, очередь обработки документов и поиск.\n");
            println!("использование: mnemo serve [--config FILE]");
            println!("  --config, -c FILE   конфиг (по умолчанию mnemo.toml)\n");
            println!(
                "{}",
                dim("пример: mnemo serve --config /ya-mnemo/etc/mnemo.toml")
            );
        }
        "ingest" => {
            println!("{}", render::rule("mnemo ingest — загрузка корпуса", color));
            println!("Markdown → чанки → векторы → индекс.\n");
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
        "ui" => {
            println!(
                "{}",
                render::rule("mnemo ui — библиотека в браузере", color)
            );
            println!("Документы, индексация и поиск в одном банке. Только чтение.\n");
            println!(
                "использование: mnemo ui [--port N] [--no-open] [--bank B] [--url URL --key K]"
            );
            println!("  --port N            порт на 127.0.0.1 (по умолчанию свободный)");
            println!("  --no-open           напечатать ссылку, не открывая браузер");
            println!("  --bank, -b B        переопределить банк");
            println!("Без явных адреса и ключа берёт .pi/mnemo.json проекта, иначе настройки CLI.");
            println!("Остановить: Ctrl+C. Не передавайте одноразовую ссылку другим людям.");
        }
        "search" => {
            println!("{}", render::rule("mnemo search — поиск по смыслу", color));
            println!("Русский запрос находит и английский текст.\n");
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
        "bank" => {
            println!("{}", render::rule("mnemo bank — банки", color));
            println!("Банк создаёт админ; удаление каскадно и необратимо.\n");
            println!("использование: mnemo bank list [--json]");
            println!("               mnemo bank create ИМЯ");
            println!("               mnemo bank delete ИМЯ");
            println!("  --url URL --key K   адрес сервиса, если не из конфига");
            println!("  --json              list объектом\n");
            println!("примеры:");
            println!("{}", dim("  mnemo bank create docs"));
            println!("{}", dim("  mnemo bank list --json | jq '.banks[].key'"));
        }
        "key" => {
            println!("{}", render::rule("mnemo key — API-ключи", color));
            println!(
                "Ключ показывается один раз. --bank — банковский, --scope admin — админский.\n"
            );
            println!("использование: mnemo key list [--json]");
            println!("               mnemo key create [--bank B] [--label L]");
            println!("               mnemo key create --scope admin");
            println!("               mnemo key revoke UUID");
            println!("  --bank, -b B        банк: ключ только к нему");
            println!("  --scope admin       админ-ключ (без --bank)");
            println!("  --label L           метка");
            println!("  --db URL            первый ключ прямо в базу, пока сервиса нет");
            println!("  --url URL --key K   адрес сервиса, если не из конфига");
            println!("  --json              list объектом\n");
            println!("примеры:");
            println!(
                "{}",
                dim("  mnemo key create --bank docs --label 'агент поддержки'")
            );
            println!(
                "{}",
                dim("  mnemo key create --db postgres://mnemo@host:5432/mnemo --scope admin")
            );
        }
        "install-ext" => {
            println!(
                "{}",
                render::rule("mnemo install-ext — pi-расширение в репозитории", color)
            );
            println!("Файлы расширения и навыка; .pi/mnemo.json (600) с ключом банка.");
            println!("Существующий конфиг не трогается — обновляются только файлы.\n");
            println!("Ключ перевыпускается и банк меняется только с явным --bank.\n");
            println!("использование: mnemo install-ext [DIR] [--bank B] [--url URL --key K]");
            println!("  DIR                 корень проекта (иначе вверх от cwd до .git/.pi)");
            println!("  --bank, -b B        банк (иначе из конфига)");
            println!("  --url URL --key K   адрес и ключ, если не из конфига\n");
            println!("примеры:");
            println!("{}", dim("  mnemo install-ext --bank chatops"));
            println!(
                "{}",
                dim("  mnemo install-ext ~/Projects/chat --bank chatops")
            );
        }
        "check" => {
            println!("{}", render::rule("mnemo check — инварианты модели", color));
            println!("Норма, размерность, детерминизм, паддинг, cross-lingual связность.");
            println!("Код возврата 3, если инварианты провалены.\n");
            println!("использование: mnemo check [--model DIR] [--json]");
            println!("  --model DIR         веса модели (по умолчанию models/bge-m3)");
        }
        "bench" => {
            println!(
                "{}",
                render::rule("mnemo bench — латентность кодирования", color)
            );
            println!("Загрузка модели и время кодирования на CPU.\n");
            println!("использование: mnemo bench [--model DIR] [--json]");
            println!("  --model DIR         веса модели (по умолчанию models/bge-m3)");
        }
        _ => {
            println!(
                "mnemo {} — база знаний для AI-агентов: Markdown → поиск по смыслу\n",
                env!("CARGO_PKG_VERSION")
            );
            println!("использование: mnemo КОМАНДА [флаги]");
            println!("               mnemo КОМАНДА --help — подробнее");
            println!("{}", render::rule("Повседневные", color));
            println!("  serve         HTTP-сервис: API, очередь, поиск");
            println!("  ingest        загрузить корпус Markdown");
            println!("  search        поиск по смыслу");
            println!("  ui            открыть библиотеку банка в браузере");
            println!("  install-ext   pi-расширение в репозитории: файлы, ключ, конфиг");
            println!("{}", render::rule("Управление", color));
            println!("  bank          банки: list, create, delete");
            println!("  key           API-ключи: list, create, revoke");
            println!("{}", render::rule("Диагностика", color));
            println!("  check         инварианты модели");
            println!("  bench         латентность кодирования");
            println!("флаги: --color / --no-color — цвет; --json — машинный вывод");
            println!("       --json понимают: search, bank list, key list, check, bench, ingest");
            println!("реквизиты: ~/.config/mnemo/config.toml или --url/--key");
            println!(
                "{}",
                dim("коды возврата: 0 успех, 1 ошибка, 2 использование, 3 провал check")
            );
        }
    }
}
