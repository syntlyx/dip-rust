---
description: Markdown authoring style guide that optimizes for consistency and minimizes token consumption by enforcing rules such as compact tables, limiting new lines, extra spaces, and allowing long lines — assuming the user reads a preview instead of the raw source.
paths:
  - "**/*.md"
---

# Markdown Style Guide

These rules apply to every markdown file produced (READMEs, design docs, ADRs, in-repo notes). They keep diffs small, IDE soft-wrap clean, and token usage low. Files are checked with `markdownlint`, so treat every rule as a hard constraint.

## Paragraphs and Line Wrapping

- One paragraph is one physical line. Never hard-wrap body prose at 80/100/120 cols — IDEs soft-wrap for humans, and extra newlines waste tokens for AI readers.
- Separate paragraphs, headings, lists, tables, code blocks, and block quotes with exactly one blank line. Never two.
- No trailing whitespace. The file ends with exactly one newline.
- Indent with spaces, never tabs, including inside code blocks. For tab-only formats (`Makefile`, Go), wrap the code block in `<!-- markdownlint-disable MD010 -->` and `<!-- markdownlint-enable MD010 -->` comments.

## Headings

- Use ATX (`#`, `##`, `###`) with one space after the hashes, never underline-style.
- The document must have exactly one top-level heading (`#`) which serves as document title.
- The top-level heading must be the first line of the file or the first line after the frontmatter. Nothing else precedes it — no block quote, no paragraph.
- Never skip levels (`##` → `###`, not `##` → `####`).
- `Title Case` for headings (`## Build Mechanics`); long, sentence-like headings may use `Sentence case`.
- No trailing punctuation in headings (`.`, `,`, `;`, `:`, `!`). A trailing `?` is fine.
- Sibling headings (same parent) must have different text. The same text under different parents is allowed.
- Exactly one blank line above and below every heading, including between the frontmatter and the title.
- The maximum number of characters for headings is 80.

## Tables

- Compact: one space inside each pipe, no padding spaces to align columns. Leading and trailing pipes on every row.
- Separator row uses `---` per column, not aligned or extended dashes (`| ----- |`), and always with spaces around the dashes.
- Header row is required. Every row has the same number of cells.
- Escape a literal pipe inside a cell as `\|`, including inside code spans.
- Example:

  ```md
  | Term | Meaning |
  | --- | --- |
  | Website | A user-facing website page surface. |
  ```

## Lists

- Use `-` for unordered lists. Never `*` or `+`.
- One space after the list marker (`- item`, `1. item`).
- Numbered lists for sequences only (steps, ordered priorities). Keep numbering consistent within a list: all `1.`, or counting up.
- Bold lead-in pattern for definition-style bullets: `- **Term**: Body text...` — colon after the bold term, then a space, then the body text.
- Sub-list indentation is 2 spaces per level, not 4. Under a numbered item, align with the item text instead (3 spaces after `1.`).

## Code Blocks

- Fenced blocks only, never indented. Fences are three backticks, never tildes `~`. Use four or more backticks only to nest a fence.
- Every fenced code block must declare a language. Never a bare fence with nothing after the opening backticks.
  - Use `text` as the default fallback — use it for ASCII trees, file-path templates, free-form output, or string templates that aren't valid in any real language.
  - Use `bash` as the default for shell commands and CLI invocations (including `pnpm`, `next`, `git`, etc.).
- No `$` prompt prefix in shell blocks, unless the same block also shows the command's output.
- Exactly one blank line before every code block. (After is governed by the standard "one blank line between blocks" rule.)
- Inside code blocks: no trailing whitespace, no comments narrating what the code does (only why, when non-obvious).
- The maximum number of characters for a code block line is 120.

## Inline Formatting

- Backticks for any identifier: file paths (`some-file.ts`), env vars (`FOO_BAR`), code symbols (`fooBar`), URLs not meant to be clickable (`example.local/test`), and CLI flags (`--port`).
- Use asterisk style for bold/strong and italics emphasis. Never underscores `_`.
  - Bold (`**…**`) for emphasis on key terms when first introduced or in definition lists. Don't bold for decoration.
  - Italics (`*…*`) sparingly, for true semantic emphasis.
- Never use a line of bold or italic text as a pseudo-heading. Use a real heading.
- Clickable URLs may be written bare (`https://example.com`) when no label is needed. Otherwise `[label](url)` with descriptive text — never "here" or "link".
- Em-dash `—` (not `--` or ` - `) for parenthetical clauses.
- Arrow `→` for transformations and mappings (`source → destination`).
- Smart ellipsis `…` is fine inline; in code blocks use `...` if the language requires ASCII.

## Block Quotes

- Use `>` for asides, status banners, callouts, and implementation notes.
- Doc-level metadata sits in a single block quote directly below the title, never above it: `> Status: Draft · Owner: X · Last updated: YYYY-MM-DD` with `·` separators.
- Multi-line block quotes: every line starts with `>` and one space. No bare `>` lines unless separating paragraphs inside the quote.
- Never separate two block quotes with only a blank line. Merge them into one or put other content between them.

## Checklists

- GitHub-style `- [ ]` for actionable items the reader is expected to tick.
- `- [x]` for completed items kept for the historical record.

## Filenames and Paths

- New files are lowercase `snake_case` (`custom_lib.rs`, not `CustomLib.rs` or `custom-lib.rs`). Existing files keep their names, and conventional names keep their casing (`README.md`, `CLAUDE.md`, `SKILL.md`).
- Reference paths from the repo root (`docs/ARCHITECTURE.md`, `crates/api/Cargo.toml`).
