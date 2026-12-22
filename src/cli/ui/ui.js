"use strict";

const $ = id => document.getElementById(id);
const icon = name => `<svg aria-hidden="true"><use href="#i-${name}"/></svg>`;
const esc = value => String(value ?? "").replaceAll("&", "&amp;").replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;").replaceAll('"', "&quot;");
const labels = {ready:"В индексе", pending:"В очереди", processing:"Обработка", failed:"Ошибка"};
const statuses = {all:"Все", ready:"В индексе", pending:"Очередь", processing:"В работе", failed:"Ошибки"};
const states = {"in-progress":"Черновик",completed:"Завершено",rejected:"Отклонено",superseded:"Заменено"};
const tabs = {hit:["find","Фрагмент"], text:["book","Текст"], outline:["outline","Оглавление"], raw:["code","Markdown"], info:["info","Сведения"]};
const plural = new Intl.PluralRules("ru");
const number = n => n.toLocaleString("ru-RU");
function count(n, one, few, many) {
    const word = {one, few, many}[plural.select(n)] || many;
    return `<span><b>${number(n)}</b> ${word}</span>`;
}
function size(n) {
    if (n < 1024) return `${n} Б`;
    const mb = n >= 1048576;
    return (n / (mb ? 1048576 : 1024)).toLocaleString("ru-RU",{maximumFractionDigits:1}) + (mb?" МБ":" КБ");
}
function date(stamp, full=false) {
    if (!stamp) return "—";
    const d = new Date(stamp);
    return d.toLocaleString("ru-RU", {
        day:"numeric", month:"short", year:full || d.getFullYear() !== new Date().getFullYear() ? "numeric" : undefined,
        hour:"2-digit", minute:"2-digit"
    });
}
const chip = (status,style="chip") => `<span class="${style} ${esc(status)}">${esc(labels[status] || status)}</span>`;
const empty = (title, text="", action="", label="Повторить") =>
    `<div class="empty">${icon("empty")}<b>${esc(title)}</b><p>${esc(text)}</p>${action ? `<button class="link" data-action="${action}">${label}</button>`:""}</div>`;

let ticket = location.hash.slice(1);
if (ticket) history.replaceState(null, "", "/");
let session = sessionStorage.getItem("session");
let stats, docs = [], byKey = new Map(), pageBefore = null, partial = false;
let results = null, visible = [], selected = "", current = null, hit = null, tab = "text", statusFilter = "all";
let docRequest, searchRequest, toastTimer, pendingTimer;
function toast(message) {
    clearTimeout(toastTimer);
    $("toast").textContent = message;
    toastTimer = setTimeout(()=>$("toast").textContent="", 2600);
}
function notice(message = "", retry="") {
    $("notice").hidden = !message;
    $("notice").className = "error";
    $("notice").innerHTML = esc(message) + (retry?`<button data-action="${retry}">Повторить</button>`:"");
}

async function request(op, data={}, signal) {
    const login = op === "session";
    const res = await fetch(login ? "/session":"/api", {
        method:"POST", headers:{"content-type":"application/json","x-mnemo-session":login ? ticket : session},
        body:JSON.stringify({op,...data}), signal, redirect:"error"
    }).catch(e=>{
        if (e.name==="AbortError") throw e;
        throw Error("Нет связи с mnemo ui. Проверьте, запущена ли команда в терминале.");
    });
    if (!res.ok) {
        const errors = {
            400:"Проверьте запрос: возможно, он слишком длинный или пустой.",
            401:"Сервис отклонил ключ. Проверьте настройки банка в терминале.",
            403:"Ссылка уже использована или сессия истекла. Перезапустите mnemo ui и откройте новую ссылку.",
            404:op==="document"?"Документ не найден. Обновите список.":"Банк не найден. Проверьте его имя и права ключа.",
            413:"Запрос слишком длинный. Попробуйте сократить его.",
            502:"Сервис банка недоступен. Проверьте адрес и подключение.",
            503:"Сервис занят. Повторите запрос через несколько секунд."
        };
        throw Error(errors[res.status] || `Ошибка сервиса: HTTP ${res.status}`);
    }
    return res.json();
}

