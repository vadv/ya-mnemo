# Цели одинаковые для локального прогона и CI: CI вызывает `make check`.
#
# Тесты делятся на два вида: без PostgreSQL и модели (`make test`, секунды) и
# приёмочные на контейнерном PostgreSQL (`make test-db`). Первый вид проходит
# всегда; второй требует `MNEMO_TEST_DATABASE_URL`, иначе молча пропускается —
# в CI это включено через MNEMO_REQUIRE_TEST_DB=1, чтобы пропуск был падением.

DB_URL      ?= postgres://mnemo:mnemo@127.0.0.1:55432/mnemo_test
CONFIG      ?= mnemo.toml
BIN         ?= ./target/release/mnemo

.DEFAULT_GOAL := help
.PHONY: help fmt lint test test-db db-up db-down db-reset check serve key ingest search eval bench clean

help: ## список целей
	@grep -E '^[a-z-]+:.*## ' $(MAKEFILE_LIST) | awk -F':.*## ' '{printf "  %-10s %s\n", $$1, $$2}'

fmt: ## отформатировать код
	cargo fmt

lint: ## clippy со строгим режимом
	cargo clippy --all-targets -- -D warnings

test: ## юнит-тесты: без PostgreSQL и без модели
	cargo test

db-up: ## поднять тестовый PostgreSQL в контейнере
	docker compose -f compose.test.yaml up -d --wait

db-down: ## остановить тестовый PostgreSQL
	docker compose -f compose.test.yaml down

db-fresh: db-up ## пересоздать тестовую базу внутри контейнера (без локального psql)
	docker compose -f compose.test.yaml exec -T pg \
	  psql -U mnemo -d postgres -c 'drop database if exists mnemo_test'
	docker compose -f compose.test.yaml exec -T pg \
	  psql -U mnemo -d postgres -c 'create database mnemo_test'

test-db: db-up ## приёмочные тесты на контейнерном PostgreSQL
	MNEMO_TEST_DATABASE_URL=$(DB_URL) MNEMO_REQUIRE_TEST_DB=1 cargo test

check: lint test test-db ## то, что гоняет CI: lint + юнит-тесты + приёмочные

serve: ## запустить сервис
	$(BIN) serve --config $(CONFIG)

key: ## выдать админский ключ: make key SCOPE=admin|bank BANK=demo
	$(BIN) admin create-key --scope $(or $(SCOPE),admin) $(if $(BANK),--bank $(BANK))

ingest: ## загрузить корпус: make ingest CORPUS=dir
	$(BIN) ingest --corpus $(CORPUS) --db "$${MNEMO_DATABASE_URL:-postgres://127.0.0.1:5432/mnemo}"

search: ## поиск из CLI: make search Q="запрос" [BANK=demo]
	$(BIN) search "$(Q)" $(if $(BANK),--bank $(BANK)) --db "$${MNEMO_DATABASE_URL:-postgres://127.0.0.1:5432/mnemo}"

eval: ## качество поиска по разметке: make eval LABELS=file.tsv
	$(BIN) eval --labels $(LABELS) --db "$${MNEMO_DATABASE_URL:-postgres://127.0.0.1:5432/mnemo}"

bench: ## латентность и размерность на CPU
	cargo run --release -- bench

clean: ## удалить артефакты сборки
	cargo clean
	rm -rf target