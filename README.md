# ya-mnemo

База знаний для AI-агентов: загружаете Markdown, ищете обычным текстом,
получаете готовые фрагменты документа.

Один Rust-бинарь: HTTP API, очередь обработки и поиск. Единственная
инфраструктурная зависимость — PostgreSQL с pgvector. Модель BGE-M3 считается
локально на CPU: в рантайме нет ни Docker, ни Python, ни внешних API.

## Чем это отличается от grep

- **Ищет по смыслу, в том числе между языками.** Запрос «за сколько дней
  подавать заявку на отпуск» находит английский абзац про leave requests.
- **Ранжирует, а не вываливает всё.** Ответ — top-N, а не все совпадения в файле.
- **Отдаёт готовый контекст.** Каждый результат — целый Markdown-фрагмент с
  путём заголовков и числом токенов, а не строка исходника.
- **Точные термины тоже работают.** Имена параметров, метрики и коды находит
  полнотекстовый поиск (`HR_LEAVE_LEAD_TIME_DAYS`), который dense-поиск размывает.
- **Изолированные банки знаний.** Каждый банк — отдельный контекст; поиск идёт
  внутри одного банка, ключом можно ограничить доступ к одному банку.

## Что нужно

| | |
|---|---|
| ОС и архитектура | Linux x86-64 или aarch64 (macOS — только для разработки) |
| PostgreSQL | 16+, расширение **pgvector** |
| Модель | BGE-M3, ~2.2 GB на диске, CPU без GPU |
| Память | ~3 GB на процесс сервиса: веса плюс инференс; аллокатор — jemalloc |
| Сборка | Rust stable — только на этапе установки, в рантайме не нужен |

```sh
apt install postgresql-16 postgresql-16-pgvector      # Debian/Ubuntu
dnf install pgvector_pgvector16 postgresql-server     # RHEL-семейство
```

Миграции при старте сами выполняют `create extension if not exists vector`,
поэтому роли подключения нужны права на создание расширения (superuser либо
заранее созданный extension в базе). Как поднять сам кластер — за рамками
этого README: сервису нужен только доступный `database_url`.

### Модель

В официальном репозитории `BAAI/bge-m3` нет `model.safetensors` (только
`pytorch_model.bin`), а Candle читает safetensors. Берём зеркало с теми же
весами и проверяем хэши:

```sh
install -d /ya-mnemo/models/bge-m3/1_Pooling
cd /ya-mnemo/models/bge-m3
BASE=https://huggingface.co/Bylaw/BAAI-bge-m3/resolve/main
curl -L -O $BASE/config.json -O $BASE/tokenizer.json -O $BASE/model.safetensors
curl -L -o 1_Pooling/config.json $BASE/1_Pooling/config.json

sha256sum model.safetensors tokenizer.json
# 993b2248881724788dcab8c644a91dfd63584b6e5604ff2037cb5541e1e38e7e  model.safetensors
# 21106b6d7dab2952c1d496fb21d5dc9db75c28ed361a05f5020bbba27810dd08  tokenizer.json
```

## Установка

Имена юнитов, пользователя и каталогов — с одним префиксом `ya-mnemo`, чтобы
на хосте было видно, чьё это. Раскладку выбираете свою; ниже — рабочая.

```sh
curl -LO https://github.com/vadv/ya-mnemo/releases/latest/download/mnemo-0.1.0-x86_64-unknown-linux-gnu.tar.gz
sha256sum -c mnemo-0.1.0-x86_64-unknown-linux-gnu.tar.gz.sha256
tar xzf mnemo-0.1.0-x86_64-unknown-linux-gnu.tar.gz
cd mnemo-0.1.0-x86_64-unknown-linux-gnu

sudo useradd --system --no-create-home --shell /usr/sbin/nologin ya-mnemo
sudo install -d -o ya-mnemo -g ya-mnemo /ya-mnemo/bin /ya-mnemo/etc
sudo install -m 0755 mnemo /ya-mnemo/bin/mnemo
sudo install -m 0600 mnemo.toml.example /ya-mnemo/etc/mnemo.toml
sudo install -m 0644 ya-mnemo.service /etc/systemd/system/
sudo install -d -o ya-mnemo -g ya-mnemo /ya-mnemo/models/bge-m3/1_Pooling
```

Своя сборка — `cargo build --release`, Rust нужен только на этом шаге. Веса —
в `/ya-mnemo/models/bge-m3` (см. «Модель»).

Конфиг `/ya-mnemo/etc/mnemo.toml` — только пути и лимиты:

```toml
database_url = "postgres://mnemo:PASSWORD@127.0.0.1:5432/mnemo"
model_dir    = "/ya-mnemo/models/bge-m3"
cpu_threads  = 8            # по CPU quota процесса, а не по числу logical CPUs
```