function updateStats() {
    $("bank").textContent = stats.bank;
    $("bank").title = stats.bank;
    document.title = `${stats.bank} · mnemo`;
    $("stats").innerHTML = count(stats.documents.total,"документ","документа","документов")
        + count(stats.active_chunks,"фрагмент","фрагмента","фрагментов")
        + count(stats.active_tokens,"токен","токена","токенов");
    $("connection").className = "connection on";
    $("connection").textContent = "Подключено";
    $("connection").title = "Обновлено в " + new Date().toLocaleTimeString("ru-RU");
    const counts = stats.documents;
    const rows = {all:counts.total, ready:counts.ready, pending:counts.pending-counts.processing, processing:counts.processing, failed:counts.failed};
    $("bankStats").innerHTML = `<strong>${esc(stats.bank)}</strong><p class="hint">${$("connection").title} · Весь банк</p>
        ${Object.entries(rows).map(([key,n])=>`<button data-status="${key}" class="row">
            ${key==="all" ? "Все документы" : statuses[key]}<b>${number(n)}</b></button>`).join("")}
        <p>${number(stats.active_chunks)} фрагм. · ${number(stats.active_tokens)} ток.</p>
        <p>Последняя индексация: ${date(stats.last_processed_at,true)}</p>
        ${rows.pending ? `<p>Готовы к обработке: ${counts.available} · Отложены: ${rows.pending-counts.available}</p>
        <p>Ближайшее задание: ${date(stats.oldest_pending_at,true)}</p>` : ""}`;
}

let refreshRequest, pageParams = {};
function midnight(day, shift = 0) {
    const date = day ? new Date(day + "T00:00:00") : new Date();
    date.setHours(0,0,0,0);
    date.setDate(date.getDate()+shift);
    return date.toISOString();
}
function scope() {
    const preset = $("period").value;
    const params = statusFilter==="all" ? {} : {status:statusFilter};
    if (preset==="custom") {
        if ($("since").value) params.since = midnight($("since").value);
        if ($("through").value) params.before = midnight($("through").value,1);
    } else if (preset) {
        params.since = midnight("",preset==="yesterday" ? -1 : 1-Number(preset));
        params.before = midnight("",preset==="yesterday" ? 0 : 1);
    }
    return params;
}
function inPeriod(d, range) {
    const stamp = Date.parse(d.updated_at);
    return (!range.since || stamp >= Date.parse(range.since)) && (!range.before || stamp < Date.parse(range.before));
}
function changeScope() {
    $("range").hidden = $("period").value !== "custom";
    $("since").max = $("through").value;
    $("through").min = $("since").value;
    $("list").scrollTop = 0;
    if (stats?.documents.total > 1000 || Object.keys(pageParams).length) refresh();
    else drawList();
}
function unfilter(status="all") {
    $("period").value = $("kind").value = $("since").value = $("through").value = $("filter").value = "";
    statusFilter = status;
    changeScope();
}

function appendDocs(page, reset) {
    if (reset) byKey.clear();
    for(const d of page) byKey.set(d.key,d);
    docs = [...byKey.values()];
    // Метки API имеют точность до секунды. Повторяем граничную секунду, удаляем дубли по ключу.
    const stamp = page.at(-1)?.updated_at;
    const next = page.length === 1000 && stamp ? new Date(Date.parse(stamp)+1000).toISOString() : null;
    partial = page.length === 1000 && docs.length < stats.documents.total;
    pageBefore = partial && (reset || next !== pageBefore) ? next : null;
}
async function refresh(auto=false) {
    refreshRequest?.abort();
    const c = refreshRequest = new AbortController();
    const params = stats?.documents.total > 1000 ? scope() : {};
    clearTimeout(pendingTimer);
    $("refresh").disabled = true;
    try {
        const [data, page] = await Promise.all([request("stats",{},c.signal), request("documents",params,c.signal)]);
        if (c.signal.aborted) return;
        pageParams = params;
        const prev = byKey.get(selected);
        stats = data;
        appendDocs(page.documents, true);
        updateStats();
        notice();
        const keep = current && prev && prev.updated_at === byKey.get(selected)?.updated_at
            && prev.status === byKey.get(selected)?.status && prev.generation === byKey.get(selected)?.generation;
        if (results && !auto && results.query === $("query").value.trim()) await search(results.query);
        else drawList(!keep);
    } catch(e) {
        if (c.signal.aborted) return;
        $("connection").textContent = "Нет связи";
        $("connection").className = "connection off";
        notice(e.message, "refresh");
        if (!stats) {
            $("list").innerHTML = empty("Список недоступен");
            $("reader").innerHTML = empty("Не удалось открыть банк",e.message,"refresh");
        }
    } finally {
        if (c.signal.aborted) return;
        $("refresh").disabled = false;
        if (stats?.documents.pending && !partial) pendingTimer = setTimeout(()=>refresh(true), 6000);
    }
}
async function more(btn) {
    btn.disabled = true;
    try {
        const active = refreshRequest;
        const page = await request("documents",{...pageParams,before:pageBefore});
        if (active !== refreshRequest) return;
        appendDocs(page.documents,false);
        drawList();
    } catch(e) { notice(e.message); }
    finally {btn.disabled = false;}
}

