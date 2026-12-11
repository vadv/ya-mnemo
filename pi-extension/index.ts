/**
 * Расширение pi: база знаний mnemo.
 *
 * Пять инструментов: поиск, схема документа, выкачка целиком, список документов
 * (в том числе «что изменилось за период») и загрузка. Всё уходит в HTTP API
 * сервиса. Строки, которые читает модель, — на английском; комментарии —
 * по-русски, потому что читают их разработчики.
 *
 * Всё, что нужно агенту, живёт в его репозитории: банк, адрес и ключ — в
 * `.pi/mnemo.json`, само расширение — в `.pi/extensions/mnemo`. Ничего вне
 * проекта не читается и не пишется.
 * Настройка подробнее — в README.md рядом.
 */

import type { ExtensionAPI, ExtensionContext } from "@earendil-works/pi-coding-agent";
import { Type } from "typebox";
import { existsSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";

type Settings = { baseUrl?: string; apiKey?: string; bank?: string };

/** Файл настройки в корне проекта: банк, адрес, ключ. */
const PROJECT_FILE = join(".pi", "mnemo.json");

/** Ближайший каталог с `.git`; если его нет — сама рабочая директория. */
function projectRoot(cwd: string): string {
	let dir = cwd;
	for (let i = 0; i < 16; i++) {
		if (existsSync(join(dir, ".git"))) return dir;
		const parent = dirname(dir);
		if (parent === dir) return cwd;
		dir = parent;
	}
	return cwd;
}

function readJson(path: string): Settings {
	try {
		return JSON.parse(readFileSync(path, "utf8")) as Settings;
	} catch (err) {
		// Нет файла — не ошибка: часть полей может приходить из другого источника.
		if ((err as NodeJS.ErrnoException).code !== "ENOENT") throw err;
		return {};
	}
}

/** Ошибку показываем моделью текстом, а не стектрейсом. */
class MnemoError extends Error {}

/**
 * Адрес, ключ и банк.
 *
 * Приоритет по каждому полю: переменные окружения → файл проекта. Ничего вне
 * репозитория расширение не читает: банк, адрес и ключ живут в `.pi/mnemo.json`
 * этого проекта, потому что банк у каждого свой — одна машина держит много
 * банков, и «один на всех» заставил бы агента писать в чужой контекст.
 *
 * Читается на каждый вызов, а не при загрузке расширения: сессия может
 * сменить рабочую директорию, а без настройки pi должен запускаться
 * нормально, а не падать на старте.
 */
function settings(ctx: ExtensionContext): Required<Settings> {
	const file = join(projectRoot(ctx.cwd), PROJECT_FILE);
	const project = readJson(file);
	const fromEnv: Settings = {
		baseUrl: process.env.MNEMO_BASE_URL,
		apiKey: process.env.MNEMO_API_KEY,
		bank: process.env.MNEMO_BANK,
	};

	const pick = (field: keyof Settings): string | undefined =>
		fromEnv[field] ?? project[field];

	const baseUrl = pick("baseUrl");
	const apiKey = pick("apiKey");
	const bank = pick("bank");
	if (!baseUrl || !apiKey) {
		throw new MnemoError(
			`mnemo: no service address or key. Put {"baseUrl":"http://host:8090","apiKey":"mnemo_…"} ` +
				`into ${file}, or use the MNEMO_BASE_URL/MNEMO_API_KEY environment variables.`
		);
	}
	if (!bank) {
		throw new MnemoError(
			`mnemo: no bank for this directory. Put {"bank":"…"} into ${file} — the bank ` +
				`belongs to the project, not the machine.`
		);
	}
	return { baseUrl, apiKey, bank };
}

async function call(cred: Required<Settings>, path: string, init: RequestInit, signal?: AbortSignal): Promise<unknown> {
	const url = `${cred.baseUrl.replace(/\/$/, "")}${path}`;
	let res: Response;
	try {
		res = await fetch(url, {
			...init,
			signal,
			headers: { authorization: `Bearer ${cred.apiKey}`, ...init.headers },
		});
	} catch (err) {
		if ((err as Error).name === "AbortError") throw err;
		throw new MnemoError(`mnemo: service at ${cred.baseUrl} unreachable: ${(err as Error).message}`);
	}

	const text = await res.text();
	if (res.status === 401) throw new MnemoError("mnemo: key rejected (401) — check apiKey");
	if (res.status === 403) throw new MnemoError("mnemo: not allowed (403) — this operation needs a scope=admin key");
	if (res.status === 404) throw new MnemoError("mnemo: bank or document not found (404)");
	if (res.status === 503) throw new MnemoError("mnemo: service saturated (503), retry later");
	if (!res.ok) throw new MnemoError(`mnemo: ${res.status} ${text.slice(0, 300)}`);
	return text ? JSON.parse(text) : {};
}

/** Ключ документа в пути: слэши — часть ключа, каждый сегмент кодируем отдельно. */
function docPath(bank: string, key: string): string {
	return bankDocPath(bank, "documents", key);
}

/** Тот же путь, но с промежуточным сегментом: `/outline/`, чтобы не спорить с `{*key}` в роутере. */
function bankDocPath(bank: string, section: string, key: string): string {
	return `/v1/banks/${encodeURIComponent(bank)}/${section}/${key
		.split("/")
		.map(encodeURIComponent)
		.join("/")}`;
}

type SearchItem = {
	document_key: string;
	status: string;
	updated_at: string | null;
	chunk_no: number;
	heading_path: string;
	markdown: string;
	tokens: number;
	score: number;
	dense_cos: number | null;
	dense_rank: number | null;
	fts_rank: number | null;
	/** Откуда элемент: `chunk` — по тексту, `key_summary` — по key/summary, `both`. */
	matched_by: string;
};

/** Сколько символов чанка показывать в поиске. Полный текст — mnemo_get. */
const SNIPPET_CHARS = 600;

/** Столько символов документа за один вызов: больше одного вызова в контекст не влезает. */
const GET_CAP_CHARS = 24_000;

/** Сниппет: чанк целиком в контекст не тащим. Возвращает текст и признак обрезки. */
function clip(md: string): { text: string; truncated: boolean } {
	// Тройные и более переносы в markdown — это пустые строки между блоками; в JSON
	// каждый стоит два символа экранирования, а структуры не добавляет.
	const clean = md.trim().replace(/\n{3,}/g, "\n\n");
	if (clean.length <= SNIPPET_CHARS) return { text: clean, truncated: false };
	const cut = clean.lastIndexOf(" ", SNIPPET_CHARS);
	return { text: clean.slice(0, cut > 0 ? cut : SNIPPET_CHARS).trim(), truncated: true };
}

/**
 * Раздел чанка. `heading_path` пуст у чанка, который начинается с h1 (заголовок
 * документа и есть раздел), так что берём первый заголовок из самого текста.
 */
function first_heading(md: string): string {
	const line = md.split("\n").find((l) => l.startsWith("#"));
	return line ? line.replace(/^#+\s*/, "").trim() : "";
}


/**
 * Выдача поиска — JSON по полям, а не markdown-простыня: у модели есть явные
 * поля (документ, чанк, раздел, фрагмент) и флаг обрезки, и она не принимает
 * обрыв за конец мысли. Аннотация «где читать целиком» живёт в description
 * инструмента, а не в каждом результате.
 */
function fmtItems(
	items: SearchItem[],
	docCount: number,
	weak: boolean,
	matchedTerms: string[],
): string {
	if (items.length === 0)
		return JSON.stringify({ found: 0, weak: false, doc_count: 0, matched_terms: matchedTerms, items: [] });
	return JSON.stringify({
		found: items.length,
		// weak: точных совпадений нет — это ближайшие чанки, а не ответ на запрос.
		weak,
		// Query words the bank actually contains: strict-AND keeps only those, so
		// ["как"] on "как варить рамен" means the answer is not there — while
		// `weak` stays false, because the word did match.
		// Три чанка одного файла — одно место, а не три источника; doc_count это
		// и показывает, чтобы выдача не выглядела шире, чем она есть.
		doc_count: docCount,
		matched_terms: matchedTerms,
		items: items.map((it, i) => {
			const snippet = clip(it.markdown);
			return {
				n: i + 1,
				doc: it.document_key,
				chunk: it.chunk_no,
				tokens: it.tokens,
				// Близость к запросу и было ли лексическое совпадение: без них
				// «ранг» — просто позиция в списке.
				cos: it.dense_cos === null ? null : Math.round(it.dense_cos * 100) / 100,
				lexical: it.fts_rank !== null,
				// Откуда элемент в выдаче: совпадение по key/summary — не то же самое,
				// что совпадение по тексту.
				matched_by: it.matched_by,
				// Когда факт записан: без этого «так и есть» не отличить от
				// «так было полгода назад».
				updated: it.updated_at,
				// Документ может быть в переваривании, пока чанк виден.
				status: it.status,
				section: it.heading_path || first_heading(it.markdown),
				snippet: snippet.text,
				truncated: snippet.truncated,
			};
		}),
	});
}

export default function mnemoExtension(pi: ExtensionAPI) {
	// Банк инструмента перекрывает проектный; без него — ошибка с указанием файла.
	const target = (ctx: ExtensionContext, given?: string) => {
		const cred = settings(ctx);
		return { cred, bank: given ?? cred.bank };
	};

	pi.registerTool({
		name: "mnemo_search",
		label: "mnemo: search",
		description:
			"Hybrid search over this project's knowledge base — BGE-M3 dense vectors plus full-text search, " +
			"merged with RRF, so a Russian question finds English text and vice versa. " +
			"Returns JSON — {found, weak, items:[{n, doc, chunk, tokens, cos, lexical, section, snippet, truncated}]}. " +
			"cos is cosine similarity to the query (1 = identical); lexical says whether the words matched. " +
			"weak true means nothing matched for sure — the items are only the nearest chunks, not an answer. " +
			"matched_terms are the query words the bank contains: only a couple means no answer there, weak false or not. " +
			"snippet is a passage, not the document: truncated true means the passage was cut, and " +
			"mnemo_get with that doc gives the whole text. " +
			"One element per document: if the answer is split across chunks, mnemo_outline by that doc finds the rest. " +
			"Call this at the start of a non-trivial task: the bank holds what the repository does not — " +
			"design notes, past decisions, corrections, vendor specifics. " +
			"If nothing comes back, retry once with the domain vocabulary the documents would use rather " +
			"than concluding the knowledge is absent.",
		promptSnippet: "Search the project knowledge base (Russian or English query)",
		promptGuidelines: [
			"Use mnemo_search before answering questions about project history, decisions, vendor behaviour or past fixes — the knowledge base holds what the repository does not.",
		],
		annotations: { readOnlyHint: true, idempotentHint: true },
		parameters: Type.Object({
			query: Type.String({ description: "Question or phrase, Russian or English" }),
			bank: Type.Optional(Type.String({ description: "Bank other than this project's default" })),
			limit: Type.Optional(Type.Number({ description: "How many chunks to return (default 5)" })),
			path_prefix: Type.Optional(
				Type.String({
					description:
						"Only documents whose key starts with this, e.g. \"adpg18/\" — keeps other projects in the same bank out",
				}),
			),
			since: Type.Optional(
				Type.String({
					description:
						"Only documents changed at or after this date (RFC3339 or YYYY-MM-DD) — what appeared since last session",
				}),
			),
		}),
		async execute(_id, params, signal, _onUpdate, ctx) {
			const { cred, bank } = target(ctx, params.bank);
			const res = (await call(
				cred,
				`/v1/banks/${encodeURIComponent(bank)}/search`,
				{
					method: "POST",
					headers: { "content-type": "application/json" },
					body: JSON.stringify({
						query: params.query,
						limit: params.limit ?? 5,
						...(params.path_prefix ? { path_prefix: params.path_prefix } : {}),
						...(params.since ? { since: params.since } : {}),
					}),
				},
				signal,
			)) as {
				items: SearchItem[];
				returned_tokens: number;
				truncated: boolean;
				doc_count: number;
				weak: boolean;
				matched_terms: string[];
			};
			return {
				content: [{ type: "text", text: fmtItems(res.items, res.doc_count, res.weak, res.matched_terms) }],
				details: {
					bank,
					returnedTokens: res.returned_tokens,
					truncated: res.truncated,
					items: res.items,
				},
			};
		},
	});


	pi.registerTool({
		name: "mnemo_outline",
		label: "mnemo: outline",
		description:
			"List a document's sections with their chunk numbers, before pulling text. A search hit points " +
			"at one chunk; this shows what else the document holds and where, so you can judge whether the " +
			"section you need is here at all — and read one section instead of the whole 24k file. " +
			"Call it after mnemo_search when the right document is found but the snippet is not the passage.",
		promptSnippet: "Outline a document: sections with chunk numbers",
		promptGuidelines: [
			"Call mnemo_outline before mnemo_get on a long document: it costs a few lines and tells you which chunk holds the section you need.",
		],
		annotations: { readOnlyHint: true, idempotentHint: true },
		parameters: Type.Object({
			key: Type.String({ description: "Document key, as returned by search" }),
			bank: Type.Optional(Type.String()),
		}),
		async execute(_id, params, signal, _onUpdate, ctx) {
			const { cred, bank } = target(ctx, params.bank);
			const doc = (await call(
				cred,
				bankDocPath(bank, "outline", params.key),
				{ method: "GET" },
				signal,
			)) as { key: string; title: string; status: string; updated_at: string | null; chunks: { chunk_no: number; section: string; tokens: number; preview: string }[] };
			return {
				content: [
					{
						type: "text",
						text: JSON.stringify({
							doc: doc.key,
							title: doc.title,
							status: doc.status,
							updated: doc.updated_at,
							chunks: doc.chunks.map((c) => ({
								chunk: c.chunk_no,
								tokens: c.tokens,
								section: c.section,
								preview: c.preview,
							})),
						}),
					},
				],
				details: { bank, key: doc.key, chunks: doc.chunks },
			};
		},
	});

	pi.registerTool({
		name: "mnemo_get",
		label: "mnemo: document",
		description:
			"Fetch one document whole, by key. A search hit is a chunk, not the document: call this when " +
			"that chunk is the right passage but you need what surrounds it — the full procedure, the whole " +
			"table, the section it sits in. The key is document_key from mnemo_search. " +
			"Returns the markdown of the latest uploaded revision; if a newer revision is still being indexed, " +
			"the result says so. Documents longer than about 24k characters arrive in parts, and the tail " +
			"of each part names the offset to continue from.",
		promptSnippet: "Fetch a document found by search, whole",
		promptGuidelines: [
			"Use mnemo_get after mnemo_search when a chunk looks right but the answer needs the surrounding document.",
		],
		annotations: { readOnlyHint: true, idempotentHint: true },
		parameters: Type.Object({
			key: Type.String({ description: "Document key, as returned by search" }),
			from: Type.Optional(
				Type.Number({ description: "Character offset, to continue a document the service truncated" }),
			),
			bank: Type.Optional(Type.String()),
		}),
		async execute(_id, params, signal, _onUpdate, ctx) {
			const { cred, bank } = target(ctx, params.bank);
			const doc = (await call(cred, docPath(bank, params.key), { method: "GET" }, signal)) as {
				key: string;
				title: string;
				markdown: string;
				generation: number;
				active_generation: number;
			};
			// Ревизия новее индексной — в поиске её ещё нет, и это стоит сказать.
			const stale =
				doc.generation === doc.active_generation
					? ""
					: `[revision ${doc.generation} is not indexed yet; the index holds ${doc.active_generation}]\n`;
			const from = params.from ?? 0;
			const part = doc.markdown.slice(from, from + GET_CAP_CHARS);
			const rest = doc.markdown.length - from - part.length;
			const tail =
				rest > 0 ? `\n[showed ${part.length} of ${doc.markdown.length} characters; continue with from=${from + part.length}]` : "";
			return {
				content: [{ type: "text", text: stale + part + tail }],
				details: {
					key: doc.key,
					title: doc.title,
					generation: doc.generation,
					activeGeneration: doc.active_generation,
					characters: doc.markdown.length,
				},
			};
		},
	});

	pi.registerTool({
		name: "mnemo_list",
		label: "mnemo: list documents",
		description:
			"List the documents of a bank, newest change first. With since/before it answers \"what was " +
			"uploaded or modified in this window\" — a handover, a status report, or a check whether someone " +
			"already wrote this down. With status=failed it lists documents the worker could not process, " +
			"error included. Every line is path, title, status and last change — enough to decide what to " +
			"read in full without opening it. This is metadata, not content: for what the documents say, " +
			"use mnemo_search.",
		promptSnippet: "List a bank's documents, including changes over a period",
		promptGuidelines: [
			"Use mnemo_list when the question is about coverage or recency — what exists, what changed recently, what failed to process — not about content.",
		],
		annotations: { readOnlyHint: true, idempotentHint: true },
		parameters: Type.Object({
			bank: Type.Optional(Type.String()),
			since: Type.Optional(Type.String({ description: "RFC3339 or YYYY-MM-DD, inclusive" })),
			before: Type.Optional(Type.String({ description: "RFC3339 or YYYY-MM-DD, exclusive" })),
			status: Type.Optional(
				Type.String({ description: "pending | processing | ready | failed; all by default" }),
			),
			limit: Type.Optional(Type.Number({ description: "How many documents to return (default 20)" })),
		}),
		async execute(_id, params, signal, _onUpdate, ctx) {
			const { cred, bank } = target(ctx, params.bank);
			const q = new URLSearchParams();
			if (params.since) q.set("since", params.since);
			if (params.before) q.set("before", params.before);
			if (params.status) q.set("status", params.status);
			q.set("limit", String(params.limit ?? 20));
			const res = (await call(
				cred,
				`/v1/banks/${encodeURIComponent(bank)}/documents?${q}`,
				{ method: "GET" },
				signal,
			)) as {
				documents: {
					key: string;
					title: string;
					status: string;
					generation: number;
					active_generation: number;
					bytes: number;
					created_at: string;
					updated_at: string;
					last_error: string | null;
				}[];
			};
			// Одна строка на документ: путь нужен для следующего вызова, название — чтобы решить, какой читать.
			const rows = res.documents.map(
				(d) =>
					`${d.key}${d.title ? ` — ${d.title}` : ""} [${d.status}, ${d.updated_at}]` +
					(d.last_error ? ` error: ${d.last_error}` : ""),
			);
			return {
				content: [{ type: "text", text: rows.length ? rows.join("\n") : "nothing changed in this window" }],
				details: { bank, count: res.documents.length, documents: res.documents },
			};
		},
	});

	pi.registerTool({
		name: "mnemo_put",
		label: "mnemo: put document",
		description:
			"Store durable knowledge in the bank: an approved plan, a decision and its reasoning, a finding, a " +
			"runbook, a vendor quirk. " +
			"Record an approved plan or a durable finding under .mnemo/<slug>.md before implementing it, once the " +
			"user has agreed — the file survives the session, and the next session reads it instead of starting over. " +
			"`summary` is required: a short retrieval digest the model will search by — the subject, the " +
				"decisions, the identifiers. `text` is the body as-is, or `path` reads it from a file in the " +
				"project; slashes in a key are fine, so .mnemo/pg-proba-pooler.md is a valid key. " +
			"This is also the correction mechanism: when a retrieved document turns out to be wrong, put a " +
			"document saying what it claimed and what is true — the newer revision supersedes it. " +
			"Not for the conversation itself: processing is asynchronous, and the document becomes " +
			"searchable once mnemo_list shows status=ready.",
		promptSnippet: "Record a decision, finding or approved plan in the knowledge base",
		promptGuidelines: [
			"Record an approved plan or a durable finding under .mnemo/<slug>.md before implementing it, but only after " +
			"the user has agreed; the mnemo skill says when to ask and what shape to fill in.",
		],
		annotations: { destructiveHint: false, idempotentHint: true },
		parameters: Type.Object({
			key: Type.Optional(Type.String({ description: "Document key; defaults to `path`" })),
			text: Type.Optional(Type.String({ description: "Markdown content" })),
			markdown: Type.Optional(Type.String({ description: "Alias of `text`" })),
			path: Type.Optional(
				Type.String({ description: "File in the project to read and send, e.g. .mnemo/pooler-index-move.md" }),
			),
			bank: Type.Optional(Type.String()),
			summary: Type.String({
				description:
					"Required retrieval digest: what the document is about, the decisions, the identifiers " +
						"someone will search by. Not a copy of the heading and not a new fact",
			}),
		}),
		async execute(_id, params, signal, _onUpdate, ctx) {
			const { cred, bank } = target(ctx, params.bank);
			const root = projectRoot(ctx.cwd);
			// Путь файла дешевле, чем перепечатать содержимое в аргумент: одно движение вместо двух.
			const markdown = params.path
				? readFileSync(join(root, params.path), "utf8")
				: (params.text ?? params.markdown);
			const key = params.key ?? params.path;
			const summary = params.summary?.trim();
			if (!key || !markdown) {
				throw new MnemoError("mnemo_put needs `path`, or `key` with `markdown`");
			}
			// summary обязательна: по ней документ находят, когда в тексте нет ни одного
			// термина запроса. Это выжимка от агента, а не копия заголовка.
			if (!summary) {
				throw new MnemoError(
					"mnemo_put needs `summary`: a short retrieval digest — what the document is about, the " +
						"decisions, the identifiers someone will search by",
				);
			}
			// Без h1 документ теряет контекст в выдаче: чанк прилетает без заголовка, и читатель не знает, о чём он.
			if (!/^# \S/m.test(markdown)) {
				throw new MnemoError(
					`a document without an h1 is rejected: the first line must be \`# <what this is>\`. ` +
						`The mnemo skill has the shape to fill in.`,
				);
			}
			const res = (await call(
				cred,
				docPath(bank, key),
				{
					method: "PUT",
					headers: { "content-type": "application/json" },
					body: JSON.stringify({ summary, text: markdown }),
				},
				signal,
			)) as { status: string; generation: number; unchanged: boolean };
			return {
				content: [
					{
						type: "text",
						text: res.unchanged
							? `${key}: content unchanged`
							: `${key}: accepted, status ${res.status}, revision ${res.generation}. ` +
								`Readiness: mnemo_list with status=ready.`,
					},
				],
				details: { key, status: res.status, generation: res.generation },
			};
		},
	});
}