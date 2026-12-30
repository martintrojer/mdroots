# mdroots

[![CI](https://github.com/martintrojer/mdroots/actions/workflows/ci.yml/badge.svg)](https://github.com/martintrojer/mdroots/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/mdroots.svg)](https://crates.io/crates/mdroots)

**A full-featured markdown and org language server that works the moment
you open a note.** Navigation, completion, diagnostics with quick fixes,
renames and moves that keep links intact, refactorings and notebook-wide
queries, with no init step, no config and no root markers. mdroots finds
the notebook a file belongs to, indexes it in the background, and keeps the
index in your user cache dir, so the next editor that opens the notebook
starts warm.

It understands the link styles your notes already use:
[zk](https://github.com/zk-org/zk), [Obsidian](https://obsidian.md),
[marksman](https://github.com/artempyanykh/marksman),
[Foam](https://foambubble.github.io/foam/), [Dendron](https://www.dendron.so),
[Logseq](https://logseq.com), [org-mode](https://orgmode.org) and plain
relative paths, in one notebook if you mix them.

## Why

- **Instant.** The note you opened answers in milliseconds, whatever the
  notebook size; whole-notebook answers follow once the index is up.
- **Warm across editors.** Every editor on a notebook shares one cache; only
  changed notes are re-read.
- **Zero config, honest about it.** Roots and conventions are detected, and
  the settings you already made in zk or Obsidian are honoured.
  `mdroots roots NOTE` shows the root it picked and why.
- **Safe on big trees.** It never walks a remote, virtual or oversized tree;
  it falls back to the folders you actually open.
- **A library first.** The server, the CLI and embedders such as
  [ramble](https://github.com/martintrojer/ramble) (a TUI reader) share the
  same Rust API.

## Compared with zk and marksman

Time from server start, synthetic notebooks, median of 5 runs on Linux
x86_64 ([method, caveats and how to reproduce](docs/research/benchmark.md)):

| 10,000 notes | mdroots (warm cache) | mdroots (cold) | zk (indexed) | marksman |
|---|---|---|---|---|
| first answer (go to definition) | 3 ms | 22 ms | 339 ms | 5.4 s |
| full note completion | 309 ms | 573 ms | 480 ms | 5.4 s |
| broken-link diagnostic | 307 ms | 571 ms | 348 ms | 6.2 s |
| memory (peak RSS) | 63 MB | 63 MB | 74 MB | 336 MB |
| setup | none | none | `zk index`: 77 s | none |

mdroots needs no index step, answers the open note first, and uses less
memory than zk and marksman (at 1,000 notes: 16 MB vs 35 MB for zk and
122 MB for marksman). mdroots numbers are from commit `a5b1da5`
(post-0.4.2) on a Linux x86_64 desktop (Ryzen 7 5700X3D); zk and marksman
columns are carried forward from the 0.4.1 Linux x86_64 VM run, so
cross-tool timings are approximate. An earlier macOS run measured
`phys_footprint` ([memory](docs/research/benchmark.md#memory)).

## What it is not

- **Not a note manager.** It reads notes and answers questions about them;
  it never writes to your notes or folders, and fills no templates.
  Renames, moves, quick fixes and refactorings come back as edits for your
  editor to apply.
- **Not a daemon.** Each editor runs it in-process; the first process on a
  notebook writes the cache, the others read it.
- **Not a tenant in your notes.** Nothing is written into your trees; tool
  configs are read, never required or written.

## Install

macOS (Apple silicon) and Linux (`x86_64`, `aarch64`):

```sh
brew install martintrojer/tap/mdroots                                   # Homebrew (macOS, Linux)
mise use -g github:martintrojer/mdroots                                 # mise
sudo dnf copr enable martintrojer/mdroots && sudo dnf install mdroots   # Fedora, EPEL 9/10
nix profile install github:martintrojer/mdroots                         # Nix
cargo install --locked mdroots-cli                                      # Cargo (from source)
```

For the Rust library: `cargo add mdroots`. Debian/Ubuntu APT repo, Arch Linux Pacman repo, static musl builds (older glibc), and release tarballs: [docs/INSTALL.md](docs/INSTALL.md).

**Neovim 0.12+:** copy [`editors/nvim/lsp/mdroots.lua`](editors/nvim/lsp/mdroots.lua)
and [`plugin/mdroots.lua`](editors/nvim/plugin/mdroots.lua) into
`~/.config/nvim/` and open a markdown file. The plugin file calls
`vim.lsp.enable('mdroots')` and adds optional mappings; to skip it, call
`vim.lsp.enable('mdroots')` in your own config. `:MdrootsInfo` shows the root and
why ([details](docs/specs/library.md#neovim-012-example)).

## Use

```sh
mdroots check notes/                # broken links and anchors; exit 1 on problems (CI)
mdroots search 'rust async' notes/  # notes containing every word
mdroots backlinks notes/a.md        # who links here
mdroots roots notes/a.md            # the notebook root mdroots picked, and why
mdroots lsp                         # the language server on stdio
```

## In your editor

- **Navigate:** go to definition on every link form, heading and
  `path:line` mention; references and backlinks (of notes and tags); hover
  previews; highlights; document and workspace symbols; folding.
- **Write:** completion of notes, headings, paths and tags; inlay hints
  with resolved titles; backlink code lenses.
- **Fix:** diagnostics for broken links, missing anchors, ambiguous links
  and frontmatter problems, each with quick fixes (change to the closest
  note or heading, create the note, pick a candidate).
- **Refactor:** rename a note and update every link; moves made in your
  file tree (`willRenameFiles`) fix links to moved notes and folders;
  convert links between wiki and Markdown; turn a selection into a link;
  extract a selection to a new note.
- **Explore the notebook:** orphans, missing backlinks, related notes,
  full-text search, `zk list`-style queries, tags and a notebook-wide
  check, as commands that fill your quickfix list.

The full list, with links to the exact behaviour:
[docs/features.md](docs/features.md).

## Learn more

- [Everything mdroots does](docs/features.md)
- [How roots are found](docs/specs/roots.md) and what happens on huge or
  remote trees
- [The index, links and resolution](docs/specs/index.md)
- [The library API, the CLI and the server](docs/specs/library.md)
- [Design decisions](docs/DECISIONS.md) and [what's not built yet](docs/ROADMAP.md)
- [Changelog](CHANGELOG.md) and [the docs map](docs/README.md)

## Develop

```sh
bash scripts/check.sh   # fmt, clippy -D warnings, all tests
```

MIT licensed.
