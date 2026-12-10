/**
 * Расширение pi: база знаний mnemo.
 *
 * Четыре инструмента: поиск, выкачка документа целиком, список документов
 * (в том числе «что изменилось за период») и загрузка. Всё уходит в HTTP API
 * сервиса. Строки, которые читает модель, — на английском; комментарии —
 * по-русски, потому что читают их разработчики.
 *
 * Настройка — см. README.md рядом с этим файлом.
 */

import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { Type } from "typebox";
import { readFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";

type Credentials = { baseUrl?: string; apiKey?: string; bank?: string };

const CONFIG_PATH = join(homedir(), ".config", "mnemo", "credentials.json");

/**
 * Адрес и ключ: сначала переменные окружения, потом файл.
 *
 * Env — для разового запуска против другого сервиса; файл — чтобы ключ не
 * лежал в shell-rc и не уезжал в историю команд. Файл с правами 0600: ключ
 * даёт доступ ко всему банку.
 *
 * Читаются при первом обращении, а не при загрузке расширения: без настройки
 * pi должен запускаться нормально, а не падать на старте сессии.
 */
function readCredentials(): Required<Credentials> {
	let fromFile: Credentials = {};
	try {
		fromFile = JSON.parse(readFileSync(CONFIG_PATH, "utf8")) as Credentials;
	} catch (err) {
		// Нет файла — не ошибка, если всё задано через env.
		if ((err as NodeJS.ErrnoException).code !== "ENOENT") throw err;
	}
	const fromEnv: Credentials = {
		baseUrl: process.env.MNEMO_BASE_URL,
		apiKey: process.env.MNEMO_API_KEY,
		bank: process.env.MNEMO_BANK,
	};
	const merged: Credentials = { ...fromFile };
	for (const [k, v] of Object.entries(fromEnv)) if (v !== undefined) merged[k] = v;

	if (!merged.baseUrl || !merged.apiKey) {
		throw new Error(
			`mnemo: no address or key configured. Expected ${CONFIG_PATH} like ` +
				`{"baseUrl":"http://host:8090","apiKey":"mnemo_…","bank":"…"} ` +
				`or the MNEMO_BASE_URL and MNEMO_API_KEY environment variables.`,
		);
	}
	return { baseUrl: merged.baseUrl, apiKey: merged.apiKey, bank: merged.bank };
}

let cached: Required<Credentials> | undefined;
function credentials(): Required<Credentials> {
	return (cached ??= readCredentials());
}

/** Ошибку сервиса показываем моделью текстом, а не стектрейсом. */
class MnemoError extends Error {}

async function call(path: string, init: RequestInit, signal?: AbortSignal): Promise<unknown> {
	const cred = credentials();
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
	return `/v1/banks/${encodeURIComponent(bank)}/documents/${key
		.split("/")
		.map(encodeURIComponent)
		.join("/")}`;
}

type SearchItem = {
	document_key: string;
	chunk_no: number;
	heading_path: string;
	markdown: string;
	tokens: number;
};

function fmtItems(items: SearchItem[]): string {
	if (items.length === 0) return "nothing found";
	return items
		.map((it, i) => {
			const where = it.heading_path ? ` › ${it.heading_path}` : "";
			return `[${i + 1}] ${it.document_key}${where} (chunk ${it.chunk_no}, ${it.tokens} tokens)\n${it.markdown.trim()}`;
		})
		.join("\n\n");
}

export default function mnemoExtension(pi: ExtensionAPI) {
	const bankOf = (given?: string) => given ?? credentials().bank;

	pi.registerTool({
		name: "mnemo_search",
		label: "mnemo: search",
		description:
			"Hybrid search over the knowledge base: BGE-M3 dense vectors plus full-text search, merged with RRF. " +
			"Accepts Russian and English questions alike. Returns the matched chunks in full.",
		promptSnippet: "Search the project knowledge base (Russian or English query)",
		promptGuidelines: [
			"Use mnemo_search when the user asks about project knowledge, internal docs, decisions or past work that may live in the knowledge base.",
		],
		annotations: { readOnlyHint: true, idempotentHint: true },
		parameters: Type.Object({
			query: Type.String({ description: "Question or phrase, Russian or English" }),
			bank: Type.Optional(Type.String({ description: "Knowledge bank; defaults to the configured one" })),
			limit: Type.Optional(Type.Number({ description: "How many chunks to return (default 5)" })),
		}),
		async execute(_id, params, signal) {
			const res = (await call(
				`/v1/banks/${encodeURIComponent(bankOf(params.bank))}/search`,
				{
					method: "POST",
					headers: { "content-type": "application/json" },
					body: JSON.stringify({ query: params.query, limit: params.limit ?? 5 }),
				},
				signal,
			)) as { items: SearchItem[]; returned_tokens: number; truncated: boolean };
			return {
				content: [{ type: "text", text: fmtItems(res.items) }],
				details: {
					bank: bankOf(params.bank),
					returnedTokens: res.returned_tokens,
					truncated: res.truncated,
					items: res.items,
				},
			};
		},
	});

	pi.registerTool({
		name: "mnemo_get",
		label: "mnemo: document",
		description:
			"Fetch a whole document by key — the markdown of its latest uploaded revision. " +
			"Pairs with mnemo_search: the document_key of a hit is the document key.",
		promptSnippet: "Fetch a document found by search, whole",
		annotations: { readOnlyHint: true, idempotentHint: true },
		parameters: Type.Object({
			key: Type.String({ description: "Document key, as returned by search" }),
			bank: Type.Optional(Type.String()),
		}),
		async execute(_id, params, signal) {
			const doc = (await call(docPath(bankOf(params.bank), params.key), { method: "GET" }, signal)) as {
				key: string;
				markdown: string;
				generation: number;
				active_generation: number;
			};
			// Ревизия новее индексной — в поиске её ещё нет, и это стоит сказать.
			const stale =
				doc.generation === doc.active_generation
					? ""
					: `\n[revision ${doc.generation} is not indexed yet; the index holds ${doc.active_generation}]\n`;
			return {
				content: [{ type: "text", text: stale + doc.markdown }],
				details: { key: doc.key, generation: doc.generation, activeGeneration: doc.active_generation },
			};
		},
	});

	pi.registerTool({
		name: "mnemo_list",
		label: "mnemo: list documents",
		description:
			"List a bank's documents, newest change first. With since/before — a change window " +
			'("what was uploaded or modified since …"); with status — only documents in that state.',
		promptSnippet: "List a bank's documents, including changes over a period",
		annotations: { readOnlyHint: true, idempotentHint: true },
		parameters: Type.Object({
			bank: Type.Optional(Type.String()),
			since: Type.Optional(Type.String({ description: "RFC3339 or YYYY-MM-DD, inclusive" })),
			before: Type.Optional(Type.String({ description: "RFC3339 or YYYY-MM-DD, exclusive" })),
			status: Type.Optional(
				Type.String({ description: "pending | processing | ready | failed; all by default" }),
			),
			limit: Type.Optional(Type.Number({ description: "How many documents to return (default 50)" })),
		}),
		async execute(_id, params, signal) {
			const q = new URLSearchParams();
			if (params.since) q.set("since", params.since);
			if (params.before) q.set("before", params.before);
			if (params.status) q.set("status", params.status);
			q.set("limit", String(params.limit ?? 50));
			const res = (await call(
				`/v1/banks/${encodeURIComponent(bankOf(params.bank))}/documents?${q}`,
				{ method: "GET" },
				signal,
			)) as {
				documents: {
					key: string;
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
					`${d.key}\t${d.status}\t${d.updated_at}\t${d.bytes} B` +
					(d.last_error ? `\terror: ${d.last_error}` : ""),
			);
			return {
				content: [{ type: "text", text: rows.length ? rows.join("\n") : "nothing changed in this window" }],
				details: { bank: bankOf(params.bank), count: res.documents.length, documents: res.documents },
			};
		},
	});

	pi.registerTool({
		name: "mnemo_put",
		label: "mnemo: put document",
		description:
			"Upload or replace a document. The body is markdown as-is; the key is a string and slashes " +
			'are fine, so "sections/replication.md" is a valid key. Processing is asynchronous: readiness ' +
			"shows up in mnemo_list with status=ready.",
		promptSnippet: "Upload a document into the knowledge base",
		annotations: { destructiveHint: false, idempotentHint: true },
		parameters: Type.Object({
			key: Type.String({ description: "Document key" }),
			markdown: Type.String({ description: "Markdown content" }),
			bank: Type.Optional(Type.String()),
		}),
		async execute(_id, params, signal) {
			const res = (await call(
				docPath(bankOf(params.bank), params.key),
				{ method: "PUT", headers: { "content-type": "text/markdown" }, body: params.markdown },
				signal,
			)) as { status: string; generation: number; unchanged: boolean };
			return {
				content: [
					{
						type: "text",
						text: res.unchanged
							? `${params.key}: content unchanged`
							: `${params.key}: accepted, status ${res.status}, revision ${res.generation}. ` +
								`Readiness: mnemo_list with status=ready.`,
					},
				],
				details: { key: params.key, status: res.status, generation: res.generation },
			};
		},
	});
}