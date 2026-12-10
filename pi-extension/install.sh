#!/bin/sh
# Ставит расширение и навык mnemo ВНУТРИ текущего репозитория — ничего в ~/.pi
# и ~/.agents не трогает. Запускать из корня проекта (или из его подкаталога):
#
#   sh /path/to/ya-mnemo/pi-extension/install.sh [ИМЯ_БАНКА]
#
# Ключ и адрес этот скрипт не знает и не пишет: их класть в .pi/mnemo.json
# вручную, потому что скрипт не должен видеть секрет.
set -e

src=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
repo=$(git rev-parse --show-toplevel 2>/dev/null || pwd)
bank=${1:-}

mkdir -p "$repo/.pi/extensions/mnemo" "$repo/.agents/skills/mnemo"
cp "$src/index.ts" "$repo/.pi/extensions/mnemo/index.ts"
cp "$src/SKILL.md" "$repo/.agents/skills/mnemo/SKILL.md"

if [ ! -f "$repo/.pi/mnemo.json" ]; then
	if [ -n "$bank" ]; then
		printf '{\n  "baseUrl": "http://127.0.0.1:8090",\n  "apiKey": "mnemo_…",\n  "bank": "%s"\n}\n' "$bank" \
			> "$repo/.pi/mnemo.json"
	else
		printf '{\n  "baseUrl": "http://127.0.0.1:8090",\n  "apiKey": "mnemo_…",\n  "bank": "УКАЖИ_БАНК"\n}\n' \
			> "$repo/.pi/mnemo.json"
	fi
	chmod 600 "$repo/.pi/mnemo.json"
	echo "создан $repo/.pi/mnemo.json — впиши в него адрес, ключ и банк"
else
	echo "$repo/.pi/mnemo.json уже есть — не тронут"
fi

cat <<EOF

Установлено в $repo:
  .pi/extensions/mnemo/index.ts   — инструменты mnemo_search/get/list/put
  .agents/skills/mnemo/SKILL.md   — навык: когда в базу обращаться

Дальше:
  1. впиши в $repo/.pi/mnemo.json адрес сервиса, ключ и банк проекта;
  2. проверь, что репозиторий доверенный — pi грузит .pi/extensions только после
     этого (в интерактиве предложит доверие при старте);
  3. проверь: pi -p "mnemo_list, limit=2"

Ключ выдаётся на машине с доступом к базе и показывается один раз:
  mnemo admin create-key --scope bank --bank ИМЯ_БАНКА --label pi-agent

Не коммить .pi/mnemo.json, если вписал в него ключ: банк и адрес можно, ключ — нет.
EOF