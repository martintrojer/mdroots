# Changelog

All crates share one version. `mdroots` (the library) and `mdroots-cli` (the
`mdroots` binary) are the public crates; the `mdroots-*` crates they depend
on are internal and pinned to the exact version.

## 0.4.4

- **Bug fixes & reliability** (PRs #18–#24):
  - **SQLite WAL cold-herd race (#24):** processes starting at once on an
    empty cache no longer fail with `database is locked` or silently fall
    back to an in-memory index. Switching a new SQLite file to WAL skips
    `busy_timeout`, so opening the registry and a root's DB now retries
    until the busy timeout expires.
  - **CLI & packaging (#20):** `--help` / `-h` after `--` is now treated
    as a query instead of usage; silent write failures only suppress
    `BrokenPipe` (full-disk stdout writes report an error); fixed Arch repo
    page title in packaging script.
  - **Syntax & frontmatter (#23):** fixed JSON `\b`/`\f` string escapes,
    TOML dotted keys, and multiline headers.
  - **Core & resolution (#18):** fixed `..` path canonicalization,
    `c#.md` code mentions, and MkDocs HTML comment handling.
  - **Root discovery & SQLite index (#21):** fixed concurrent cache-dir
    write-probe races, GC duplicate entries, loose-root rate overrides,
    conflict duplicates, and `.mdrootsignore` parity.
  - **Facade & LSP (#19, #22):** fixed broken-link diagnostic severity
    mismatch, loose-root `link_dirs` persistence across peer workspaces,
    duplicate flow-map fixes, and `mdroots.query` missing paths through
    symlinks.

## 0.4.3

- **Major performance release** across LSP, CLI, core indexing, syntax,
  and resolution (15 low-risk performance PRs, all verified with
  cross-family differential fuzzing and updated benchmark numbers in
  `README.md` and [docs/research/benchmark.md](docs/research/benchmark.md)):
  - **Incremental `MemStore` cache patching** (#6): same-key edits patch
    backlinks, diagnostic policy, and convention vote caches in place
    instead of rebuilding whole-vault caches on every keystroke
    (148×–4,176× faster post-edit LSP responses).
  - **LSP completion, symbols, viewport, and hub notes** (#3, #10, #13):
    zero-stat top-K completion & `workspace/symbol` (139×–1,780×),
    fast `codeLens` backlink counting & single-cursor link lookup
    (14×–25×), and viewport-filtered `codeAction` / `inlayHint`
    (23×–1,360×).
  - **Link graph, rename, search, query, and CLI `check`** (#2, #4, #11,
    #15): cached adjacency lists for graph queries (13.7×–55,652×),
    `PostMoveOverlay` rename with cancellable cold backlink builds
    (557×–7,348×), zero-alloc streaming naive search & path-only FTS
    (52×–104×), deferred-stat `Workspace::query` (9×–10,000×), and
    batched `Workspace::line_cols` + buffered stdout in `mdroots check`
    (~4×).
  - **SQLite index & refresh** (#5, #7): lazy resumable chunked FTS5
    fill (`SCHEMA = 3`, transparent automatic rebuild; 8×–9.7× faster
    cold writes, 2.3×–4.1× smaller DB before search), targeted
    `IndexDb::rows_for_paths` (1,138×), watcher pre-dedup, and lazy text
    in `mdroots.check` (-165 MiB peak RSS).
  - **Parser, frontmatter, huge files, and resolution ladder** (#8, #9,
    #12, #14, #16): `memchr`-accelerated scanning (~2× parse throughput,
    141 MB/s), fixes for 4 O(N²) parser bugs and O(K²) frontmatter
    flattening, lazy `HeadingIndex` / `BlockIdIndex` and `LineIndex`
    1 KiB checkpoints, zero-alloc ambiguous ranking, pinned
    `reporting_policy` fast-path, lazy ladder steps, and `on_disk` stat
    deduplication.
- **Additive library methods**: `Workspace::line_cols`,
  `Workspace::matching_paths`, `MemStore::reporting_policy`,
  `MemStore::visit_backlinks`, `MemStore::backlinks_cancellable`,
  `MemStore::graph_{out,in,orphans,missing_backlinks,related}`,
  `DiagnosticPolicy::{diagnostic_for_link,pinned_for_conventions}`,
  `HeadingIndex`, and `IndexDb::{rows_for_paths,search_paths,ensure_fts}`.

## 0.4.2

- **Multi-channel distribution**: release builds now publish Homebrew
  (`martintrojer/tap/mdroots`), Debian/Ubuntu APT
  (`martintrojer.github.io/apt`, plus `.deb` release assets), Fedora /
  EPEL 9–10 Copr (`martintrojer/mdroots`), and Arch Linux Pacman
  (`martintrojer.github.io/arch`) packages alongside static musl Linux
  tarballs (`x86_64` and `aarch64`), `SHA256SUMS`, and a Nix flake.
  Full install instructions are in [docs/INSTALL.md](docs/INSTALL.md). No
  library or CLI changes.

## 0.4.1

- **Smaller, slightly faster binary**: releases build with fat LTO, one
  codegen unit and stripped symbols. The `mdroots` binary is 29–31%
  smaller (Linux x86_64 9.8 → 6.9 MB, macOS arm64 8.4 → 5.8 MB) and
  notebook-wide answers at 10,000 notes about 3% faster. No library or CLI
  changes.
- **New benchmark numbers** in the README and
  [docs/research/benchmark.md](docs/research/benchmark.md), from a Linux
  x86_64 VM (peak RSS for memory; the macOS `phys_footprint` run is kept
  as history).
- `bench/lspbench.py`: the broken-link time waits for the error, not the
  first diagnostics (mdroots publishes a hint first), and `footprint` runs
  on macOS only, so Linux runs no longer report every server as failed.

## 0.4.0

- **Quick fixes** (`mdroots lsp` code actions) for link diagnostics: a
  broken link gets `Change to <title>` (up to 3 close notes) and `Create
  note <path>`; a broken heading anchor `Change to #<slug>`; an ambiguous
  link `Pick <path>`, one per candidate. A fix that is the single
  candidate is preferred; none writes a file (the editor applies it).
- **Convert link**: on a wiki or Markdown link that resolves to one note,
  `Convert to Markdown link` / `Convert to wiki link`.
- **Link selection**: a selection that names a note becomes a link to it
  (`Link to <title>`).
- **Notebook commands**: `mdroots.orphans`, `missingBacklinks`, `related`,
  `query` (the `notes` flags as a JSON object), `search`, `check`, `tags`,
  `reindex`, `linkTo`; `mdroots.info` also lists each effective setting and
  where it came from. Neovim: `<leader>no`, `<leader>nm`, `<leader>nR`,
  `<leader>n/`, the `<leader>nt` tag picker, `:MdrootsCheck`,
  `:MdrootsQuery`, `:MdrootsReindex`, results in the quickfix list in
  server order.
- **`workspace/willRenameFiles`**: moving notes or folders in an editor
  that sends it updates the links to them.
- **Document highlight** of the links going where the link under the
  cursor goes; **inlay hints** with the target's title after a bare
  `[[stem]]`; **hover and references on a `#tag`**.
- **Frontmatter key collision**: an info diagnostic on a key that loses to
  another spelling of the same key (`Title:` next to `title:`).
- **Library additions**: `Workspace::link_text` (a link in an explicit
  style, with an anchor; `link_to` wraps it), `Workspace::fixes` with
  `Fix` and `FixKind`, `Workspace::rename_notes` (several file and folder
  moves planned together), `same_target_links`, `link_titles`, `tag_at`,
  `DiagCode::FrontmatterKeyCollision`; `Workspace::fs()` is public.

## 0.3.2

- Faster test suite (nextest 34 s to 10 s on macOS); `AGENTS.md` gates and a
  dated test-health report. No library or CLI changes.

## 0.3.1

- Release binaries for Linux aarch64 (built on GitHub's arm64 runner),
  beside macOS (Apple silicon) and Linux x86_64. No code changes.

## 0.3.0

- **Memory:** the in-memory index is about half the size. At 10,000 notes a
  `Workspace` holds 38 MB of live heap (was 75.5 MB) and `mdroots lsp`
  60 MB phys_footprint (was 92 MB); at 1,000 notes 14 MB (was 17 MB).
  Query speed is unchanged ([benchmark](docs/research/benchmark.md#memory)).
- **API change** in `mdroots::syntax` (the internal syntax crate's types,
  re-exported):
  - `Link`: `target`, `label`, `group` are accessor methods
    (`link.target()`, `link.label()`, `link.group()`); `Link::with_target`
    replaces a target.
  - `LinkTarget`: `raw`, `path`, `anchor`, `line` are accessor methods;
    `LinkTarget::new(raw, path_range, anchor)` builds one.
  - `Heading`: `text` and `slug` are `Box<str>`; `id` and `custom_id` are
    accessor methods.
  - `Frontmatter::fields()` is removed; use `Document::frontmatter_fields()`,
    built from the source on first use.
  Embedders reading these fields (ramble) need updating.

## 0.2.10

Fixes from user reports against 0.2.9.

- Frontmatter the parser rejects is now a **warning** (was info), so
  `mdroots check` exits 1 on it by default. In such a block an entry counts
  only if the parser accepts it on its own: a malformed value like
  `tags: [a` or `title: "bad\q"` no longer becomes a junk tag, title,
  alias, id, date or link, while valid entries next to it keep their values.
- `notes --related` now matches zk: notes on a directed two-hop path to or
  from the note, not linked with it either way (was any two hops, which
  pulled in most of a notebook through hub notes).
- `mdroots backlinks NOTE` no longer lists the note's links to itself.
- `notes -l`, `-L` and `--related` with a path that is not an indexed note
  are a usage error (exit 2, `not a note: ARG`) instead of an empty result.
- A repeated `-m` combines with AND; before, the last one won.
- The usage text and README spell out where mdroots differs from zk: `-m`
  matches every word with the last as a prefix (no stemming, phrases,
  OR/NOT or field filters); bare paths in prose that exist count as links
  (by design, D7); the `check` summary goes to stderr.

## 0.2.9

Fixes from a review of 0.2.8.

- Dates: frontmatter dates with out-of-range offsets (`+99:99`, `+-1:00`)
  are no longer read as created times. A non-ASCII `--created-*` or
  `--modified-*` value, or a huge relative count
  (`"9223372036854775807 months ago"`), is a usage error (exit 2)
  instead of a panic or an empty result. Frontmatter and query dates now
  share one parser.
- Written links resolve back to their note. Rename, `link_to` (and
  extract-note) and LSP completion percent-encode `% ( ) # < > &`, spaces
  and control characters in Markdown destinations. A root-relative or
  wiki link that a same-named file next to the linking note would shadow
  gets a leading `/` or a file-relative path instead. `[[` completion
  inserts what `link_to` writes, so notes sharing a name stay distinct.
  `](` completion handles `..` in the current file's path.
- Resolution: an Org heading's `:ID:` resolves `[[id:…]]` to its file. A
  site-rooted link to an existing unindexed file under the docs dir is
  unindexed, not broken. Title links match whatever the Unicode
  composition (NFC). On case-insensitive filesystems, `file:` links into
  the root match its path case-insensitively.
- JSON frontmatter decodes `\uXXXX` surrogate pairs (escaped emoji).
- In-memory search (no cache, peers, unsaved buffers) folds diacritics
  like the index: `cafes` finds a decomposed `cafés`, and kana, Greek and
  Cyrillic accents are no longer folded.
- LSP: a buffer opened before its file exists gets diagnostics, symbols
  and info once it is saved or edited, without reopening it.
- Root discovery and registry:
  - Stale rows are skipped: a deleted nested `.git` goes to the parent
    root with no re-walk on every open.
  - An `.mdroots` or `.git` added at a loose or lazy root's own
    directory is seen at once, not after the 7-day retry.
  - A file below a registered root on another filesystem (a new mount)
    is decided afresh.
  - Workspace-folder roots from earlier sessions, including lazy ones
    written by 0.2.8, no longer persist or block an enclosing loose or
    git root.
  - Loose roots no longer grow across a mount boundary.
  - Directories with non-UTF-8 names are descended instead of skipped.
    `Probe::read_dir` returns `OsString` names (an API change for `Probe`
    implementors).
- Cache dir: the shared `/var/tmp/mdroots-<uid>` fallback never follows
  a planted symlink, and a candidate it rejects keeps its mode.
- `zkdiff` opens notebook databases in directories with `?`, `#` or `%`.
- Docs, code comments and tests corrected; duplicated helpers merged.

## 0.2.8

- Tag expressions take `AND` (as the comma) and parentheses:
  `-t "career AND NOT projects"`, `-t "(a OR b), NOT c"`. Before, both
  were read as tag names and matched nothing; an unclosed `(` or a
  dangling `AND` is now a usage error naming its column. Keywords may be
  separated by tabs as well as spaces.

## 0.2.7

- `mdroots notes [FLAG...] [PATH...]` lists notes with
  [zk](https://github.com/zk-org/zk) `list`'s filters: `--tag` with zk's
  tag expressions (`a, NOT b`, `a OR b`, globs), `--tagless`, `--match`,
  `--exclude`, created and modified dates (`--created-after 2024-01-01`,
  `--modified-after "2 weeks ago"`), `--orphan`, `--missing-backlink`,
  `--link-to`, `--linked-by`, `--related`, `--sort KEY[+|-]`, `--limit`,
  `--format path|tsv|json|jsonl` and `-0`. PATHs are filters inside the
  notebook found from the first one, so a subdirectory still sees links
  from the rest of the notebook.
- `mdroots tags [--sort name|count] [--format tsv|json] [PATH]` lists tags
  with note counts. Tags differing only in case are one tag.
- `notes` and `tags` exit 0 with or without results.
- `mdroots search --paths` prints only the paths of matching notes.
- `mdroots check --fail-on error|warning|never` sets when it exits 1
  (default `warning`, as before).
- `mdroots roots` also prints the root's settings (link style, tag
  syntaxes, broken-link severity, docs dir) and where each came from.
- Library: `Workspace::query` with `mdroots::query::{NoteQuery, TagExpr}`,
  the graph queries `orphans`, `missing_backlinks`, `related`,
  `links_from` and `links_to`, `Workspace::open_dir`, `tags_under`,
  `settings`, and `NoteSummary::created` (frontmatter `date`, else the
  file's birth time).
- Repeated `-l`, `-L` and `--related` all apply (and), like every other
  filter; a `notes` flag where a value belongs is a usage error.
- The link style for inserted links: a wiki link without `/` no longer
  counts as root-relative in the vote, so an Obsidian-style vault gets
  `[[stem]]`; a root with no links yet gets its marker's default
  (Obsidian `[[stem]]`, zk Markdown without `.md`).
- Tool config fields that changed nothing (Obsidian
  `attachmentFolderPath`, marksman `title_from_heading`, Logseq
  `:file/name-format`) are no longer read.
- Docs: the README is a short pitch with a benchmark against zk and
  marksman ([method](docs/research/benchmark.md),
  `bench/compare/run.py` reproduces it); the specs and decisions match
  the code; the doc build is part of the gate.

## 0.2.6

- `mdroots --version` (or `-V`) prints `mdroots <version>` and exits 0;
  before it printed the usage. The release smoke test runs it.
- Fix: a small root (fewer than 50 directories) is never rate-aborted.
  Before, a few slow listings on a loaded machine (say, during a build)
  could cross the 100 ms window and turn a small notes repo into a lazy
  root; the wall budget still bounds such walks. Larger slow roots are
  still caught by the rate check at about 100 ms.

## 0.2.5

- Releases: a `v*` tag builds `mdroots` for macOS (arm64) and Linux
  (x86_64) and attaches the archives to the GitHub release.

## 0.2.4

- `mdroots lsp` answers `textDocument/documentLink` (and advertises
  `documentLinkProvider`, no resolve): one link per link with a target
  path, covering the whole link, targeting the file's URI with `#anchor`
  as written, or `#L<line>` for a code mention with a line. Broken links
  and external URLs get none. For clients that take link targets from
  document links rather than goto.

## 0.2.3

- `Workspace::notes_with_tag(tag)`: the notes carrying a tag, compared
  case-insensitively (`#Rust` and `tags: [rust]` both match `rust`), sorted
  by path like `notes()`.
- `NoteSummary::modified`: the file's modification time, `None` for a note
  that exists only as an editor overlay. `NoteSummary` is `#[non_exhaustive]`,
  so code outside the crate cannot build it with a struct literal and is not
  broken by the new field.
- CI: the gate runs on GitHub Actions for Linux and macOS, plus the MSRV.

## 0.2.2

- `Frontmatter::fields()`: the top-level front matter entries as written,
  each with its byte range in the document and nested maps as a tree
  (`Field`, `FieldValue`, `FieldValue::display`). Also new:
  `Frontmatter::parsed()` (false when a non-blank block has no key) and
  `Frontmatter::inner()` (the text between the fences).
- `ParseOptions::unfenced_frontmatter` (default true): set it to false to
  leave [Logseq](https://logseq.com), [MultiMarkdown](https://fletcherpenney.net/multimarkdown/)
  and JSON headers as prose.
- TOML front matter values that only the parser reads (in tables, dotted
  keys) are written as TOML writes them, in `entries()` too: `1.0` stays
  `1.0` (was `1`), and a nested array is one item `[1, 2]` (was `1, 2`).

## 0.2.1

- Front matter: block scalars (`|`, `>`) whose lines look like keys or list
  items are text on one line; nested list items come from the YAML parser
  (`[a, [b, c]]` gives `a` and `b, c`); a block-scalar list item (`- |`) is
  its text; map list items (`{…}`) are placeholders, so they never become
  tags or aliases; scan and parser are combined in linear time (20k keys in
  about 20 ms instead of 0.6 s). Ported from [ramble](https://github.com/martintrojer/ramble), a TUI markdown reader
  by the same author.
- `Options::code_dirs`: extra directories code mentions (`` `src/main.rs:12` ``)
  resolve against, after the note's directory and before the root.
- Linux: kernel pseudo-filesystems (`/proc`, `/sys`, ...) count as virtual,
  so opening a file there never walks them.

## 0.2.0

Language server:
- Picks up files changed on disk by another editor, [git](https://git-scm.com) or sync without a
  save: a native watcher in `mdroots lsp`, only for the process that writes a
  root's cache, only on local marker, VCS and loose roots (never on virtual
  or remote filesystems).
- Folding by heading sections and frontmatter.
- Code lenses: "N backlinks" above the title, "N links" above headings that
  other notes link to by anchor (command `mdroots.anchorLinks`).
- Extract note: the `refactor.extract.note` code action moves a selection
  into a new note and replaces it with a link in the root's style.
- Background open: a newly opened file is served alone at once while its root
  is discovered and indexed; a progress notification for opens over a second.
- `mdroots lsp --stdio` is accepted (and ignored; stdio is the only transport).

Library (`mdroots`):
- `Workspace::full_text` and `Hit`: full-text search over an
  [FTS5](https://sqlite.org/fts5.html) table in the per-root cache, with a
  plain scan for unsaved text and memory mode.
- `Options::watch`, `Workspace::watching`, `refresh_paths`, `subscribe`.
- `Workspace::link_style` and `link_to`: links written the way the root
  already writes them (an existing [zk](https://github.com/zk-org/zk) or
  [Obsidian](https://obsidian.md) config first, else a vote over the notes).
- `Workspace::extract_note`, `WorkspaceEdit::create`, `frontmatter_range`,
  `anchor_backlinks`, `Workspace::open_single`, `Workspaces::get`.
- Whole-root queries no longer re-resolve every link per file: diagnostics
  for every note of a 3,000-note root take about 50 ms instead of 26 s.

Cache:
- Per-root DB schema v2 (adds the full-text table); v1 files are deleted by
  GC after 7 days.
- A corrupt DB is rebuilt into a new generation file; a daily GC removes old
  generations, old schema files, roots unseen for 30 days or whose path is
  gone, and the least recently seen roots over 1 GB. Roots another process
  has open are never touched.

CLI:
- `mdroots search QUERY [PATH]`.

What is still missing or unvalidated: [docs/ROADMAP.md](docs/ROADMAP.md).

## 0.1.0

First release: root discovery that never walks a virtual, remote or huge
tree; parsing and link resolution for zk, Obsidian,
[marksman](https://github.com/artempyanykh/marksman), [Foam](https://foambubble.github.io),
[Dendron](https://www.dendron.so), Logseq, [org-mode](https://orgmode.org)
and plain relative paths; a per-root
[SQLite](https://sqlite.org) cache with one writer per root; the `mdroots`
CLI (`check`, `roots`, `resolve`, `backlinks`) and `mdroots lsp`.
