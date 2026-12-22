import assert from "node:assert/strict";
import { test } from "node:test";
import { formatSearch } from "./search.ts";

function response(...texts) {
	return {
		items: texts.map((markdown, i) => ({
			document_key: `notes/${i}.md`, chunk_no: i + 1, heading_path: "", markdown,
			status: "ready", updated_at: null, tokens: 300, dense_cos: 0.569, fts_rank: 1, matched_by: "both",
		})),
		doc_count: texts.length, weak: false, matched_terms: ["no_color"], truncated: false,
	};
}

function page(res, query, offset) {
	const json = formatSearch(res, query, offset);
	assert.ok(Buffer.byteLength(json) <= 3600);
	const result = JSON.parse(json);
	assert.equal(result.found, result.items.length);
	for (const item of result.items) {
		assert.ok(item.snippet.isWellFormed());
		assert.ok(res.items[item.n - 1].markdown.includes(item.snippet));
	}
	return result;
}

test("пять источников: приоритет первого, UTF-8 и экранирование учтены", () => {
	const res = response(...Array(5).fill('Текст "цитаты".\n'.repeat(100) + 'NO_COLOR в конце'));
	const r = page(res, "Где задаётся no_color?");
	assert.deepEqual(r.items.map(i => i.doc), res.items.map(i => i.document_key));
	assert.ok(r.items.every(i => i.truncated && i.snippet.includes("NO_COLOR")));
	assert.ok(r.items[0].snippet.length > r.items[4].snippet.length);
	assert.equal(r.truncated, false);
	assert.equal(r.items[0].cos, 0.57);
});

test("буквальное совпадение сохраняется даже на границе окна и после эмодзи", () => {
	for (const term of ["SKIP LOCKED", "foo.bar[1]+", "НЕТ_ЦВЕТА"]) {
		const res = response("🙂".repeat(597) + term + " 📜".repeat(360));
		const [item] = page(res, term.toLowerCase()).items;
		assert.ok(item.snippet.includes(term));
		assert.ok(Array.from(item.snippet).length <= 600);
	}
});

test("нет совпадения: начало чанка, полный короткий текст и сигналы API", () => {
	const res = response("# Раздел\n" + "слово ".repeat(200), "Целиком");
	res.weak = res.truncated = true;
	const r = page(res, "что-то другое");
	assert.ok(r.weak && r.truncated && r.items[0].snippet.startsWith("# Раздел"));
	assert.equal(r.items[0].section, "Раздел");
	assert.equal(r.items[1].truncated, false);
	assert.equal(r.next_offset, undefined);
	assert.equal(page(response(), "пусто").found, 0);
});

test("длинные ключи: продолжение не меняет порядок и не теряет источники", () => {
	const res = response(...Array(12).fill('\\"🦊'.repeat(300)));
	res.matched_terms = Array(200).fill("термин");
	for (const item of res.items) {
		item.document_key += "x".repeat(900);
		item.heading_path = "📚".repeat(500);
	}
	const seen = [];
	let offset = 0;
	do {
		const r = page(res, "🦊", offset);
		assert.ok(r.matched_terms_truncated && r.found > 0);
		assert.equal(r.truncated, r.next_offset !== undefined);
		seen.push(...r.items.map(it => it.doc));
		offset = r.next_offset;
		if (offset !== undefined) assert.equal(offset, seen.length);
	} while (offset !== undefined);
	assert.deepEqual(seen, res.items.map(it => it.document_key));
});
