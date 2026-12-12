-- Гибридный поиск, версия 10: у ветки по документу появляется порог близости.
--
-- Зачем: dense-нога документной ветки (`md_dense`) порога не имела, поэтому в
-- метаданные попадал КАЖДЫЙ документ банка, а не только близкий к запросу. С k=60 в
-- обоих слагаемых это переворачивало выдачу: документ, единственный совпавший по
-- выжимке, получал 60/(60+1) = 0.984, а 31 документ, не совпавший ничем, набирал
-- 1.6–1.9 из двух «слабых» слагаемых. Замер: токен только в одной выжимке —
-- ожидаемый документ на 32 месте из 48, а не на первом.
--
-- Порог 0.5 — тот же, что у `weak_cos` по умолчанию: если документ не близок настолько,
-- чтобы выдача считалась полной, он не получает слагаемого метаданных. Точное совпадение
-- по FTS (`md_fts`) порог не проходит: термин либо есть в банке, либо нет.
--
-- Ниже — описание версии 9 (0012); оно описывает ту же функцию.
-- Зачем: релаксация из 0009 оставляет в strict-AND только лексемы, которые есть
-- в банке, поэтому запрос «как варить рамен» lexical-совпадает по одному `как`
-- (66 чанков) и `weak` не срабатывает: агенту выдача выглядит ответом. Снаружи
-- этого не было видно — зналось только «FTS сработало или нет». Список сработавших
-- лексем говорит прямо: «сработало только `как`» — ответа в банке нет.
--
-- Значение одинаково у всех строк выдачи: это свойство запроса, а не чанка.
-- Пустой список — ни одна лексема запроса в банке не найдена (dense-ветка
-- притянула ближайшие чанки). Если выдачи нет вовсе, строки неоткуда взять, и
-- список пуст — но тогда и `found: 0` уже говорит сам за себя.
--
-- Ниже — описание версии 8 (0011); ранжирование она не меняет.
-- короткой `summary`, не открывая чанки. Поэтому появляется вторая ветка — по
-- `documents.doc_tsv` и `documents.doc_embedding`, — и выдача схлопывается до
-- одного элемента на `key`: дубли одного документа тратят контекст модели, не
-- добавляя источников.
--
-- Ранги ветвей раздельные, и каждое слагаемое RRF равно нулю, когда ветка
-- документ не нашла:
--
--     chunk_rank     — позиция лучшего чанка документа в чанковой выдаче;
--     metadata_rank  — ранг документа в выдаче по `key + summary`;
--     score          = k/(k+chunk_rank) + k/(k+metadata_rank),  k = 60.
--
-- `p_max_per_doc` убран: при одном элементе на документ «сколько чанков документа
-- может стоять вверху» вопрос без предмета.
--
-- `shortcut: k одинаково в обоих слагаемых, поэтому совпадение по key/summary на
-- первом месте (~0.98) обгоняет лучший чанк на пятом (~0.92); вес крутится после
-- реализации, по замерам на пробах.
--
-- Чанк, который возвращается:
--   * документ найден по чанкам — чанк с максимальным chunk score;
--   * документ найден только по `key`/`summary` — cosine запроса по чанкам этого
--     документа, максимум, при равенстве меньший `chunk_no`. Это отдельный
--     пересчёт: в этой ветке чанковой выдачи нет.
--
-- `matched_by` не выбирает победителя, а показывает происхождение: `chunk`,
-- `key_summary` или `both`.
--
-- Проверка «термин есть в банке» (`toks`) смотрит и в чанки, и в `doc_tsv`:
-- иначе термин из одной только `summary` выбрасывался бы из strict-AND, и
-- документ, который нужно было найти по выжимке, не находился бы.

-- Сигнатура — та, что создала 0011. У 0009 был лишний параметр `p_max_per_doc`,
-- и старая подпись здесь ничего не удалит: `create or replace` на изменённом
-- наборе OUT-колонок падает.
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
    matched_by     text,             -- chunk | key_summary | both
    score          double precision, -- k/(k+chunk_rank) + k/(k+metadata_rank), максимум 2
    dense_rank     integer,          -- NULL: чанк нашла только FTS
    fts_rank       integer,          -- NULL: чанк нашла только dense-ветка
    dense_cos      double precision, -- 1 - cosine distance; NULL, если чанка нет в dense-ветви
    snippet        text,
    matched_terms  text[]            -- лексемы запроса, которые есть в банке; одинаково у всех строк
) language sql stable as $$
with toks as (
    -- Лексемы запроса и факт их наличия в банке: EXISTS упирается в GIN-индекс и
    -- останавливается на первом совпадении. Проверяются и чанки, и `doc_tsv`:
    -- термин, которого нет ни в одном чанке, но есть в выжимке, терять нельзя.
    select lex,
           exists (select 1
                     from chunks c
                     join documents d on d.id = c.document_id
                                    and d.active_generation = c.generation
                     join banks b     on b.id = d.bank_id
                    where (p_bank is null or b.key = p_bank)
                      and (p_path_prefix is null or d.key like p_path_prefix || '%')
                      and (p_since is null or d.updated_at >= p_since)
                      and c.tsv @@ to_tsquery('simple', quote_literal(lex)))
        or exists (select 1
                     from documents d
                     join banks b on b.id = d.bank_id
                    where (p_bank is null or b.key = p_bank)
                      and (p_path_prefix is null or d.key like p_path_prefix || '%')
                      and (p_since is null or d.updated_at >= p_since)
                      and d.active_generation is not null
                      and d.doc_tsv @@ to_tsquery('simple', quote_literal(lex))) as present
    from unnest(tsvector_to_array(to_tsvector('simple', p_query))) as lex
),
q as (
    select websearch_to_tsquery('simple', p_query) as tsq,
           case when p_query ~* '("|(^|\s)-|(^|\s)or(\s|$))' then null
                else (select to_tsquery('simple', coalesce(string_agg(quote_literal(lex), ' & '), ''))
                        from toks where present)
           end as tsq_present
),
terms as (
    -- Список для наружу: тот же `present`, что уже посчитан в `toks`, без
    -- повторного опроса GIN.
    select coalesce(array_agg(lex ORDER BY lex) FILTER (WHERE present), '{}')::text[] as matched
    from toks
),
-- ───────────────────────────── ветка по чанкам ─────────────────────────────
dense as (
    select c.id, c.document_id,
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
    select c.id, c.document_id,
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
chunk_fused as (
    select coalesce(dense.id, fts.id)              as id,
           coalesce(dense.document_id, fts.document_id) as document_id,
           dense.r                                 as dense_rank,
           dense.cos                               as dense_cos,
           fts.r                                   as fts_rank,
           (coalesce(p_rrf_k / (p_rrf_k + dense.r)::numeric, 0)
         + coalesce(p_rrf_k / (p_rrf_k + fts.r)::numeric, 0))::double precision as score
    from dense full outer join fts using (id)
),
-- Позиция лучшего чанка документа в чанковой выдаче — это и есть chunk_rank.
chunk_ranked as (
    select id, document_id, dense_rank, dense_cos, fts_rank, score,
           row_number() over (order by score desc, id)::integer as r
    from chunk_fused
),
chunk_docs as (
    select document_id, min(r) as chunk_rank
    from chunk_ranked
    group by document_id
),
best_chunk as (
    select distinct on (document_id)
           document_id, id as chunk_id, dense_rank, fts_rank, dense_cos
    from chunk_ranked
    order by document_id, score desc, id
),
-- ─────────────────────────── ветка по документу ────────────────────────────
md_dense as (
    select d.id as document_id,
           row_number() over (order by d.doc_embedding <=> p_qvec, d.id)::integer as r
    from documents d
    join banks b on b.id = d.bank_id
    where (p_bank is null or b.key = p_bank)
      and (p_path_prefix is null or d.key like p_path_prefix || '%')
      and (p_since is null or d.updated_at >= p_since)
      -- без готовой ревизии показывать документ нечем: чанков нет
      and d.active_generation is not null
      and d.doc_embedding is not null
      -- shortcut: порог зашит в тело функции, а не в параметр: параметр требует новой
      -- подписи, а значение ещё не раскатано по замерам. Раскатать вместе с p_rrf_k,
      -- когда эти числа пойдут наружу.
      and (d.doc_embedding <=> p_qvec) < 0.5
    order by d.doc_embedding <=> p_qvec, d.id
    limit p_candidates
),
md_fts as (
    select d.id as document_id,
           row_number() over (order by ts_rank_cd(d.doc_tsv, coalesce(q.tsq_present, q.tsq)) desc, d.id)::integer as r
    from documents d
    join banks b on b.id = d.bank_id
    cross join q
    where (p_bank is null or b.key = p_bank)
      and (p_path_prefix is null or d.key like p_path_prefix || '%')
      and (p_since is null or d.updated_at >= p_since)
      and d.active_generation is not null
      and coalesce(q.tsq_present, q.tsq)::text <> ''
      and d.doc_tsv @@ coalesce(q.tsq_present, q.tsq)
    order by ts_rank_cd(d.doc_tsv, coalesce(q.tsq_present, q.tsq)) desc, d.id
    limit p_candidates
),
md_fused as (
    select coalesce(md_dense.document_id, md_fts.document_id) as document_id,
           (coalesce(p_rrf_k / (p_rrf_k + md_dense.r)::numeric, 0)
         + coalesce(p_rrf_k / (p_rrf_k + md_fts.r)::numeric, 0))::double precision as score
    from md_dense full outer join md_fts using (document_id)
),
md_ranked as (
    select document_id,
           row_number() over (order by score desc, document_id)::integer as metadata_rank
    from md_fused
),
docs as (
    select coalesce(cd.document_id, mr.document_id) as document_id,
           (coalesce(p_rrf_k / (p_rrf_k + cd.chunk_rank)::numeric, 0)
         + coalesce(p_rrf_k / (p_rrf_k + mr.metadata_rank)::numeric, 0))::double precision as score,
           case when cd.document_id is not null and mr.document_id is not null then 'both'
                when cd.document_id is not null then 'chunk'
                else 'key_summary'
           end as matched_by
    from chunk_docs cd full outer join md_ranked mr using (document_id)
),
-- Один элемент на документ: чанк из чанковой ветки, а для совпадения только по
-- метаданным — ближайший чанк документа по cosine.
chosen as (
    select doc.document_id, doc.score, doc.matched_by,
           bc.chunk_id, bc.dense_rank, bc.fts_rank, bc.dense_cos
    from docs doc
    join best_chunk bc on bc.document_id = doc.document_id
    where doc.matched_by <> 'key_summary'
  union all
    select doc.document_id, doc.score, doc.matched_by,
           m.chunk_id, null::integer as dense_rank, null::integer as fts_rank, m.dense_cos
    from docs doc
    cross join lateral (
        select c.id as chunk_id,
               (1 - (c.embedding <=> p_qvec))::double precision as dense_cos
        from chunks c
        where c.document_id = doc.document_id
          and c.generation = (select d.active_generation from documents d where d.id = doc.document_id)
        order by c.embedding <=> p_qvec, c.chunk_no
        limit 1
    ) m
    where doc.matched_by = 'key_summary'
)
select row_number() over (order by doc.score desc, d.key)::integer as rank,
       c.id                as chunk_id,
       c.chunk_no,
       b.key               as bank,
       d.key               as document_key,
       c.generation,
       c.heading_path,
       c.tokens,
       c.markdown,
       d.status            as doc_status,
       d.updated_at        as doc_updated_at,
       doc.matched_by,
       doc.score,
       doc.dense_rank,
       doc.fts_rank,
       doc.dense_cos,
       left(regexp_replace(c.plain, '\s+', ' ', 'g'), 300) as snippet,
       (select matched from terms) as matched_terms
from chosen doc
join chunks c    on c.id = doc.chunk_id
join documents d on d.id = c.document_id
                and d.active_generation = c.generation
join banks b     on b.id = d.bank_id
order by doc.score desc, d.key
limit p_limit;
$$;