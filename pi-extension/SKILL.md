---
name: mnemo
description: How this project's mnemo knowledge base works — the mnemo_search / mnemo_get / mnemo_list / mnemo_put tools. Use when the answer may already be written down (past decisions, vendor behaviour, fixes, runbooks), when the user asks what changed recently, or when a stored note turns out to be wrong.
---

# mnemo knowledge base

The bank holds what the repository does not: design notes with their reasoning, past decisions,
vendor quirks, runbooks. Documents are markdown keyed by path, so `sections/replication.md` is an
ordinary key.

## Retrieving

- Start with `mnemo_search`: hybrid dense + full-text, so a Russian query finds English text and
  vice versa. The result is JSON — `found`, `doc_count`, and `items[]` with `doc`, `chunk`, `tokens`,
  `updated`, `status`, `section`, `snippet` and `truncated`; a snippet is a passage, not the document.
- Narrow with `path_prefix` ("adpg18/") when the project inside the bank is already known, and with
  `since` (a date) for what changed after the last session. `updated` on a hit says when the fact was
  written — trust it over your recollection, and say so when it is old.
- `mnemo_outline <key>` before `mnemo_get` on a long document: sections with their chunk numbers,
  cheap enough to always ask first.

- `mnemo_get <key>` when the snippet is the right passage but the answer needs what surrounds it.
  Long documents arrive in parts; the tail names the offset to continue from.
- `mnemo_list` for coverage and recency. Every line is path, title, status and last change — enough
  to decide what to read in full without opening it.

## Storing

- `mnemo_put <key> <markdown>` for a decision with its reasoning, a finding, a runbook, a
  correction. Processing is asynchronous: `mnemo_list` shows `pending` until the document is
  `ready`, and only then does search reach it.
- This is also the correction mechanism: when a retrieved document proves wrong or stale, put a
  document stating what it claimed and what is actually true. The newer revision supersedes it.

## Not for

- The conversation itself — session history is not the bank.
- Secrets: the service key lives outside the prompt. Never write a key or a password into a
  document, and never ask the user to paste one into a tool argument.
- Bulk copies of repository files. The bank is for knowledge, not for mirroring source.

## When it fails

- `key rejected (401)` — the key was revoked or is wrong; the user has to issue a new one.
- `not allowed (403)` — an admin operation with a bank-scoped key.
- `bank or document not found (404)` — wrong bank or key; `mnemo_list` shows what exists.
- `no bank for this directory` — the project has no `.pi/mnemo.json`; the bank belongs to the
  project, not the machine.