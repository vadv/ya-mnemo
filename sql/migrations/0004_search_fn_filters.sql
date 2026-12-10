-- Гибридный поиск, версия 2: к чанкам добавляется время и состояние документа,
-- а в запрос — два фильтра.
--
-- Зачем: выдача поиска раньше говорила только «что найдено», но не «когда это
-- записали». Без времени факта нельзя отличить «так и есть» от «так было
-- полгода назад», и поиск приходится перепроверять по коду. Фильтры нужны из
-- той же причины: банк хранит много проектов, и path_prefix отсекает чужие
-- подкаталоги, а since — «что появилось после прошлой сессии».
--
-- Функция пересоздаётся целиком: старая сигнатура удаляется, чтобы не осталось
-- двух перегрузок с разной колоночностью.

drop function if exists hybrid_search(text, text, vector, integer, integer, integer);
drop function if exists hybrid_search(text, text, vector, integer, integer, integer, text, timestamptz);

create or replace function hybrid_search(
    p_bank        text,          -- ключ банка или NULL = все банки
    p_query       text,          -- обычный текст, синтаксис websearch_to_tsquery
    p_qvec        vector,        -- embedding запроса, 1024
    p_limit       integer default 10,
    p_rrf_k       integer default 60,   -- стартовое соглашение RRF, не константа
    p_candidates  integer default 50,   -- глубина каждой ветви до слияния
    p_path_prefix text  default NULL,   -- ключ документа начинается с этого, NULL = без фильтра
    p_since       timestamptz default NULL -- документ обновлён не раньше этого
) returns table (
    rank         integer,
    chunk_id     bigint,
    chunk_no     integer,
    bank         text,
    document_key text,
    generation   integer,
    heading_path text,
    tokens       integer,
    markdown     text,
    doc_status   text,
    doc_updated_at timestamptz,
    dense_rank   integer,
    fts_rank     integer,
    score        numeric,
    snippet      text
) language sql stable as $$
with q as (
    select websearch_to_tsquery('simple', p_query) as tsq
),
dense as (
    select c.id,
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
           row_number() over (order by ts_rank_cd(c.tsv, q.tsq) desc, c.id)::integer as r
    from chunks c
    join documents d on d.id = c.document_id
                   and d.active_generation = c.generation
    join banks b     on b.id = d.bank_id
    cross join q
    where (p_bank is null or b.key = p_bank)
      and (p_path_prefix is null or d.key like p_path_prefix || '%')
      and (p_since is null or d.updated_at >= p_since)
      and q.tsq::text <> ''
      -- без этого предиката ветвь ранжирует ВСЕ чанки (у несовпадающих rank=0)
      and c.tsv @@ q.tsq
    order by ts_rank_cd(c.tsv, q.tsq) desc, c.id
    limit p_candidates
),
fused as (
    select coalesce(dense.id, fts.id)      as id,
           dense.r                         as dense_rank,
           fts.r                           as fts_rank,
           coalesce(p_rrf_k / (p_rrf_k + dense.r)::numeric, 0)
         + coalesce(p_rrf_k / (p_rrf_k + fts.r)::numeric, 0) as score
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
       left(regexp_replace(c.plain, '\s+', ' ', 'g'), 300) as snippet
from fused fu
join chunks c    on c.id = fu.id
join documents d on d.id = c.document_id
                and d.active_generation = c.generation
join banks b     on b.id = d.bank_id
order by fu.score desc, fu.id
limit p_limit;
$$;