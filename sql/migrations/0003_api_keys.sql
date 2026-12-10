-- Ключи API (§10 architecture.md «Аутентификация и права»).
--
-- Полный ключ не хранится нигде: только sha256 и первые 8 символов для
-- списка и логов. sha256, а не KDF: ключ — 256 бит случайности, перебор
-- невозможен, а argon2 на каждый запрос отнял бы CPU, которого в сервисе
-- дефицит (инференс на CPU).
--
-- Отзыв — это revoked_at, а не удаление строки: иначе теряется связь
-- «кто обращался» в истории.

create table if not exists api_keys (
  id           uuid primary key default gen_random_uuid(),
  prefix       text not null,                    -- первые 8 символов полного ключа
  hash         bytea not null unique,            -- sha256 от полного ключа
  scope        text not null check (scope in ('admin','bank')),
  bank_id      bigint references banks(id) on delete cascade,  -- null у admin
  label        text not null default '',         -- для человека: «агент поддержки»
  created_at   timestamptz not null default now(),
  last_used_at timestamptz,
  revoked_at   timestamptz,
  -- У банковского ключа банк обязателен, у админского — запрещён.
  constraint api_keys_scope_bank_consistent check (
    (scope = 'admin' and bank_id is null) or (scope = 'bank' and bank_id is not null)
  )
);

-- Проверка ключа на каждый запрос: уникальный индекс по хэшу закрывает и поиск,
-- и защиту от двух одинаковых ключей.
create unique index if not exists api_keys_hash_idx on api_keys (hash);

-- «Кто пользовался»: список ключей банка и разбор инцидента.
create index if not exists api_keys_bank_idx on api_keys (bank_id, scope);