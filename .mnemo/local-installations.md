# Локальные установки mnemo: CLI в PATH и обновление навыков Pi на Mac
Status: in-progress
Updated: 2026-12-22

## Где установлено

Исходники: `~/Projects/ya-mnemo`, ветка `main` репозитория `vadv/ya-mnemo`. Один CLI для пользователя: `~/.local/bin/mnemo`. Каталог уже есть в `PATH` zsh. Это копия `target/release/mnemo`, а не ссылка на `target`: `cargo clean` не должен ломать команду.

Проекты Pi на этом компьютере (проверено 22 декабря): `~/Projects/Arenadata`, `~/Projects/Kronika`, `~/Projects/chat`, `~/Projects/llm`, `~/Projects/llm-router`, `~/Projects/ya-mnemo`. В каждом свой `.pi/mnemo.json` с адресом, банком и ключом. Содержимое конфигов не печатать, не копировать между проектами и не коммитить. Глобальной установки расширения в `~/.pi` не требуется.

## 1. Обновить CLI

Сначала проверить `git status --short` и сохранить свои изменения. Для обновления с GitHub в чистом `main` выполнить `git pull --ff-only origin main`. На этом Mac SSH-ключ хоста GitHub не был известен; если SSH недоступен, с авторизованным `gh` можно вместо этого выполнить `git -c credential.helper= -c 'credential.helper=!gh auth git-credential' pull --ff-only https://github.com/vadv/ya-mnemo.git main`. Не отключать проверку SSH.

```sh
(
  set -eu
  cd "$HOME/Projects/ya-mnemo"
  cargo fmt --check
  cargo clippy --locked --all-targets -- -D warnings
  cargo test --locked
  node --test pi-extension/search.test.mjs
  cargo build --release --locked
  mkdir -p "$HOME/.local/bin"
  bin="$HOME/.local/bin/mnemo"
  tmp=$(mktemp "$bin.XXXXXX")
  trap 'rm -f "$tmp"' EXIT
  install -m 755 target/release/mnemo "$tmp"
  "$tmp" ui --help
  mv -f "$tmp" "$bin"
  cmp target/release/mnemo "$bin"
)
command -v mnemo
mnemo --version
```

Номер версии пакета может не меняться между сборками: проверять именно `cmp` и наличие `mnemo ui --help`. Клиентский бинарник содержит и UI, и файлы Pi. Замена одного бинарника **не обновляет** уже разложенные в проектах копии.

## 2. Обновить существующие установки Pi

Сначала сверить список каталогов с фактическими `.pi/mnemo.json`. Проверить локальные правки и сохранить отдельно изменённые файлы навыка и расширения. `install-ext` их перезапишет. Если конфиг отсутствует или не разбирается, остановиться: команда может перейти к созданию новой установки. Для обновления использовать только позиционный каталог, **без `--bank`/`-b`**, без передачи ключа. С валидным существующим конфигом это файловое обновление, без выпуска ключа и переключения банка.

```sh
(
  set -eu
  cd "$HOME/Projects/ya-mnemo"
  for name in Arenadata Kronika chat llm llm-router ya-mnemo; do
    dir="$HOME/Projects/$name"
    cfg="$dir/.pi/mnemo.json"
    node -e 'try { const c=JSON.parse(require("node:fs").readFileSync(process.argv[1],"utf8")); if ([c.bank,c.baseUrl,c.apiKey].every(v=>typeof v==="string" && v.trim())) process.exit(0) } catch {} process.exit(1)' "$cfg" || { echo "Проверьте $cfg" >&2; exit 1; }
    before=$(cksum < "$cfg")
    "$HOME/.local/bin/mnemo" install-ext "$dir"
    test "$before" = "$(cksum < "$cfg")"
    cmp pi-extension/index.ts "$dir/.pi/extensions/mnemo/index.ts"
    cmp pi-extension/search.ts "$dir/.pi/extensions/mnemo/search.ts"
    cmp pi-extension/SKILL.md "$dir/.agents/skills/mnemo/SKILL.md"
  done
)
```

## 3. Активировать и проверить

В открытых сессиях Pi выполнить `/reload` либо перезапустить Pi. Новые сессии подхватят файлы при запуске. В каждом проекте проверить `mnemo_list` и `mnemo_search`. Для просмотра банка из каталога проекта запустить `mnemo ui`, остановить Ctrl+C. Обычный CLI и `ui` выбирают настройки по-разному: без явных URL и ключа именно `ui` читает проектный `.pi/mnemo.json`. Не публиковать одноразовую ссылку.

Это локальное обновление, без перезапуска сервиса, миграций БД, ротации ключей и выпуска тега.