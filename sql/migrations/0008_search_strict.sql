-- Гибридный поиск, версия 6: откат OR-релаксации FTS (версия 4 из 0006).
--
-- Зачем: версия 4 давала OR-only совпадениям полный вклад в RRF. Чанки, набравшие
-- только общие слова запроса («обновления», «падали», «почему»), обгоняли чанк с
-- dense_rank = 1. На банке llm (48 документов, 367 чанков) hit@1 упал с 6/8 до 3/8,
-- hit@3 с 8/8 до 3/8; два запроса выпадали из выдачи целиком. На arenadata пользы
-- не было: Recall@5/20 и nDCG@10 не изменились. Это ровно то, от чего предупреждал
-- план architecture.md: «OR не является самостоятельным финальным ranking».
--
-- Возвращается strict AND. Сигналы (0005), вес heading_path и лимит чанков на
-- документ (0007) остаются: они не трогают слияние веток.
--
-- Функция пересоздаётся целиком: меняется тело, сигнатура и колонки те же.

alter table chunks
    alter column tsv set expression as (
        setweight(to_tsvector('simple', heading_path), 'B')
        || setweight(to_tsvector('simple', plain), 'C')
    );

drop function if exists hybrid_search(text, text, vector, integer, integer, integer, text, timestamptz);

create or replace function hybrid_search(
    p_bank        text,          -- ключ банка или NULL = все банки
    p_query       text,          -- обычный текст, синтаксис websearch_to_tsquery
    p_qvec        vector,        -- embedding запроса, 1024
    p_limit       integer default 10,
    p_rrf_k       integer default 60,   -- стартовое соглашение RRF, не константа
    p_candidates  integer default 200,  -- глубина каждой ветви до слияния
    p_path_prefix text  default NULL,   -- ключ документа начинается с этого, NULL = без фильтра
    p_since       timestamptz default NULL, -- документ обновлён не раньше этого
    p_max_per_doc integer default 2     -- сколько чанков одного документа может стоять вверху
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
    select websearch_to_tsquery('simple', p_query) as tsq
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
           dense.cos                       as dense_cos,
           fts.r                           as fts_rank,
           (coalesce(p_rrf_k / (p_rrf_k + dense.r)::numeric, 0)
         + coalesce(p_rrf_k / (p_rrf_k + fts.r)::numeric, 0))::double precision as score
    from dense full outer join fts using (id)
),
ranked as (
    select fu.id, fu.dense_rank, fu.dense_cos, fu.fts_rank, fu.score,
           c.chunk_no, b.key as bank, d.key as document_key, c.generation,
           c.heading_path, c.tokens, c.markdown, c.plain,
           d.status as doc_status, d.updated_at as doc_updated_at,
           -- место чанка среди чанков своего документа
           row_number() over (partition by d.key order by fu.score desc, fu.id) as doc_rn
    from fused fu
    join chunks c    on c.id = fu.id
    join documents d on d.id = c.document_id
                    and d.active_generation = c.generation
    join banks b     on b.id = d.bank_id
)
select row_number() over (
           order by (doc_rn <= p_max_per_doc) desc, score desc, id
       )::integer as rank,
       id as chunk_id,
       chunk_no,
       bank,
       document_key,
       generation,
       heading_path,
       tokens,
       markdown,
       doc_status,
       doc_updated_at,
       dense_rank,
       fts_rank,
       score,
       dense_cos,
       left(regexp_replace(plain, '\s+', ' ', 'g'), 300) as snippet
from ranked
-- Чанки сверх лимита документа не выбрасываются, а уходят в хвост выдачи.
order by (doc_rn <= p_max_per_doc) desc, score desc, id
limit p_limit;
$$;
