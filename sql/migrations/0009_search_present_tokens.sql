-- Гибридный поиск, версия 7: из strict AND выбрасываются лексемы, которых нет в банке.
--
-- Зачем: опечатка или лишнее слово гасили lexical-ветку целиком — strict AND требует
-- все лексемы запроса в одном чанке. `resolveJsRuntimeForBridge zzzqqx` не находил
-- ничего, хотя `resolveJsRuntimeForBridge` лежит в банке. Теперь AND строится по
-- лексемам, которые в банке есть; отсутствующие (опечатки, лишние слова) выбрасываются.
--
-- Проверено на стенде (копии банков llm и arenadata, 17 проб): точные запросы
-- 5/6 → 6/6 по hit@1, батарея естественных запросов 8/9 и проба arenadata не изменились.
-- Два соседних варианта отклонены по замерам: вес lexical-ветки меньше 1 роняет точные
-- запросы до 4/6; пороги «редкости» лексем (доля или число чанков) роняют батарею
-- до 5–6/9. Нормализация длины ts_rank_cd не сдвинула ни одной позиции.
--
-- Кавычки, минус и `or` в запросе остаются strict: операторы терять нельзя.
-- Сигнатура и колонки те же.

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
with toks as (
    -- Лексемы запроса и факт их наличия в банке: EXISTS упирается в GIN-индекс и
    -- останавливается на первом совпадении.
    select lex,
           exists (select 1
                     from chunks c
                     join documents d on d.id = c.document_id
                                    and d.active_generation = c.generation
                     join banks b     on b.id = d.bank_id
                    where (p_bank is null or b.key = p_bank)
                      and (p_path_prefix is null or d.key like p_path_prefix || '%')
                      and (p_since is null or d.updated_at >= p_since)
                      and c.tsv @@ to_tsquery('simple', quote_literal(lex))) as present
    from unnest(tsvector_to_array(to_tsvector('simple', p_query))) as lex
),
q as (
    select websearch_to_tsquery('simple', p_query) as tsq,
           case when p_query ~* '("|(^|\s)-|(^|\s)or(\s|$))' then null
                else (select to_tsquery('simple', coalesce(string_agg(quote_literal(lex), ' & '), ''))
                        from toks where present)
           end as tsq_present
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
           row_number() over (order by ts_rank_cd(c.tsv, coalesce(q.tsq_present, q.tsq)) desc, c.id)::integer as r
    from chunks c
    join documents d on d.id = c.document_id
                   and d.active_generation = c.generation
    join banks b     on b.id = d.bank_id
    cross join q
    where (p_bank is null or b.key = p_bank)
      and (p_path_prefix is null or d.key like p_path_prefix || '%')
      and (p_since is null or d.updated_at >= p_since)
      and coalesce(q.tsq_present, q.tsq)::text <> ''
      -- без этого предиката ветвь ранжирует ВСЕ чанки (у несовпадающих rank=0)
      and c.tsv @@ coalesce(q.tsq_present, q.tsq)
    order by ts_rank_cd(c.tsv, coalesce(q.tsq_present, q.tsq)) desc, c.id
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
