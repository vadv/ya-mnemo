# ya-mnemo

База знаний для AI-агентов: загружаете Markdown, ищете обычным текстом,
получаете готовые фрагменты документа.

Один Rust-бинарь: HTTP API, очередь обработки и поиск. Единственная
инфраструктурная зависимость — PostgreSQL с pgvector. Модель BGE-M3 считается
локально на CPU, в рантайме нет ни Docker, ни Python, ни внешних API.

## Чем это отличается от grep

- **Ищет по смыслу, в том числе между языками.** Запрос «за сколько дней
  подавать заявку на отпуск» находит английский абзац про leave requests.
- **Ранжирует, а не вываливает всё.** Ответ — top-N, а не все совпадения в файле.
- **Отдаёт готовый контекст.** Каждый результат — целый Markdown-фрагмент с
  путём заголовков и числом токенов, а не строка исходника.
- **Точные термины тоже работают.** Имена параметров, метрики и коды находит
  полнотекстовый поиск (`HR_LEAVE_LEAD_TIME_DAYS`), который dense-поиск размывает.
- **Изолированные банки знаний.** Каждый банк — отдельный контекст; поиск идёт
  внутри одного банка.

## Что нужно

| | |
|---|---|
| Rust | stable |
| PostgreSQL | с расширением **pgvector** |
| Модель | BGE-M3 в `models/bge-m3/`, ~2.2 GB, CPU |

```sh
brew install postgresql@18 pgvector                     # macOS
apt install postgresql-18 postgresql-18-pgvector        # Debian/Ubuntu
```

Миграции при старте сами выполняют `create extension if not exists vector`,
поэтому роли подключения нужны права на создание расширения (superuser либо
заранее созданный extension в базе).

### Модель

В официальном репозитории `BAAI/bge-m3` нет `model.safetensors` (только
`pytorch_model.bin`), а Candle читает safetensors. Берём зеркало с теми же
весами:

```sh
mkdir -p models/bge-m3/1_Pooling && cd models/bge-m3
BASE=https://huggingface.co/Bylaw/BAAI-bge-m3/resolve/main
curl -L -O $BASE/config.json -O $BASE/tokenizer.json -O $BASE/model.safetensors
curl -L -o 1_Pooling/config.json $BASE/1_Pooling/config.json
```

## Запуск

```sh
cargo build --release
cp mnemo.toml.example mnemo.toml     # поправить database_url, model_dir, cpu_threads
./target/release/mnemo serve --config mnemo.toml
```

Обязательные параметры конфига:

```toml
database_url = "postgres://mnemo@127.0.0.1:5432/mnemo"
model_dir    = "models/bge-m3"
cpu_threads  = 8          # по CPU quota процесса, а не по числу logical CPUs
```

`database_url` можно не писать в файл, а задать `MNEMO_DATABASE_URL`.

Миграции применяются на старте. Сервис открывает порт только после самопроверки
энкодера (размерность, конечность значений, L2-норма):

```sh
curl -s localhost:8090/health/ready    # 200 — можно принимать трафик
curl -s localhost:8090/v1/status       # модель, пул соединений, очереди
```

Остановка — `SIGTERM`: readiness снимается, а очередь хранится в PostgreSQL,
поэтому следующий процесс продолжит с того же места.

## Ключи

Все запросы к `/v1/...` требуют `Authorization: Bearer <ключ>`. Открыты только
`/health/*` и `/openapi.json`; без ключа и с мусорным — `401`.

Ключей два вида:

| scope | что можно |
|---|---|
| `admin` | создавать и удалять банки, выдавать и отзывать ключи, видеть все банки |
| `bank` | только свой банк: документы, поиск, статистика |

Первый админский ключ выдаётся командой: у сервиса нет ни ключа по умолчанию,
ни bootstrap-переменной в окружении.

```sh
cargo run --release -- admin create-key --scope admin --label 'первый админ'
# mnemo_8f14c2e0a7b9d3...   полный ключ: показан один раз, в базе только sha256
# key_id 3f1c...  scope admin  bank -  label первый админ
```

Секретов в конфиге нет вовсе. В PostgreSQL лежат sha256 ключа и первые 13
символов — для списка и логов. Полный ключ не пишется ни в базу, ни в лог, ни
в ответ на последующие запросы.

Дальше — через API или ту же команду:

```sh
ADMIN="Authorization: Bearer mnemo_8f14c2e0a7b9d3..."

# банк (только админ)
curl -s -X POST localhost:8090/v1/banks -H "$ADMIN" -H 'content-type: application/json' \
  -d '{"key":"demo"}'                                # {"key":"demo"}

# ключ для этого банка
curl -s -X POST localhost:8090/v1/admin/keys -H "$ADMIN" -H 'content-type: application/json' \
  -d '{"scope":"bank","bank":"demo","label":"агент поддержки"}'

# то же из CLI
cargo run --release -- admin create-key --scope bank --bank demo --label 'агент поддержки'
cargo run --release -- admin list-keys
cargo run --release -- admin revoke-key 33cb848c-9e4b-4dd2-bb21-7de7bd9496fc
```

Ключ работает, пока не отозван: `revoke-key` ставит `revoked_at`, и следующий
же запрос с ним получает `401`.

Изоляция видна в двух ответах:

```sh
# чужой банк — 404, а не 403: существование чужого банка не раскрывается
curl -s -X POST localhost:8090/v1/banks/other/search -H "$BANK" \
  -H 'content-type: application/json' -d '{"query":"отпуск"}'
{"error":{"code":"bank_not_found","message":"банк other не найден","retryable":false}}

# админская операция под банковским ключом — 403
curl -s localhost:8090/v1/admin/keys -H "$BANK"
{"error":{"code":"admin_required","message":"операция доступна только админскому ключу","retryable":false}}
```

Банк создаёт только админ: загрузка в несуществующий банк — `404`,
автосоздания нет.
## Первый документ

```sh
H="Authorization: Bearer $ADMIN"           # админский ключ из раздела выше

cat > hr-leave.md <<'MD'
# Отпуск и командировки

Заявка на отпуск подаётся не позднее чем за две недели до его начала.
Согласование идёт через руководителя подразделения, а не через HR.

Employee leave requests must be filed at least two weeks before the start
date. The approval route goes through the line manager, not through HR.

Срок в календарных днях задаёт параметром HR_LEAVE_LEAD_TIME_DAYS.
MD

curl -s -X PUT localhost:8090/v1/banks/demo/documents/hr%2Fleave.md \
  -H "$H" -H 'content-type: text/markdown' --data-binary @hr-leave.md
```

Ответ `202` — документ в очереди, индексация асинхронная. Пока он не готов,
поиск по банку его не видит; статус виден в `GET /v1/banks/demo/documents/hr%2Fleave.md`.

## Поиск

```sh
curl -s -X POST localhost:8090/v1/banks/demo/search -H "$H" \
  -H 'content-type: application/json' \
  -d '{"query":"за сколько дней надо подавать заявку на отпуск","limit":5}'
```

```json
{"bank":"demo","query":"за сколько дней надо подавать заявку на отпуск",
 "returned_tokens":99,"truncated":false,
 "items":[{"chunk_id":1,"document_key":"hr/leave.md","generation":1,
           "chunk_no":1,"heading_path":"Отпуск и командировки",
           "markdown":"...","tokens":99}]}
```

| Параметр | По умолчанию | Предел |
|---|---|---|
| `query` | — | 16 KiB и 256 токенов |
| `limit` | 8 | 50 |
| `max_tokens` | 5000 | 20000 |

`max_tokens` ограничивает суммарный размер ответа: фрагменты добавляются по
порядку релевантности, пока влезают. `truncated: true` — часть найденного не
попала в ответ.

### Поиск из CLI

```sh
export MNEMO_DATABASE_URL="postgres://mnemo@127.0.0.1:5432/mnemo"
./target/release/mnemo search "как согласуется отпуск" --bank demo --limit 5
```

CLI использует ту же функцию поиска, что и HTTP, и грузит модель на каждый
вызов (первый запуск ~1–2 s).

## Загрузка корпуса

```sh
./target/release/mnemo ingest --corpus ./corpus --db "$MNEMO_DATABASE_URL"
```

Банк по умолчанию — первый компонент пути (`corpus/<банк>/…`), файлы в корне
корпуса попадают в банк `_root`. Опции: `--bank X` (принудительный банк),
`--limit N` (сколько файлов), `--min 400 --max 800` (границы чанков в токенах).

## Эндпоинты

| Метод и путь | Что делает |
|---|---|
| `GET /health/live`, `GET /health/ready` | liveness и readiness |
| `GET /v1/status` | модель, пул соединений, обе очереди |
| `GET /openapi.json` | OpenAPI 3.1 |
| `GET/POST /v1/banks`, `DELETE /v1/banks/{bank}` | банки |
| `GET /v1/banks/{bank}/stats` | документы по статусам, токены, `oldest_pending_at` |
| `GET /v1/banks/{bank}/documents` | список документов |
| `GET/PUT/DELETE /v1/banks/{bank}/documents/{key}` | статус / загрузить / удалить |
| `POST /v1/banks/{bank}/search` | гибридный поиск |
| `GET/POST /v1/admin/keys`, `DELETE /v1/admin/keys/{id}` | выдача и отзыв ключей |

Загрузка принимает тело до 10 MiB и Markdown в UTF-8. Тот же `content_hash`
означает `200` и не трогает очередь; новый текст — `202` и новую ревизию, при
этом предыдущая остаётся видимой до готовности новой.

Ошибки машиночитаемые — `code`, `message`, `retryable`:

```json
{"error":{"code":"inference_saturated","message":"очередь inference переполнена","retryable":true}}
```

`400`/`413`/`422` — ошибка клиента, `401` — нет или отозван ключ, `403` — не
админская операция под банковским ключом, `404` — нет банка или документа,
`503` с `retryable: true` — перегрузка (ingest, inference, пул соединений).

## Тесты

```sh
cargo test
```

Юнит-тесты не требуют ни PostgreSQL, ни весов: inference подменяется
детерминированным двойником. Приёмочные тесты работают против реального
PostgreSQL и проверяют конкурентный claim, протухший lease, видимость по
`active_generation`, изоляцию банков и границы:

```sh
docker compose -f compose.test.yaml up -d --wait
MNEMO_TEST_DATABASE_URL=postgres://mnemo:mnemo@127.0.0.1:55432/mnemo_test cargo test
docker compose -f compose.test.yaml down -v
```

Без `MNEMO_TEST_DATABASE_URL` приёмочные тесты пропускаются.