`cpu_threads` в контейнере или cgroup-лимите берите из quota: Rayon заведёт
столько потоков, сколько указано, и на 4 ядрах с quota 2 сервис отберёт CPU у
соседей. Секретов в конфиге нет: API-ключи лежат хэшами в PostgreSQL.

### systemd

Юнит `ya-mnemo.service` лежит в архиве релиза и в `packaging/` репозитория —
там же `mnemo.toml.example`.

```sh
systemctl enable --now ya-mnemo
systemctl status ya-mnemo
journalctl -u ya-mnemo -f          # структурированный JSON-лог, один запрос — одна строка
```

Миграции применяются на старте. Сервис открывает порт только после самопроверки
энкодера (размерность, конечность значений, L2-норма), поэтому `Restart=on-failure`
не зациклит процесс на битых весах:

```sh
curl -sf localhost:8090/health/ready && echo готов
curl -s  localhost:8090/v1/status | jq    # модель, пул соединений, обе очереди
```

Очередь хранится в PostgreSQL, поэтому перезапуск и апгрейд бинаря не теряют
ни одного документа. Бинарь новее базы — отказ на старте с внятным сообщением:
старый сервис не тронет новую схему.

Обратный прокси терминирует TLS сам: сервис слушает `127.0.0.1:8090` и не
знает про HTTP наружу.

## Ключи

Все запросы к `/v1/...` требуют `Authorization: Bearer <ключ>`. Открыты только
`/health/*` и `/openapi.json`; без ключа и с мусорным — `401`.

Ключей два вида:

| scope | что можно |
|---|---|
| `admin` | создавать и удалять банки, выдавать и отзывать ключи, видеть все банки |
| `bank` | только свой банк: документы, поиск, статистика |

У сервиса нет ни ключа по умолчанию, ни bootstrap-переменной в окружении: первый
админский ключ выдаётся командой на машине с доступом к базе — единственный
случай, когда CLI идёт в PostgreSQL напрямую:
```sh
mnemo key create --db postgres://mnemo:…@host:5432/mnemo --scope admin --label 'первый админ'
# mnemo_8f14c2e0a7b9d3...   полный ключ: показан один раз, в базе только sha256
# key_id 3f1c...  scope admin  банк -  label первый админ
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

# то же из CLI: bank create / bank list / bank delete (удаление каскадное)
mnemo bank create demo

# ключ для этого банка
curl -s -X POST localhost:8090/v1/admin/keys -H "$ADMIN" -H 'content-type: application/json' \
  -d '{"scope":"bank","bank":"demo","label":"агент поддержки"}'

# то же из CLI
mnemo key create --bank demo --label 'агент поддержки'
mnemo key list
mnemo key revoke 33cb848c-9e4b-4dd2-bb21-7de7bd9496fc
```

Ключ работает, пока не отозван: `key revoke` ставит `revoked_at`, и следующий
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

## Пользоваться из терминала

Реквизиты CLI живут в `~/.config/mnemo/config.toml` (0600) — на машине, а не в
репозитории, и без пароля базы:

```toml
base_url = "http://127.0.0.1:8090"
api_key  = "mnemo_8f14c2e0a7b9d3..."
bank     = "demo"        # по умолчанию; любой команде его переопределить --bank
```

Порядок у каждого поля свой: флаг (`--url`, `--key`, `--bank`) → переменная
окружения (`MNEMO_BASE_URL`, `MNEMO_API_KEY`, `MNEMO_BANK`) → файл. Дальше
команды не просят ничего лишнего:

```sh
mnemo search "как настроить репликацию"   # банк и адрес подхватились из файла
mnemo key list
mnemo ingest --corpus ~/wiki
```

Ключ в файле, а не в аргументах: аргумент попадает в историю shell и в `ps aux`.
Пароль базы в этом файле не появляется вовсе — `bank`, `key`, `search` и `ingest` ходят
в API, а `--db` нужен только первому ключу. Диагностика (`check`, `bench`)
работает с моделью локально и базу не трогает.

### Команды и справка

`mnemo --help` — справка по группам; `mnemo КОМАНДА --help` — флаги и примеры;
`mnemo --version` — версия.

| Группа | Команды | Зачем |
|---|---|---|
| Повседневные | `serve` | HTTP-сервис: API, очередь, поиск |
| | `ingest` | загрузить корпус Markdown |
| | `search` | поиск по смыслу |
| | `install-ext` | pi-расширение в репозитории: файлы, ключ, конфиг |
| Управление | `bank` | банки: `list`, `create`, `delete` |
| | `key` | API-ключи: `list`, `create`, `revoke` |
| Диагностика | `check` | инварианты модели |
| | `bench` | латентность кодирования на CPU |

