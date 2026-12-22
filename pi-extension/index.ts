/**
 * Расширение pi: база знаний mnemo — пять инструментов поверх HTTP API сервиса.
 * Строки, которые читает модель, — на английском; комментарии — по-русски.
 */

import type { ExtensionAPI, ExtensionContext } from "@earendil-works/pi-coding-agent";
import { Type } from "typebox";
import { existsSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { formatSearch, type SearchResponse } from "./search.ts";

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
 * Адрес, ключ и банк: по каждому полю приоритет окружение → файл проекта.
 * Читается на каждый вызов, а не при загрузке расширения: сессия может сменить
 * рабочую директорию, а pi должен запускаться и без настройки.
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

/** Столько символов документа за один вызов: больше одного вызова в контекст не влезает. */
const GET_CAP_CHARS = 24_000;

export default function mnemoExtension(pi: ExtensionAPI) {
	// Банк инструмента перекрывает проектный.
	const target = (ctx: ExtensionContext, given?: string) => {
		const cred = settings(ctx);
		return { cred, bank: given ?? cred.bank };
	};

	pi.registerTool({
		name: "mnemo_search",
		label: "mnemo: search",
		description:
			// В description только то, что меняет поведение: устройство (модель, RRF), перечень полей,
			// «когда звонить» (это в promptGuidelines) и советы про повтор — не сюда. Петля
			// «записал → нашёл» держится намеренно: без неё поиск — справочник, которым можно
			// пренебречь и ответить по памяти.
			"The project's knowledge base: what was decided and why, what was measured, how it is done " +
			"here — not the code. What mnemo_put records is what you find here later. " +
			"matched_terms lists the query words the bank contains. " +
			"snippet is a passage; mnemo_outline and mnemo_get give the rest.",
		promptSnippet: "Search the project knowledge base (Russian or English query)",
		promptGuidelines: [
			"Call mnemo_search at the start of a non-trivial task and before answering questions about project history, decisions, vendor behaviour or past fixes: the bank holds what the repository does not.",
		],
		annotations: { readOnlyHint: true, idempotentHint: true },
		parameters: Type.Object({
			query: Type.String({ description: "Question or phrase, Russian or English" }),
			bank: Type.Optional(Type.String({ description: "Bank other than this project's default" })),
			limit: Type.Optional(Type.Number({ description: "How many chunks to return (default 5)" })),
			offset: Type.Optional(Type.Integer({ minimum: 0, description: "Continue with next_offset; keep the same query, limit and filters" })),
			path_prefix: Type.Optional(
				Type.String({
					description:
						"Only documents whose key starts with this, e.g. \"adpg18/\"",
				}),
			),
			since: Type.Optional(
				Type.String({
					description:
						"Only documents changed at or after this date (RFC3339 or YYYY-MM-DD)",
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
			)) as SearchResponse;
			return {
				content: [{ type: "text", text: formatSearch(res, params.query, params.offset) }],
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
			"List a document's sections with chunk numbers, before pulling text. A search hit is one " +
			"chunk: this says whether the section you need is in the document at all.",
		promptSnippet: "Outline a document: sections with chunk numbers",
		promptGuidelines: [
			"Call mnemo_outline before mnemo_get on a long document: it says which chunk holds the section you need.",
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
			"Fetch a document whole, by key — a search hit was a passage, not the file. " +
			"Long documents arrive in parts; the tail names the offset to pass to from.",
		promptSnippet: "Fetch a document found by search, whole",
		promptGuidelines: [
			"Use mnemo_get when a passage looks right but the answer needs the whole document.",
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
			// Индекс может отстать от последней ревизии: в поиске её ещё нет.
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
			"List a bank's documents, newest change first: key, title, status, last change. " +
			"since/before answer what changed in a window; status=failed lists what the worker could not " +
			"process. Metadata, not content — for what they say use mnemo_search.",
		promptSnippet: "List a bank's documents, including changes over a period",
		promptGuidelines: [
			"Use mnemo_list when the question is about coverage or recency — what exists, what changed recently, what failed to process.",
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
		description: "Save or update a project note. Use the same path for revisions. Indexing is asynchronous.",
		promptSnippet: "Save a project note or update its draft",
		promptGuidelines: [
			"Start a draft for substantial research, an approved plan (before coding), or a lasting decision. " +
				"Write .mnemo/<slug>.md with Status: in-progress and call mnemo_put(path, summary) without asking. " +
				"Update and republish that draft when findings or decisions change.",
			"Before marking a note completed, rejected or superseded, ask the user to confirm the document and status. " +
				"Without confirmation, keep its current status.",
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
				description: "Topic, findings and searchable identifiers from the note.",
			}),
		}),
		async execute(_id, params, signal, _onUpdate, ctx) {
			const { cred, bank } = target(ctx, params.bank);
			const root = projectRoot(ctx.cwd);
			const markdown = params.path
				? readFileSync(join(root, params.path), "utf8")
				: (params.text ?? params.markdown);
			const key = params.key ?? params.path;
			const summary = params.summary?.trim();
			if (!key || !markdown) {
				throw new MnemoError("mnemo_put needs `path`, or `key` with `markdown`");
			}
			// Без summary документ не находят: в тексте может не быть ни одного термина запроса.
			if (!summary) {
				throw new MnemoError(
					"mnemo_put needs `summary`: a short retrieval digest — what the document is about, the " +
						"decisions, the identifiers someone will search by",
				);
			}
			// Без h1 чанк прилетает в выдачу без заголовка, и о чём он — непонятно.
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