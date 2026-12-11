---
name: mnemo
description: How this project's mnemo knowledge base works — the mnemo_search / mnemo_get / mnemo_list / mnemo_put tools. Open it when the answer may already be written down, when the user asks what changed recently, when a stored note is wrong, when the user approves a plan you are about to implement, when you have research or a decision worth keeping, or before you finish work that produced one.
---

# mnemo knowledge base

The bank holds what the repository does not: design notes with their reasoning, past decisions,
vendor quirks, runbooks. Documents are markdown keyed by path, so `sections/replication.md` is an
ordinary key.


## Record what the next session will need

Test: would a future session waste work without this? A chosen approach and its
reasons, research you did not get from the repository, a plan the user approved.
A small fix, a routine step, a passing observation — no.
If yes, stop and ask. Never put a document in the bank before the user says yes.

1. Look in `.mnemo/` first; the same work may already be recorded.
2. Report: the decisions you took, the reasons, what you rejected and why. One
   question, not a memo — the user answers yes or no.
3. Wait. Write `.mnemo/<slug>.md` only after the user agrees, then send it to
3. Wait. Write `.mnemo/<slug>.md` only after the user agrees, then send it to
   the bank: `mnemo_put` with `path = .mnemo/<slug>.md` and a `summary`. The
   file is read from disk, so nothing is written twice.

   `mnemo_put` rejects a document without an `h1`, so the file starts with
   `# <what this is>` and carries `Status:`, one `h2` per section — in the
   language of the document. An initiative goes in before the code; research
   goes in while it is still fresh.

The file is the source of truth: a human reads it in diffs, the next session
reads it instead of starting over. When the recorded work changes or completes,
edit the same file, note what was superseded and why, and send it again. Never
create a second file for the same work. A yes covers that document: a later
revision — an update, a correction — needs no fresh ask.

Before you finish: if the test above said yes, the task is not done until you
have asked — and, if the answer was yes, until the file is written and
`mnemo_put` has succeeded.
## Retrieving

- Start with `mnemo_search`: hybrid dense + full-text, so a Russian query finds English text and
  vice versa. One element per document — `matched_by` says where it came from: `chunk` (the text),
  `key_summary` (only `key`/`summary`) or `both`. The result is JSON — `found`, `weak`,
  `matched_terms`, `doc_count`, and `items[]` with `doc`, `chunk`, `tokens`, `cos`, `lexical`,
  `matched_by`, `updated`, `status`, `section`, `snippet` and `truncated`; a snippet is a passage,
  not the document. `weak: true` means nothing matched for sure — the items are only the nearest
  chunks, so retry with the vocabulary the documents themselves would use. `matched_terms` are the
  query words the bank contains: only a couple of them (a stopword, say) means the answer is not
  there, even when `weak` is false. If the answer is split across chunks, `mnemo_outline` by that
  `doc` finds the rest.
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

- `mnemo_put` takes three required fields: `key`, `summary` and `text`. It reads the file from
  disk when given `path`, and takes the body directly otherwise. Processing is asynchronous:
  `mnemo_list` shows `pending` until the document is `ready`, and only then does search reach it —
  a document you just put is absent from search by design, not missing.
- `summary` is a short retrieval digest, not a copy of the heading and not a new fact: the subject,
  the decisions, the identifiers someone will search by. The document is found by `key`, by the
  meaning of `summary`, and by `text` — a thin `summary` leaves the first two ways unused.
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