`--json` (`search`, `bank list`, `key list`, `check`, `bench`, `ingest`) — машинный
вывод: данные в stdout, прогресс и подсказки в stderr. Цвет включается только в TTY:
`NO_COLOR` или `--no-color` выключают, `--color` форсирует. Коды возврата: 0 — успех,
1 — ошибка, 2 — неверное использование (неизвестный флаг или команда), 3 — провал
инвариантов `check`.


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

# summary обязательна: короткая выжимка, по которой документ ищут, когда в
# тексте нет ни одного термина запроса.
jq -n --arg s 'Отпуск по HR: сроки, согласование, параметр HR_LEAVE_LEAD_TIME_DAYS' \
      --rawfile t hr-leave.md '{summary: $s, text: $t}' > hr-leave.json

curl -s -X PUT localhost:8090/v1/banks/demo/documents/hr%2Fleave.md \
  -H "$H" -H 'content-type: application/json' --data-binary @hr-leave.json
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
 "returned_tokens":99,"truncated":false,"weak":false,"doc_count":1,
 "matched_terms":["дней","за","заявку","отпуск","подать","сколько"],
 "items":[{"chunk_id":1,"document_key":"hr/leave.md","generation":1,
           "chunk_no":1,"heading_path":"",
           "markdown":"# Отпуск и командировки\n\nЗаявка на отпуск...","tokens":99,
           "score":1.967,"dense_cos":0.71,"dense_rank":1,"fts_rank":1,
           "matched_by":"both"}]}
```

`returned_tokens` — сколько токенов результата ушло в контекст, `truncated` —
обрезали ли по бюджету. `weak` — точных совпадений нет: лексика молчит и лучший
`dense_cos` ниже порога `weak_cos`, то есть это просто ближайшие чанки.
`matched_terms` — какие лексемы запроса вообще есть в банке: strict-AND оставляет
только их, поэтому `["заявку"]` на запросе про отпуск говорит, что ответа в банке
нет, — а `weak` при этом остаётся `false`, потому что слово формально совпало.

В выдаче один элемент на документ: дубли одного файла тратят контекст, не
добавляя источников. `score` документа — сумма двух слагаемых RRF, по одному на
ветку: `chunk_rank` (позиция лучшего чанка) и `metadata_rank` (ранг документа
по `key` + `summary`). `matched_by` показывает происхождение, а не приоритет:
`chunk` — совпал текст, `key_summary` — только `key` или выжимка, `both` — и то
и другое. У каждого элемента остаются `dense_cos` и ранги по чанковым ветвям.
`heading_path` — breadcrumb заголовков: пустой у
чанка, который начинается с `h1`, потому что этот заголовок уже в теле чанка
и дублировать его в breadcrumb значит раздувать term frequency в FTS.

Запрос может быть на любом языке, а корпус — на другом: BGE-M3 считает
cross-lingual векторы, поэтому «отпуск» находит абзац про leave requests.

### Весь найденный документ

В результате поиска — слайс и `document_key`. Целиком документ берётся той же
ручкой, что и его статус:

```sh
curl -s localhost:8090/v1/banks/demo/documents/hr%2Fleave.md -H "$H" | jq -r .markdown
```

В ответе — `markdown` целиком, `status`, `generation`, `active_generation`,
число чанков и токенов, `last_error` для упавших. `markdown` — последняя
загруженная ревизия: пока новая обрабатывается, поиск может показывать
предыдущую, и это видно по `generation` против `active_generation`.

### Что изменилось за период

Список документов отдаётся последними изменениями сверху и умеет срез по
времени: у первой версии `created_at` совпадает с `updated_at`, поэтому один
фильтр покрывает и «загруженные за период», и «изменённые за период».

```sh
# всё, что менялось в декабре
curl -s 'localhost:8090/v1/banks/demo/documents?since=2026-12-01&before=2027-01-01' -H "$H"
```

```json
{"documents":[{"bank":"demo","key":"hr/leave.md","status":"ready","generation":1,
               "active_generation":1,"bytes":542,"attempts":1,"last_error":null,
               "created_at":"2026-12-10T12:11:07Z","updated_at":"2026-12-10T12:11:09Z"}]}