function terms() {
    if (!results) return [];
    const words = [results.query, ...results.matched_terms];
    return [...new Set(words.map(w=>w.toLowerCase().trim()).filter(w=>w.length>=3 && w.length<=128))]
        .sort((a,b)=>b.length-a.length).slice(0,30);
}
function marked(text, brief=false) {
    const keys = terms();
    if (!keys.length) return esc(brief?text.slice(0,170):text);
    const re = new RegExp(keys.map(k=>k.replace(/[.*+?^${}()|[\]\\]/g,"\\$&")).join("|"),"giu");
    if (brief) {
        const start = Math.max(0, text.search(re)-36);
        text = (start ? "…" : "") + text.slice(start,start+170);
    }
    let out="", pos=0;
    for(const match of text.matchAll(re)) {
        out += esc(text.slice(pos,match.index))+"<mark>"+esc(match[0])+"</mark>";
        pos = match.index + match[0].length;
    }
    return out + esc(text.slice(pos));
}
function revision(generation) {
    if (!generation) return "";
    return generation === 1 ? "Создан" : `Обновлён · v${generation}`;
}
function dates(d) {
    const created = d.created_at || byKey.get(d.key)?.created_at;
    return `<details class="dates"><summary>${created ? `Создан ${date(created,true)} · ` : ""}Активность ${date(d.updated_at,true)}</summary>
        <p>${d.generation === 1 ? "Первая загрузка." : `Документ загружали повторно. Сейчас версия ${d.generation}. Точное время правки API не сообщает.`}
        Активность включает обработку индексатором. Время местное.</p>
        ${d.processed_at ? `<p>Последняя успешная индексация: ${date(d.processed_at,true)}.</p>` : ""}</details>`;
}
function row(d,i) {
    const badge = d.hit ? String(i+1).padStart(2,"0") : icon("doc");
    const excerpt = d.hit?.excerpt ? `<span class="excerpt">${marked(d.hit.excerpt,true)}</span>` : "";
    const created = $("sort").value.startsWith("created") && !d.hit;
    const stamp = created ? d.created_at : d.updated_at;
    const title = [d.key, d.created_at && `Создан: ${date(d.created_at,true)}`, `Активность: ${date(d.updated_at,true)}`, labels[d.status], d.last_error].filter(Boolean).join("\n");
    return `<button class="entry" data-row="${i}" aria-current="${selected===d.key}" title="${esc(title)}">
        <span class="file">${badge}</span><span class="entry-text"><strong>${esc(d.title || d.key)}</strong>
        ${excerpt}<span class="minor row">${d.status!=="ready" ? chip(d.status,"dot") : ""}
        <span>${revision(d.generation)}</span><time datetime="${esc(stamp)}">${created ? "Создание" : "Активность"} ${date(stamp)}</time>
        ${!d.hit && $("sort").value==="size" ? `<span>${size(d.bytes)}</span>` : ""}</span></span></button>`;
}
function drawList(reload=false) {
    const needle = $("filter").value.trim().toLowerCase();
    const searchMode = !!results;
    $("sort").hidden = searchMode;
    $("hitSort").hidden = !searchMode;
    $("filters").hidden = searchMode;
    $("scope").hidden = searchMode;
    $("resultInfo").hidden = !searchMode;
    $("listTitle").textContent = searchMode ? "Результаты" : "Документы";
    if (searchMode) {
        const info = results.weak ? "Нет уверенного совпадения. Показаны ближайшие фрагменты."
            : results.matched_terms.length ? "Найдены слова: " + results.matched_terms.slice(0,8).join(", ") : "Поиск по смыслу";
        const filters = [results.path_prefix, results.since && "с " + new Date(results.since).toLocaleDateString("ru-RU")].filter(Boolean);
        $("resultInfo").innerHTML = `<b>${esc(results.query)}</b> · ${results.ms} мс · ${number(results.returned_tokens)} ток.<br>${esc(info)}` +
            (filters.length ? `<br>${esc(filters.join(" · "))}` : "");
        visible = results.items.map(r=>({...byKey.get(r.document_key),key:r.document_key,
            status:r.status,updated_at:r.updated_at,hit:r}));
    } else {
        const range = scope();
        const kind = $("kind").value;
        const limited = range.since || range.before || kind;
        $("interval").hidden = !range.since && !range.before;
        $("interval").textContent = range.since && range.before && range.since >= range.before
            ? "Дата начала должна быть не позже даты окончания."
            : "По активности, включая индексацию. Даты включительно.";
        $("unfilter").hidden = !limited && !needle && statusFilter==="all" && !$("period").value;
        const counts = stats?.documents || {};
        const queue = (counts.pending || 0) - (counts.processing || 0);
        $("filters").innerHTML = Object.entries(statuses).map(([key,label]) => {
            const n = key==="pending" ? queue : counts[key];
            const show = !limited && n != null;
            return `<button data-filter="${key}" aria-pressed="${key===statusFilter}">${label}${show ? `<span>${n}</span>` : ""}</button>`;
        }).join("");
        visible = docs.filter(d=>(!range.status || d.status===range.status) && inPeriod(d,range)
            && (!kind || (kind==="first" ? d.generation===1 : d.generation>1)));
    }
    const order = $(searchMode ? "hitSort" : "sort").value;
    const compare = {
        new:(a,b)=>Date.parse(b.updated_at)-Date.parse(a.updated_at),
        old:(a,b)=>Date.parse(a.updated_at)-Date.parse(b.updated_at),
        createdNew:(a,b)=>Date.parse(b.created_at)-Date.parse(a.created_at),
        createdOld:(a,b)=>Date.parse(a.created_at)-Date.parse(b.created_at),
        abc:(a,b)=>(a.title||a.key).localeCompare(b.title||b.key,"ru"),
        size:(a,b)=>b.bytes-a.bytes
    };
    if (order !== "rank") visible.sort(compare[order]);
    if (needle) visible = visible.filter(d=>((d.title||"")+" "+d.key).toLowerCase().includes(needle));
    $("count").textContent = number(visible.length);
    const foot = $("listFooter");
    foot.hidden = searchMode ? !results.truncated && results.items.length<results.limit : !partial;
    if (searchMode) foot.textContent = `Показаны первые ${results.items.length}. Уточните запрос, чтобы сузить поиск.`;
    else if (partial) foot.innerHTML = `Сортировка по загруженным (${docs.length}) · ` +
        (pageBefore ? '<button class="link" data-action="more">Загрузить ещё</button>' : "Остальные записи ищите через поиск по всему банку.");
    const chosen = visible.find(d=>d.key===selected) || visible[0];
    $("list").innerHTML = visible.map(row).join("");
    if (!chosen) {
        const blank = !searchMode && stats?.documents.total===0;
        const title = blank ? "Банк пуст" : searchMode && !needle ? "Ничего не найдено" : "Нет документов по фильтру";
        const action = blank ? "" : searchMode ? "reset" : "unfilter";
        $("list").innerHTML = empty(title,"",action,"Все документы");
        clearReader();
        $("reader").innerHTML = empty(title,action?"Измените запрос или сбросьте фильтры.":"Загрузите Markdown через mnemo ingest или mnemo_put.");
        return;
    }
    if (reload || selected!==chosen.key || !current || hit!==chosen.hit) selectDoc(chosen);
}

