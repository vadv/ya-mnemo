-- Гибридный поиск, версия 4: relaxed-кандидаты FTS и глубина ветвей 200.
--
-- Зачем: проба `adpgc бакапа` (опечатка) давала пустой FTS — strict AND требует
-- все лексемы, — а нужный чанк стоял на dense rank 81 при candidates=50, то есть
-- не попадал в кандидаты ни одной ветви. Теперь FTS набирает кандидатов и по OR,
-- но OR-only совпадения ранжируются ниже всех точных: OR не самостоятельный
-- финальный ранк и не должен вытеснять точные совпадения.
--
-- Функция пересоздаётся целиком: меняется тело, состав колонок тот же.

drop function if exists hybrid_search(text, text, vector, integer, integer, integer, text, timestamptz);

create or replace function hybrid_search(
    p_bank        text,          -- ключ банка или NULL = все банки
    p_query       text,          -- обычный текст, синтаксис websearch_to_tsquery
    p_qvec        vector,        -- embedding запроса, 1024
    p_limit       integer default 10,
    p_rrf_k       integer default 60,   -- стартовое соглашение RRF, не константа
    p_candidates  integer default 200,  -- глубина каждой ветви до слияния
    p_path_prefix text  default NULL,   -- ключ документа начинается с этого, NULL = без фильтра
    p_since       timestamptz default NULL -- документ обновлён не раньше этого
) returns table (
    rank           integer,
    chunk_id       bigint,
    chunk_no       integer,
    bank           text,
    document_key   text,
    generation     integer,
    heading_path   text,
    tokens         integer,
    markdown       text,
    doc_status     text,
    doc_updated_at timestamptz,
    dense_rank     integer,          -- NULL: чанк нашла только FTS
    fts_rank       integer,          -- NULL: чанк нашла только dense-ветка
    score          double precision, -- RRF: 60/(60+ранг) по каждой ветви, максимум 2
    dense_cos      double precision, -- 1 - cosine distance; NULL, если чанка нет в dense-ветви
    snippet        text
) language sql stable as $$
with q as (
    select websearch_to_tsquery('simple', p_query) as tsq,
           -- лексемы запроса через OR: набор кандидатов, когда strict AND пуст.
           -- Кавычки, минус и or остаются strict: операторы нельзя терять в OR.
           case
               when p_query ~* '("|(^|\s)-|(^|\s)or(\s|$))' then null
               else to_tsquery(
                   'simple',
                   -- лексемы в кавычках: двоеточие и слэши внутри лексемы не ломают tsquery
                   (select string_agg(quote_literal(l), ' | ')
                      from unnest(tsvector_to_array(to_tsvector('simple', p_query))) l)
               )
           end as tsq_or
),
dense as (
    select c.id,
           (1 - (c.embedding <=> p_qvec))::double precision as cos,
           row_number() over (order by c.embedding <=> p_qvec, c.id)::integer as r
    from chunks c
    -- видимость = active_generation: перевариваемая ревизия не прячет предыдущую
    join documents d on d.id = c.document_id
                   and d.active_generation = c.generation
    join banks b     on b.id = d.bank_id
    where (p_bank is null or b.key = p_bank)
      and (p_path_prefix is null or d.key like p_path_prefix || '%')
      and (p_since is null or d.updated_at >= p_since)
    order by c.embedding <=> p_qvec, c.id
    limit p_candidates
),
fts as (
    select c.id,
           -- точные совпадения (AND) идут первыми, OR-only — следом
           row_number() over (
               order by (c.tsv @@ q.tsq) desc, ts_rank_cd(c.tsv, q.tsq) desc, c.id
           )::integer as r
    from chunks c
    join documents d on d.id = c.document_id
                   and d.active_generation = c.generation
    join banks b     on b.id = d.bank_id
    cross join q
    where (p_bank is null or b.key = p_bank)
      and (p_path_prefix is null or d.key like p_path_prefix || '%')
      and (p_since is null or d.updated_at >= p_since)
      and q.tsq_or::text <> ''
      and c.tsv @@ q.tsq_or
    order by (c.tsv @@ q.tsq) desc, ts_rank_cd(c.tsv, q.tsq) desc, c.id
    limit p_candidates
),
fused as (
    select coalesce(dense.id, fts.id)      as id,
           dense.r                         as dense_rank,
           dense.cos                       as dense_cos,
           fts.r                           as fts_rank,
           (coalesce(p_rrf_k / (p_rrf_k + dense.r)::numeric, 0)
         + coalesce(p_rrf_k / (p_rrf_k + fts.r)::numeric, 0))::double precision as score
    from dense full outer join fts using (id)
)
select row_number() over (order by fu.score desc, fu.id)::integer as rank,
       fu.id                        as chunk_id,
       c.chunk_no,
       b.key          as bank,
       d.key          as document_key,
       c.generation,
       c.heading_path,
       c.tokens,
       c.markdown,
       d.status       as doc_status,
       d.updated_at   as doc_updated_at,
       fu.dense_rank,
       fu.fts_rank,
       fu.score,
       fu.dense_cos,
       left(regexp_replace(c.plain, '\s+', ' ', 'g'), 300) as snippet
from fused fu
join chunks c    on c.id = fu.id
join documents d on d.id = c.document_id
                and d.active_generation = c.generation
join banks b     on b.id = d.bank_id
order by fu.score desc, fu.id
limit p_limit;
$$;
