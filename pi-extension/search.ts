import { Buffer } from "node:buffer";

type SearchItem = {
	document_key: string;
	status: string;
	updated_at: string | null;
	chunk_no: number;
	heading_path: string;
	markdown: string;
	tokens: number;
	dense_cos: number | null;
	fts_rank: number | null;
	matched_by: string;
};

export type SearchResponse = {
	items: SearchItem[];
	returned_tokens: number;
	truncated: boolean;
	doc_count: number;
	weak: boolean;
	matched_terms: string[];
};

// context-mode заменяет ответ свыше 4 КиБ указателем. Считаем JSON вместе с экранированием.
const SEARCH_BYTES = 3600;

function passage(markdown: string, query: string) {
	const text = markdown.trim().replace(/\n{3,}/g, "\n\n");
	const chars = Array.from(text);
	// Позиция в исходном тексте: смена регистра может менять длину строки.
	const literal = (s: string) => new RegExp(s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"), "iu").exec(text);
	const identifier = query.match(/[\p{L}\d]+(?:[._-][\p{L}\d]+)+/u)?.[0];
	const hit = literal(query.trim()) ?? (identifier && literal(identifier));
	const at = hit ? Array.from(text.slice(0, hit.index)).length : 0;
	const width = hit ? Array.from(hit[0]).length : 0;
	return (limit: number) => {
		if (chars.length <= limit) return { snippet: text, truncated: false };
		const before = Math.max(0, Math.min(Math.floor(limit / 3), limit - width));
		let start = Math.max(0, Math.min(at - before, chars.length - limit));
		let end = start + limit;
		// Сдвигаем края до пробела, не вырезая совпадение или длинный идентификатор.
		if (start && !/\s/.test(chars[start - 1])) {
			const gap = chars.slice(start, Math.min(at, start + 24)).findIndex(c => /\s/.test(c));
			if (gap >= 0) start += gap + 1;
		}
		if (end < chars.length && !/\s/.test(chars[end])) {
			const gap = chars.slice(Math.max(at + width, end - 24), end).reverse().findIndex(c => /\s/.test(c));
			if (gap >= 0) end -= gap + 1;
		}
		return { snippet: chars.slice(start, end).join("").trim(), truncated: true };
	};
}

export function formatSearch(res: SearchResponse, query: string, offset = 0): string {
	const matches = res.items.slice(offset);
	const windows = matches.map(it => passage(it.markdown, query));
	const items = matches.map((it, i) => {
		const heading = it.heading_path || it.markdown.match(/^#+[ \t]*(.*)$/m)?.[1].trim() || "";
		const section = Array.from(heading);
		return {
			n: offset + i + 1,
			doc: it.document_key,
			chunk: it.chunk_no,
			tokens: it.tokens,
			cos: it.dense_cos === null ? null : Math.round(it.dense_cos * 100) / 100,
			lexical: it.fts_rank !== null,
			matched_by: it.matched_by,
			updated: it.updated_at,
			status: it.status,
			section: section.length > 120 ? section.slice(0, 119).join("") + "…" : heading,
			...windows[i](96),
		};
	});
	const terms = res.matched_terms.slice();
	while (Buffer.byteLength(JSON.stringify(terms)) > 800) terms.pop();
	const encode = () => JSON.stringify({
		found: items.length, weak: res.weak, doc_count: res.doc_count, matched_terms: terms,
		matched_terms_truncated: terms.length < res.matched_terms.length || undefined,
		truncated: res.truncated || items.length < matches.length,
		next_offset: items.length < matches.length ? offset + items.length : undefined,
		items,
	});

	// Сначала резервируем место всем источникам, затем отдаём остаток по рангу.
	while (Buffer.byteLength(encode()) > SEARCH_BYTES) {
		if (items.length <= 1) throw new Error("mnemo_search: document key too large to display safely");
		items.pop();
	}
	for (const [i, item] of items.entries()) {
		if (!item.truncated) continue;
		for (const size of [600, 480, 360, 240, 160, 120, 96]) {
			Object.assign(item, windows[i](size));
			if (Buffer.byteLength(encode()) <= SEARCH_BYTES) break;
		}
	}
	return encode();
}