function clearReader() {
    docRequest?.abort();
    current = hit = null;
    selected = "";
    $("toolbar").hidden = true;
    focusMode(false);
}
async function selectDoc(d) {
    docRequest?.abort();
    const controller = docRequest = new AbortController();
    const same = selected===d.key;
    selected = d.key;
    hit = d.hit;
    current = null;
    for (const btn of $("list").querySelectorAll(".entry")) {
        btn.setAttribute("aria-current",visible[btn.dataset.row].key===selected);
    }
    $("toolbar").hidden = true;
    $("reader").innerHTML = '<p class="placeholder">Открываем документ…</p>';
    try {
        const doc = await request("document",{key:selected},controller.signal);
        if (controller.signal.aborted) return;
        current = doc;
        view(hit ? "hit" : same && tab!=="hit" ? tab : "text");
    } catch(e) {
        if (controller.signal.aborted) return;
        focusMode(false);
        $("reader").innerHTML = empty("Не удалось открыть документ",e.message,"retry-doc");
    }
}
function metadata(d) {
    const pairs = [
        ["Ключ",d.key],["Индексация",labels[d.status] || d.status],["Последняя версия",d.generation],
        ["Версия в поиске",d.active_generation??"Ещё нет"],["Фрагменты",number(d.chunks)],["Токены",number(d.tokens)],
        ["Размер",size(d.bytes)],["Создан",date(d.created_at || byKey.get(d.key)?.created_at,true)],
        ["Последняя активность",date(d.updated_at,true)],["Проиндексирован",date(d.processed_at,true)],["Попытки",d.attempts],
        ["Аренда задания до",d.lease_until && date(d.lease_until,true)],
        ["Повторная попытка",d.status==="pending" && d.next_attempt_at ? date(d.next_attempt_at,true) : null],["SHA-256",d.content_hash]
    ];
    return (d.summary ? `<h3>Аннотация</h3><p class="summary">${esc(d.summary)}</p>` : "") +
        `<dl>${pairs.filter(([,v])=>v!=null).map(([k,v])=>`<dt>${k}</dt><dd>${esc(v)}</dd>`).join("")}</dl>`;
}