```

Дата принимается и как `ГГГГ-ММ-ДД` (полночь UTC), и как RFC3339. История
ревизий не хранится: наложения обновлений не разбираются, нужен только факт
изменения в период.

### Поиск из CLI

```sh
mnemo search "как согласуется отпуск" --bank demo --limit 5
```

CLI ходит через сервис — та же функция поиска, что и у HTTP; веса модели на
машине пользователя не нужны. Адрес и ключ — из `~/.config/mnemo/config.toml`
или `--url/--key`. Флаг `--json` отдаёт ответ сервиса как есть — для скриптов и `jq`.

## Загрузка корпуса

```sh
mnemo ingest --corpus /srv/corpus
```

Банк по умолчанию — из конфига (`bank`) или первый компонент пути
(`corpus/<банк>/…`); файл в корне корпуса без банка — ошибка. Опции: `--bank X` (банк для всех файлов),
`--limit N` (сколько файлов). Границы чанков задаёт конфиг сервиса (`min_tokens`,
`max_tokens`).
Прогресс `[i/N]` идёт в stderr, `--json` — итоговая сводка объектом.
Банки создаются заранее админским ключом: `mnemo bank create <имя>`.

## Эндпоинты

| Метод и путь | Что делает |
|---|---|
| `GET /health/live`, `GET /health/ready` | liveness и readiness, без ключа |
| `GET /openapi.json` | OpenAPI 3.1, без ключа |
| `GET /v1/status` | модель, пул соединений, обе очереди |
| `GET/POST /v1/banks`, `DELETE /v1/banks/{bank}` | банки, только админ |
| `GET /v1/banks/{bank}/stats` | документы по статусам, токены, `oldest_pending_at` |
| `GET /v1/banks/{bank}/documents` | список документов, последние изменения сверху, `?since=&before=&status=&limit=` |
| `GET/PUT/DELETE /v1/banks/{bank}/documents/{key}` | статус и текст / загрузить / удалить |
| `POST /v1/banks/{bank}/search` | гибридный поиск; `path_prefix`, `since`, `limit`, `max_tokens`. В каждом попадании — документ, чанк, раздел, `status`, `updated_at`, `score`, `dense_cos` и ранги по ветвям; в корне — `doc_count` и `weak` |
| `GET /v1/banks/{bank}/outline/{key}` | заголовки документа с номерами чанков: чтобы открыть раздел, а не весь файл |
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

## Что смотреть в эксплуатации

`GET /v1/status` — единственная ручка, которую стоит завести на мониторинг:

- `postgres_queue.pending` и `oldest_pending_at` — растёт очередь: инференс
  не успевает, поднимайте `cpu_threads` или режьте корпус крупнее;
- `postgres_queue.failed` — документы, исчерпавшие попытки; причина в
  `last_error` документа;
- `inference_queue.depth` — глубина очереди encode; держится ненулевой
  постоянно, значит инференс — узкое место;
- `db_pool.in_use` против `db_pool.max` — пул у лимита.

Процесс использует jemalloc: `dirty_decay_ms`/`muzzy_decay_ms` по 30 с и
фоновый тред возврата страниц, поэтому освобождённые веса и буферы уходят ОС,
а не оседают в куче. Конфиг вшит компиляцией (`.cargo/config.toml`), в
рантайме не задаётся.
## Подключение агента pi

В `pi-extension/` — расширение для pi: поиск, выкачка документа, список
изменений за период и загрузка, плюс навык, говорящий модели, когда в базу обращаться.
Ставится одной командой **внутрь чужого репозитория**:

```sh
mnemo install-ext --bank chatops                 # из корня проекта
mnemo install-ext ~/Projects/chat --bank chatops # или из любого каталога
```

Если `.pi/mnemo.json` уже есть, обновляются только файлы: банк и ключ берутся
из него, конфиг CLI не участвует. Ключ перевыпускается и банк меняется только
с явным `--bank` — тогда нужен ключ банка или админ-ключ в конфиге CLI
(`~/.config/mnemo/config.toml`, env, `--url/--key`); админ-ключ сам создаст банк
и выдаст ключ, но в репозиторий не пишется.

Файлы расширения зашиты в бинарник; конфиг пишется с правами 600 и добавляется
в `.gitignore`.
Ничего в `~/.pi` и `~/.agents` не трогается. **Повторный запуск — это обновление**:
файлы расширения и навыка перезаписываются, валидный `.pi/mnemo.json` с тем же
банком сохраняется (новый ключ не выдаётся), банк с тем же именем не создаётся
заново. После обновления перезапусти pi в проекте. Почему ключ не в переменных окружения —
в `pi-extension/README.md`.

## Тесты

Всё, что гоняется локально, гоняется и в CI — теми же целями `make`:

```sh
make help          # список целей
make check         # lint + юнит-тесты + приёмочные на контейнерном PostgreSQL
```

Юнит-тесты не требуют ни PostgreSQL, ни весов: inference подменяется
детерминированным двойником.

```sh
make test          # юнит-тесты, секунды
make db-up         # тестовый PostgreSQL в контейнере (порт 55432)
make test-db       # приёмочные: конкурентный claim, протухший lease, видимость
                   # по active_generation, изоляция банков, auth, границы
make db-fresh      # пересоздать тестовую базу
```

Без `MNEMO_TEST_DATABASE_URL` приёмочные тесты пропускаются, а в CI выставлен
`MNEMO_REQUIRE_TEST_DB=1`: пропуск без базы там — падение, а не зелёный прогон,
который ничего не проверил.