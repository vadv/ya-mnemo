-- Метаданные документа для поиска: `summary` и производный retrieval-текст.
--
-- Зачем: документ должен находиться и по точным терминам из `key`, и по смыслу
-- короткой `summary`, не открывая чанки. Значит у документа должен быть свой
-- FTS-вектор и свой embedding — по одному на документ, а не по одному на чанк.
--
-- `retrieval` — обычная колонка, а не генерированная: генерированная колонка не
-- может ссылаться на другую генерированную, а дублировать склейку в двух местах
-- (SQL и Rust) значило бы разъехаться при первой же правке. Строку собирает Rust:
-- теги из `key` + "\n" + `summary`.
--
-- `doc_embedding` nullable: его считает воркер. До finalize колонка NULL и
-- документная dense-ветка документ не видит — это же и способ не оставить
-- embedding от прошлой ревизии: upsert новой ревизии обнуляет колонку.
--
-- Бэкфилла существующих строк нет: корпус перезагружается заново с новыми
-- метаданными, ключи сохраняются. У строк до миграции `summary` остаётся пустой.

alter table documents add column summary     text not null default '';
alter table documents add column retrieval   text not null default '';
alter table documents add column doc_embedding vector(1024);

alter table documents
  add column doc_tsv tsvector generated always as (to_tsvector('simple', retrieval)) stored;

create index documents_doc_tsv_idx on documents using gin (doc_tsv);