function highlight(prose) {
    const walker = document.createTreeWalker(prose, NodeFilter.SHOW_TEXT);
    const nodes = [];
    while (walker.nextNode()) nodes.push(walker.currentNode);
    const part = document.createElement("template");
    for (const node of nodes) {
        const html = marked(node.data);
        if (!html.includes("<mark>")) continue;
        part.innerHTML = html;
        node.replaceWith(part.content);
    }
}

async function outline(d, box) {
    try {
        const data = await request("outline",{key:d.key},docRequest.signal);
        if (!box.isConnected) return;
        if (data.updated_at !== d.updated_at) {
            box.innerHTML = empty("Документ изменился", "Обновите документ и оглавление.", "retry-doc");
            return;
        }
        d.outline = data.chunks;
        if (!d.outline.length) {
            box.innerHTML = "<p>Для документа ещё нет фрагментов в индексе.</p>";
            return;
        }
        const stale = d.active_generation !== d.generation;
        box.innerHTML = `<p class="hint">Версия в поиске: ${d.active_generation} · ${number(d.tokens)} токенов${stale ? ". Переходы доступны после индексации новой версии." : ""}</p>` +
            data.chunks.map((c,i) => {
                const title = c.section && c.section!==d.title ? c.section : c.preview.split("\n")[0];
                const preview = title === c.preview.split("\n")[0] ? c.preview.slice(title.length).trim() : c.preview;
                return `<button class="section" data-section="${i}" ${stale ? "disabled" : ""}>
                    <span>№ ${c.chunk_no}</span><span><b>${esc(title || "Без заголовка")}</b>${preview ? `<br>${esc(preview)}` : ""}${c.preview.length >= 80 ? "…" : ""}</span>
                    <span>${number(c.tokens)} ток.</span></button>`;
            }).join("");
    } catch(e) {
        if (box.isConnected) box.innerHTML = empty("Нет оглавления", e.message, "retry-outline");
    }
}
function goToPassage(preview) {
    view("text");
    const normalize = text => text.toLowerCase().replace(/[^\p{L}\p{N}]+/gu,"");
    const start = normalize(preview.split("\n")[0]).slice(0,48);
    if (!start || normalize(current.title || "").slice(0,48) === start) return;
    const blocks = [...document.querySelectorAll(".prose :is(h1,h2,h3,h4,h5,h6,p,li,pre,tr)")];
    const target = blocks.find(el => el.tagName.startsWith("H") && normalize(el.textContent).startsWith(start))
        || blocks.find(el => normalize(el.textContent).startsWith(start))
        || blocks.find(el => normalize(el.textContent).includes(start));
    if (!target) { toast("Начало фрагмента не найдено. Открыт весь документ."); return; }
    target.classList.add("located");
    target.scrollIntoView({block:"start"});
    $("reader").focus({preventScroll:true});
}

