# ya-mnemo

База знаний для AI-агентов: загрузили markdown — получили гибридный поиск
(dense + FTS) из PostgreSQL. Одна инфраструктурная зависимость, модель
считается локально на CPU, в рантайме нет ни Docker, ни Python.

Что происходит: PostgreSQL хранит документы, чанки, FTS-индекс и векторы;
эмбеддинги считает BGE-M3 (1024 измерения) через Rust Candle; durable-воркер
в том же PostgreSQL переваривает очередь загруженных документов.

## Что нужно

| | |
|---|---|
| Rust | stable (проверено на 1.99) |
| PostgreSQL | с расширением **pgvector** (проверено на 18.6 + pgvector 1.0.0) |
| Модель | BGE-M3 в `models/bge-m3/`, 2.2 GB, CPU-only |

```sh
# macOS
brew install postgresql@18 pgvector
# из исходников, если пакета нет
git clone --branch v1.0.0 https://github.com/pgvector/pgvector && cd pgvector
make PG_CONFIG=/opt/homebrew/bin/pg_config && make install
```

Миграция `0001_init.sql` сама выполняет `create extension if not exists vector`,
поэтому у роли подключения должны быть права на создание расширения
(superuser, либо заранее созданный `extension` в базе).

### Модель

В официальном репозитории `BAAI/bge-m3` нет `model.safetensors` — только
`pytorch_model.bin`, а Candle читает safetensors. Берём из зеркала, где
небольшие файлы совпадают по sha с официальными:

```sh
mkdir -p models/bge-m3/1_Pooling && cd models/bge-m3
BASE=https://huggingface.co/Bylaw/BAAI-bge-m3/resolve/main
curl -L -O $BASE/config.json -O $BASE/tokenizer.json -O $BASE/model.safetensors
curl -L -o 1_Pooling/config.json $BASE/1_Pooling/config.json
```

sha256 ожидаемых файлов:

```
993b2248881724788dcab8c644a91dfd63584b6e5604ff2037cb5541e1e38e7e  model.safetensors
21106b6d7dab2952c1d496fb21d5dc9db75c28ed361a05f5020bbba27810dd08  tokenizer.json
```

## Сборка и запуск

```sh
cargo build --release
cp mnemo.toml.example mnemo.toml     # поправить database_url и model_dir
./target/release/mnemo serve --config mnemo.toml
```

```toml
database_url = "postgres://127.0.0.1:5432/mnemo"
model_dir   = "models/bge-m3"
cpu_threads = 8            # по CPU quota процесса, а не по числу logical CPUs
http_addr   = "127.0.0.1:8090"
```

Миграции применяются на старте — отдельно ничего накатывать не нужно.
Сервис поднимает слушателя только после самопроверки энкодера (размерность,
конечность значений, L2-норма):

```sh
curl -s localhost:8090/health/ready    # 200 — можно принимать трафик
curl -s localhost:8090/v1/status       # модель, пул соединений, очереди
```

Остановка — `SIGTERM`: readiness снимается сразу, а очередь лежит в PostgreSQL,
поэтому следующий процесс продолжит с того же места.

## Первый запрос

Загрузим короткий документ и поищем по нему тремя разными способами — так
видно, чем гибридный поиск отличается от «вектора или полнотекста».

```sh
cat > hr-leave.md <<'MD'
# Отпуск и командировки

Заявка на отпуск подаётся не позднее чем за две недели до его начала.
Согласование идёт через руководителя подразделения, а не через HR.

Employee leave requests must be filed at least two weeks before the start
date. The approval route goes through the line manager, not through HR.

Срок в календарных днях задаёт параметром HR_LEAVE_LEAD_TIME_DAYS.
MD

curl -s -X PUT localhost:8090/v1/banks/demo/documents/hr/leave.md \
  -H 'content-type: text/markdown' --data-binary @hr-leave.md
```

