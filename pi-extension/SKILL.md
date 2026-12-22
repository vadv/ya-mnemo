---
name: mnemo
description: Search project knowledge at the start of substantial work. Keep plans, decisions and research up to date as in-progress drafts. Confirm final statuses with the user.
---

# mnemo

## Keep one note per topic

- Search the bank and check `.mnemo/` first. Reuse the same file and key. Compare
  conflicting copies before overwriting either. Never reopen a final note on your own.
- At the start of substantial research, before coding an approved plan, or when making
  a lasting decision, create or update `.mnemo/<slug>.md` as `in-progress` without asking. Skip routine
  fixes, chat logs, secrets and copies of source files. Respect requests not to record.
- Start with `# <subject>`, `Status: in-progress` and `Updated: YYYY-MM-DD` on separate
  lines. Write in the project's language. Distinguish proposals from verified results.
- Update the draft when a decision, evidence, blocker or next step changes. Refresh
  `Updated:` and publish each meaningful revision with `mnemo_put(path, summary)`.
  Summarize the finding, reason and searchable identifiers. Report the path or upload error.

## The user chooses the outcome

When an outcome is clear, save the evidence in the draft. Ask one short question in the
user's language naming the document, proposed status and reason. For example:
“Tests passed. Mark `search.md` as `completed`?”

- `completed`: work finished and verified. Include the checks.
- `rejected`: approach ruled out. Explain why.
- `superseded`: decision replaced. Link to the replacement.

Set and publish a final status only after the user confirms that document and status.
Silence, passing tests and approval of the work do not confirm a status. If unsure,
keep the draft. Do not ask again unless the outcome changes.

## Read the evidence

- `mnemo_search`: use `path_prefix` or `since` to narrow the search. `weak`, generic
  `matched_terms` or a `key_summary` match alone do not establish a fact. Snippets
  can start mid-chunk. Repeat the query and filters with `offset: next_offset` for more.
- `mnemo_outline(key)` shows sections. Use it before `mnemo_get(key)` on long notes;
  continue with the returned `from`. Check the date and status. Drafts are provisional;
  rejected and superseded approaches are not current guidance.
- `mnemo_list` shows recent changes and indexing errors. API `status` is indexing only.
  Until `ready`, search may show the previous revision. `ready` is not user approval.