function view(name) {
    tab = name;
    const d = current;
    $("toolbar").hidden = false;
    const [, authored, updated] = d.markdown.match(/^# [^\n]+\s+Status: (in-progress|completed|rejected|superseded)\b(?:\s+Updated: (\d{4}-\d{2}-\d{2}))?/) || [];
    const note = authored ? `<span class="note ${authored}" title="Status: ${authored}${updated ? ` · Updated: ${updated}` : ""}">${states[authored]}</span>` : "";
    const copyButton = document.querySelector('[data-action="copy"]');
    copyButton.title = name==="hit" ? "Копировать фрагмент" : "Копировать Markdown";
    copyButton.setAttribute("aria-label",copyButton.title);
    $("tabs").innerHTML = Object.entries(tabs).filter(([k])=>k!=="hit"||hit)
        .map(([k,[symbol,label]])=>`<button class="tab row" data-tab="${k}" aria-pressed="${k===tab}">${icon(symbol)}${label}</button>`).join("");
    const stale = d.active_generation !== d.generation;
    let warning = stale ? `<div class="warning">${d.active_generation==null?"Пока не доступен в поиске.":`Поиск видит версию ${d.active_generation}.`} Открыт документ версии ${d.generation}.</div>`:"";
    if(d.last_error) warning += `<div class="warning error">${esc(d.last_error)}</div>`;
    let body;
    if(name==="hit") {
        const reason = {chunk:"Текст",both:"Текст и описание",key_summary:"Ключ или описание"}[hit.matched_by];
        const section = (hit.heading_path || "").split(" > ");
        if (section[0] === d.title) section.shift();
        const heading = section[0] ? `<p class="summary">${esc(section.join(" › "))}</p>` : "";
        body = `<details class="reason"><summary>Фрагмент ${hit.chunk_no} · Версия ${hit.generation} · ${reason} · ${hit.tokens} ток.</summary>
            <p>Ранг по смыслу: ${hit.dense_rank ?? "—"} · По словам: ${hit.fts_rank ?? "—"} · Косинус: ${hit.dense_cos?.toFixed(3) ?? "—"} · RRF: ${hit.score.toFixed(3)}</p>
            </details>
            ${heading}<div class="prose match">${hit.html}</div>
            <button class="link row" data-action="passage">Открыть документ ${icon("arrow")}</button>`;
        if (d.generation!==hit.generation) warning += `<div class="warning">Найден фрагмент версии ${hit.generation}. Последняя загруженная версия — ${d.generation}.</div>`;
    } else if(name==="raw") body=`<pre class="source">${esc(d.markdown)}</pre>`;
    else if(name==="outline") body='<div id="outline" aria-live="polite">Загрузка оглавления…</div>';
    else if(name==="info") body=metadata(d);
    // Единственный HTML из банка проходит через markdown() на локальном сервере.
    else body=`<div class="prose">${d.html}</div>`;
    $("reader").innerHTML = `<article class="page">
        <div class="row subline"><button data-action="path" class="path row" title="Копировать ключ">${esc(d.key)}${icon("copy")}</button></div>
        <h1>${esc(d.title || d.key)}</h1>
        <div class="row meta">${chip(d.status)}${note}<span>${revision(d.generation)}</span>
        <span class="row">${icon("doc")}${size(d.bytes)}</span>
        <button class="row chunks" data-tab="outline" title="Открыть оглавление">${icon("layers")}${count(d.chunks,"фрагмент","фрагмента","фрагментов")}</button></div>
        ${dates(d)}${warning}${body}</article>`;
    if (name === "outline") outline(d,$("outline"));
    const prose = $("reader").querySelector(".prose");
    const heading = prose?.firstElementChild;
    if (heading?.tagName === "H1" && (heading.textContent === d.title || d.markdown.split("\n",1)[0].trim() === `# ${d.title}`)) heading.remove();
    const first = prose?.firstElementChild;
    if (authored && first?.tagName==="P" && first.textContent.trim() === `Status: ${authored}${updated ? `\nUpdated: ${updated}` : ""}`) {
        first.remove();
    } else if (/^(статус|status):/i.test(first?.textContent||"")) first.classList.add("note-status");
    if (hit && prose) highlight(prose);
    $("reader").scrollTop=0;
}

function busy(on) {
    $("submit").disabled=on;
    $("submit").innerHTML=on?"Ищем…":`Найти ${icon("enter")}`;
    $("search").setAttribute("aria-busy",String(on));
}

async function search(query) {
    if(!query.trim()) { reset(); return; }
    searchRequest?.abort();
    focusMode(false);
    const c = searchRequest = new AbortController();
    busy(true);
    notice();
    const start=performance.now();
    try {
        const options = searchOptions();
        const r = await request("search",{query:query.trim(),...options},c.signal);
        Object.assign(r, options);
        if (c.signal.aborted) return;
        r.ms = Math.round(performance.now()-start);
        const template = document.createElement("template");
        for (const item of r.items) {
            template.innerHTML = item.html;
            const first = template.content.firstElementChild;
            if (first?.tagName === "H1") first.remove();
            item.excerpt = template.content.textContent.trim()
                .replace(/^(?:(?:Status|Updated|Статус|Проект):[^\n]*\n)+/i, "").replace(/\s+/g," ").trim();
        }
        if (results?.query !== r.query) $("hitSort").value = "rank";
        results = r;
        $("filter").value="";
        toggleFilter(false);
        $("clear").hidden=false;
        selected="";
        drawList(true);
        $("list").scrollTop=0;
    } catch(e) {
        if (!c.signal.aborted) notice(e.message, "search");
    } finally { if(!c.signal.aborted) busy(false); }
}

function reset() {
    searchRequest?.abort();
    busy(false);
    notice();
    $("clear").hidden=true;
    $("query").value="";
    $("filter").value="";
    results=null;
    selected="";
    $("list").scrollTop=0;
    drawList();
}
function toggleFilter(on) {
    $("filterBox").hidden=!on;
    $("filterToggle").setAttribute("aria-expanded",on);
    if (on) $("filter").focus();
    else if ($("filter").value) { $("filter").value=""; drawList(); }
}
function focusMode(on) {
    document.body.classList.toggle("reading",on);
    $("expand").innerHTML=icon(on?"shrink":"expand");
    $("expand").title=on?"Выйти из режима чтения":"Режим чтения";
    $("expand").setAttribute("aria-label",$("expand").title);
}
function theme(mode) {
    document.documentElement.dataset.theme = mode;
    $("theme").value = mode;
    $("theme").title = "Тема: " + $("theme").selectedOptions[0].textContent;
    $("themeIcon").setAttribute("href", "#i-" + {system:"screen",light:"sun",dark:"moon"}[mode]);
}
async function copy(text) {
    try { await navigator.clipboard.writeText(text);toast("Скопировано"); }
    catch {toast("Браузер запретил копирование. Выделите текст вручную.");}
}
function download() {
    const link=document.createElement("a");
    const file=current.key.split("/").at(-1);
    link.download=/\.md$/i.test(file)?file:file+".md";
    link.href=URL.createObjectURL(new Blob([current.markdown],{type:"text/markdown;charset=utf-8"}));
    link.click();
    setTimeout(()=>URL.revokeObjectURL(link.href),1000);
}
$("theme").onchange=()=>{
    theme($("theme").value);
    sessionStorage.setItem("theme",$("theme").value);
};
$("refresh").onclick=()=>refresh();
$("expand").onclick=()=>focusMode(!document.body.classList.contains("reading"));
$("clear").onclick=()=>{reset();$("query").focus();};
$("sort").onchange=$("hitSort").onchange=()=>{
    drawList();
    $("list").scrollTop=0;
};
$("period").onchange=$("since").onchange=$("through").onchange=changeScope;
$("kind").onchange=()=>{drawList();$("list").scrollTop=0;};
$("unfilter").onclick=()=>unfilter();
$("filterToggle").onclick=()=>toggleFilter($("filterBox").hidden);
$("filter").oninput=()=>drawList();
function searchOptions() {
    return {
        path_prefix:$("prefix").value.trim() || null,
        since:$("searchSince").value ? midnight($("searchSince").value) : null,
        limit:Number($("limit").value), max_tokens:Number($("budget").value)
    };
}
$("advanced").oninput=()=>{
    const params = searchOptions();
    $("options").classList.toggle("active",!!(params.path_prefix || params.since || params.limit!==20 || params.max_tokens!==20000));
};
$("defaults").onclick=()=>{
    $("prefix").value=$("searchSince").value="";
    $("limit").value=20;
    $("budget").value=20000;
    $("advanced").oninput();
};
$("advanced").addEventListener("invalid",()=>$("advanced").showPopover(),true);
$("search").onsubmit=e=>{
    e.preventDefault();
    $("advanced").hidePopover();
    search($("query").value);
};
$("query").oninput=()=>{
    $("clear").hidden=!$("query").value;
    if (searchRequest && !searchRequest.signal.aborted) {
        searchRequest.abort();
        busy(false);
    }
    if (!$("query").value && results) reset();
};
document.addEventListener("click",e=>{
    const btn=e.target.closest("button");
    if(!btn || btn.disabled) return;
    const {row,tab:name,filter,action} = btn.dataset;
    if (btn.dataset.status) {
        $("bankStats").hidePopover();
        focusMode(false);
        reset();
        unfilter(btn.dataset.status);
        return;
    }
    if (btn.dataset.section!==undefined) goToPassage(current.outline[btn.dataset.section].preview);
    if (filter) {
        statusFilter=filter;
        changeScope();
        $("filters").querySelector('[aria-pressed=true]')?.focus({preventScroll:true});
    }
    if(row!==undefined && (!current || visible[row].key!==selected)) selectDoc(visible[row]);
    if(name && current) {
        view(name);
        $("tabs").querySelector('[aria-pressed=true]').focus({preventScroll:true});
    }
    switch(action) {
        case "reset":reset();break;
        case "unfilter":unfilter();break;
        case "more":more(btn);break;
        case "retry-doc":selectDoc(visible.find(d=>d.key===selected));break;
        case "retry-outline":view("outline");break;
        case "passage":
            if (hit.generation!==current.generation) view("text");
            else goToPassage(document.querySelector(".match")?.firstElementChild?.textContent || "");
            break;
        case "refresh":refresh();break;
        case "search":search($("query").value);break;
        case "path":copy(current.key);break;
        case "copy":copy(tab==="hit"?hit.markdown:current.markdown);break;
        case "download":download();break;
    }
});
document.addEventListener("keydown",e=>{
    if(e.metaKey || e.ctrlKey || e.altKey) return;
    if (document.querySelector(":popover-open")) return;
    if(e.key==="Escape") {
        if(document.body.classList.contains("reading")) focusMode(false);
        else if(!$("filterBox").hidden) toggleFilter(false);
        else if(results) reset();
        return;
    }
    if(e.target.matches("input,select")) return;
    if(e.key==="/") {
        e.preventDefault();
        focusMode(false);
        $("query").focus();
        $("query").select();
    }
    if(["ArrowUp","ArrowDown"].includes(e.key) && e.target.closest("#library")) {
        const i=visible.findIndex(d=>d.key===selected)+(e.key==="ArrowDown"?1:-1);
        if(visible[i]) {
            e.preventDefault();
            selectDoc(visible[i]);
            $("list").children[i].focus();
        }
    }
});

async function start() {
    theme(sessionStorage.getItem("theme") || "system");
    try {
        if(ticket) {
            session=(await request("session")).session;
            sessionStorage.setItem("session",session);
            ticket="";
        }
        if(!session) throw Error("Откройте одноразовую ссылку из терминала, где запущен mnemo ui.");
        await refresh();
    } catch(e) {
        $("connection").textContent="Нет доступа";
        $("connection").className="connection off";
        $("list").innerHTML=empty("Нужен вход",e.message);
        $("reader").innerHTML=empty("Нужен вход",e.message);
        $("refresh").disabled=$("submit").disabled=$("query").disabled=true;
        $("library").querySelector(".tools").hidden=true;
    }
}
start();
