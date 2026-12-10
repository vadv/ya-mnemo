-- Начальная схема: банки, документы, чанки.
-- bank_id — логическая изоляция контекста, не система безопасности.

create extension if not exists vector;

create table banks (
  id          bigint generated always as identity primary key,
  key         text not null unique,
  created_at  timestamptz not null default now()
);

create table documents (
  id                   bigint generated always as identity primary key,
  bank_id              bigint not null references banks (id) on delete cascade,
  key                  text not null,
  markdown             text not null,
  title                text not null default '',
  bytes                integer not null,
  content_hash         text not null,
  -- generation — последняя загруженная ревизия;
  -- active_generation — ревизия, видимая поиску. Пока новая обрабатывается,
  -- active_generation продолжает указывать на предыдущую готовую.
  generation           integer not null default 1,
  active_generation    integer,
  status               text not null default 'pending',
  attempts             integer not null default 0,
  next_attempt_at      timestamptz not null default now(),
  claim_id             uuid,
  lease_until          timestamptz,
  processing_started_at timestamptz,
  last_error           text,
  created_at           timestamptz not null default now(),
  updated_at           timestamptz not null default now(),
  processed_at         timestamptz,
  unique (bank_id, key),
  constraint documents_status_check
    check (status in ('pending', 'processing', 'ready', 'failed')),
  constraint documents_generation_check check (generation > 0),
  constraint documents_active_check
    check (active_generation is null or active_generation <= generation)
);

create table chunks (
  id           bigint generated always as identity primary key,
  document_id  bigint not null references documents (id) on delete cascade,
  -- денормализация: фильтр банка применяется в обеих ветвях поиска без join
  bank_id      bigint not null references banks (id) on delete cascade,
  generation   integer not null,
  chunk_no     integer not null,
  heading_path text not null default '',
  markdown     text not null,   -- исходный markdown-слайс + breadcrumb
  plain        text not null,   -- текст без разметки, только для FTS
  tokens       integer not null,
  tsv          tsvector generated always as (to_tsvector('simple', plain)) stored,
  embedding    vector(1024) not null,
  unique (document_id, generation, chunk_no)
);

-- Очередь: выборка доступных кандидатов по (next_attempt_at, id).
create index documents_queue_idx on documents (status, next_attempt_at, id);
create index documents_bank_idx on documents (bank_id, status);
create index documents_lease_idx on documents (lease_until) where lease_until is not null;

-- Видимость для поиска: только чанки активной ревизии.
create index chunks_active_idx on chunks (bank_id, document_id, generation);
create index chunks_tsv_idx on chunks using gin (tsv);