Ответ — `202 Accepted`: документ встал в очередь, индексация асинхронная.

```json
{"bank":"demo","document_id":1,"generation":1,"key":"hr/leave.md",
 "status":"pending","unchanged":false}
```

Пока воркер не дошёл до `ready`, поиск по банку вернёт пустой результат;
через пару секунд документ уже ищется — статус видно в `GET …/documents/…`:

```sh
export MNEMO_DATABASE_URL="postgres://127.0.0.1:5432/mnemo"   # для CLI

# 1. по смыслу, по-русски — текст документа английский в этой части
./target/release/mnemo search "за сколько дней надо подавать заявку на отпуск" --bank demo

# 2. тот же смысл по-английски: BGE-M3 кросс-lingual, dense-веть связывает языки
./target/release/mnemo search "how far in advance should a leave request be filed" --bank demo

# 3. по имени параметра — сюда работает lexical-веть (FTS), dense её размывает
./target/release/mnemo search "HR_LEAVE_LEAD_TIME_DAYS" --bank demo
```

Первый и второй запросы находят документ с одинаковым score; третий — с
удвоенным, потому что попал в обе ветви сразу и RRF суммировал вклады:

```
запрос: HR_LEAVE_LEAD_TIME_DAYS
найдено 1 чанков; encode 161 ms, поиск 2 ms

#1  hr/leave.md #1 — 99 токенов, score 1.967213
     Отпуск и командировки Заявка на отпуск подаётся не позднее чем за две
     недели до его начала. …
```

`score` — Reciprocal Rank Fusion, это не «уверенность»: важен порядок, а не
абсолютное значение.

## Загрузка документа

Ключ документа — непрозрачная строка: слэши разрешены (в URL энкодировать как
`%2F`), нормализации нет. Два способа передачи:

```sh
# ключ в пути
curl -i -X PUT localhost:8090/v1/banks/demo/documents/hr/leave.md \
  -H 'content-type: text/markdown' --data-binary @hr-leave.md

# или ключ в заголовке — удобно, когда ключ в пути неудобен
curl -i -X POST localhost:8090/v1/banks/demo/documents \
  -H 'X-Document-Key: hr/leave.md' \
  -H 'content-type: text/markdown' --data-binary @hr-leave.md
```

Коды: `202` — принят в очередь; `200` — тот же `content_hash`, очередь не
тронута; `413` — тело больше 10 MiB; `400` — невалидный ключ.

Статус и содержимое:

```sh
curl -s localhost:8090/v1/banks/demo/documents/hr%2Fleave.md   # статус, generation, чанки
curl -s localhost:8090/v1/banks/demo/stats                      # counts и oldest_pending_at
curl -s localhost:8090/v1/banks/demo/documents                  # список документов
```

Другой текст того же ключа — `202` и новая ревизия. Старая ревизия остаётся
видимой (`active_generation`) до готовности новой, поэтому поиск никогда не
остаётся пустым из-за переиндексации.

## Поиск

```sh
curl -s -X POST localhost:8090/v1/banks/demo/search \
  -H 'content-type: application/json' \
  -d '{"query":"как согласуется отпуск","limit":8}'
```

| Параметр | По умолчанию | Предел |
|---|---|---|
| `query` | — | 16 KiB и 256 токенов |
| `limit` | 8 | 50 |
| `max_tokens` | 5000 | 20000 |

Бюджет `max_tokens` тратится жадно по rank: первый чанк возвращается всегда,
остальные — пока влезает. `truncated: true` означает, что часть найденного в
ответ не попала. В ответе у каждого чанка есть `heading_path`, `tokens`,
`markdown` — весь текст, а не выжимка.

Поиск не ждёт очередь воркера и отдаёт то, что проиндексировано на момент
запроса (dirty read без ретраев).

### CLI

Те же запросы без curl и без SQL — `mnemo search` использует ту же функцию
`hybrid_search`, что и HTTP:

```sh
mnemo search "как согласуется отпуск" --bank demo --limit 5
mnemo search "как собрать и опубликовать артефакты"        # без --bank: все банки
```

CLI берёт адрес базы из `MNEMO_DATABASE_URL` (иначе `postgres://127.0.0.1:5432/mnemo`)
и грузит модель на каждый вызов, поэтому первый запуск занимает 1–2 s.

## Остальные эндпоинты

| Метод и путь | Что делает |
|---|---|
| `GET /health/live`, `GET /health/ready` | liveness и readiness |
| `GET /v1/status` | модель, пул соединений, обе очереди |
| `GET /openapi.json` | OpenAPI 3.1 |
| `GET POST /v1/banks` | банки с counts / создать банк |
| `GET /v1/banks/{bank}/stats` | counts документов, токены, oldest_pending_at |
| `GET /v1/banks/{bank}/documents` | список документов со статусами |
| `GET PUT DELETE /v1/banks/{bank}/documents/{key}` | получить / загрузить / удалить |
| `POST /v1/banks/{bank}/search` | гибридный поиск |

Ошибки машиночитаемые — всегда `code`, `message` и `retryable`:

```json
{"error":{"code":"inference_saturated","message":"очередь inference переполнена","retryable":true}}
```

`400`/`413`/`422` — ошибка клиента (ключ, размер тела, слишком много токенов
в запросе), `404` — нет документа, `503` с `retryable: true` — переполнение
(очередь ingest, очередь inference, пул соединений); такое стоит повторить.

## Массовая загрузка

```sh
./target/release/mnemo ingest --corpus ./corpus --db "$MNEMO_DATABASE_URL"
```

Банк по умолчанию — первый компонент пути (`corpus/<банк>/…`), файлы в корне
корпуса попадают в банк `_root`. Опции: `--min 400 --max 800` (границы чанков
в токенах BGE-M3), `--limit N` (сколько файлов), `--bank X` (принудительный
банк). Замерено на корпусе из 262 markdown-файлов, ~740 тыс. токенов: около
800 токенов/с на CPU (18 логических ядер).

## Тесты

Юнит-тесты не требуют ни PostgreSQL, ни весов модели: inference подменяется
детерминированным двойником (`src/testing.rs`), одинаковый текст даёт одинаковый
вектор, общий текст — больший косинус. Этого хватает, чтобы прогнать весь путь
API → воркер → PostgreSQL → поиск без загрузки 2.2 GB:

```sh
cargo test
```

Тринадцать приёмочных тестов (`src/acceptance.rs`) работают против реального
PostgreSQL с pgvector и проверяют то, что в бою ломается молча: миграции,
конкурентный claim двух воркеров, протухший lease, видимость по
`active_generation`, изоляцию банков, исчерпание попыток, отказы на границах.
Они сериализованы между собой, потому что база у них одна. Тот же контейнер
используется локально и в CI:

```sh
docker compose -f compose.test.yaml up -d --wait
MNEMO_TEST_DATABASE_URL=postgres://mnemo:mnemo@127.0.0.1:55432/mnemo_test cargo test
docker compose -f compose.test.yaml down -v
```

Без `MNEMO_TEST_DATABASE_URL` приёмочные тесты пропускаются, а не падают —
поэтому `cargo test` на голой машине проходит целиком. CI дополнительно
проверяет `cargo fmt --check` и `cargo clippy --all-targets -- -D warnings`.

## Ловушка FTS

`websearch_to_tsquery` соединяет слова через `&`, а не `|`:
`«how to add a standby node»` → `'how' & 'to' & 'add' & 'standby' & 'node'`.
Длинный вопрос почти не проходит в lexical-веть — её реальный вклад это
2–3 значимых слова и идентификаторы. Поэтому основной сигнал даёт dense,
а FTS добавляет точные совпадения по именам параметров, метрикам и кодам.