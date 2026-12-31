# rcrsr-codanna — Fork Changes

This is a fork of [`bartolli/codanna`](https://github.com/bartolli/codanna).
This file lists what the fork adds or changes for you as a user, on top of its
upstream base. Everything not listed here behaves as it does upstream; for the
how, see the commit history.

- **Upstream base:** v0.18.0 — the `codanna` release the fork is built on
- **Fork build:** the upstream version with a `+rcrsr.N` suffix (see [Identifying the fork](#identifying-the-fork))

## Contents

- [Installing the fork](#installing-the-fork)
  - [Quick install (recommended)](#quick-install-recommended)
  - [Updating](#updating)
  - [Alternatives](#alternatives)
  - [PATH and shadowing](#path-and-shadowing)
  - [Cutting a release (maintainers)](#cutting-a-release-maintainers)
- [Upstream base](#upstream-base)
- [Improvements](#improvements)
  - [Proxy mode: one backing server per workspace](#proxy-mode-one-backing-server-per-workspace)
    - [Idle shutdown](#idle-shutdown)
    - [Upstream revival](#upstream-revival)
    - [Discovery record identity](#discovery-record-identity)
    - [Configuration](#configuration)
    - [Ports](#ports)
    - [Server registry and `codanna ls`](#server-registry-and-codanna-ls)
    - [Hot-reload notifications through the proxy](#hot-reload-notifications-through-the-proxy)
  - [Index generations](#index-generations)
    - [Layout](#layout)
    - [Migration (one-time, forward-only)](#migration-one-time-forward-only)
    - [Who writes where](#who-writes-where)
    - [Disk cost and GC](#disk-cost-and-gc)
    - [Inspecting and recovering](#inspecting-and-recovering)
  - [Reindexing on demand (`reindex` MCP tool)](#reindexing-on-demand-reindex-mcp-tool)
    - [Arguments](#arguments)
    - [Concurrency contract](#concurrency-contract)
  - [Catch-up reindex on watch-queue overflow and after downtime](#catch-up-reindex-on-watch-queue-overflow-and-after-downtime)
    - [Startup catch-up (opt-in)](#startup-catch-up-opt-in)
    - [Configuration](#configuration-1)
  - [`ignore_patterns` now excludes files during indexing](#ignore_patterns-now-excludes-files-during-indexing)
  - [Indexing no longer depends on the working directory](#indexing-no-longer-depends-on-the-working-directory)
  - [Workspace lookup stops at the repository boundary](#workspace-lookup-stops-at-the-repository-boundary)
  - [Symlinks and `follow_links`](#symlinks-and-follow_links)
  - [Document collection controls (`search_documents`)](#document-collection-controls-search_documents)
  - [MCP tool enhancements for agent workflows](#mcp-tool-enhancements-for-agent-workflows)
- [Identifying the fork](#identifying-the-fork)

## Installing the fork

The fork is distributed through its own [GitHub Releases](https://github.com/rcrsr/rcrsr-codanna/releases),
not crates.io or Homebrew. CI builds Linux x64, macOS arm64, and Windows x64
binaries for every `v<version>` tag.

### Quick install (recommended)

The installer downloads the right archive for your platform, verifies its
`sha256` against the release manifest (aborting on mismatch), and puts the
`codanna` binary on your `PATH`.

macOS / Linux:

```bash
curl -fsSL https://raw.githubusercontent.com/rcrsr/rcrsr-codanna/main/scripts/install.sh | sh
```

Windows (PowerShell) — stop any running `codanna serve` first, since the
installer cannot overwrite a locked `codanna.exe`:

```powershell
irm https://raw.githubusercontent.com/rcrsr/rcrsr-codanna/main/scripts/install.ps1 | iex
```

Optional environment variables:

- `CODANNA_INSTALL_DIR` — install location (default `~/.local/bin`, or
  `%USERPROFILE%\.local\bin` on Windows).
- `CODANNA_VERSION` — install a specific release by tag (e.g.
  `v0.12.0+rcrsr.1`) instead of the latest.

The script is fetched from `main`, so the *installer logic* can change between
runs; only the binary it downloads is checksum-verified per release. To pin the
script itself, replace `main` in the URL with a release tag.

Release archives are named `codanna-<version>-<platform>.tar.xz` (`.zip` on
Windows) with the `+` in the version replaced by `-` (`0.12.0-rcrsr.1`) — a
literal `+` is not portable across download tools and GitHub rewrites asset
names containing it. The tag and `codanna --version` keep the `+` intact.

### Updating

Re-run the same install command — there is no `codanna update` subcommand.
The one-liner is idempotent and replaces your existing install with the latest
(or `CODANNA_VERSION`-pinned) release, the same model rustup, uv, and deno use.

### Alternatives

```bash
# prebuilt binary via cargo-binstall (must be pointed at the fork with --git;
# plain `cargo binstall codanna` resolves the upstream crate from crates.io)
cargo binstall --git https://github.com/rcrsr/rcrsr-codanna codanna

# from source
cargo install --git https://github.com/rcrsr/rcrsr-codanna --all-features codanna
```

Or download an archive from the [releases page](https://github.com/rcrsr/rcrsr-codanna/releases)
and put the binary on your `PATH` yourself.

### PATH and shadowing

The binary is named `codanna`, same as upstream, so whichever install comes
first on your `PATH` wins — the fork's `~/.local/bin` vs a Homebrew or
crates.io install in `/usr/local/bin` or `~/.cargo/bin`. After installing, run
`which codanna` (`where.exe codanna` on Windows) to see which resolves, and
`codanna --version` to confirm the `+rcrsr.N` suffix.

### Cutting a release (maintainers)

Before pushing a `v<version>` tag, rename `## [Unreleased]` in `CHANGELOG.md`
to `## [<version>] - <date>` using the *full* `Cargo.toml` version including
the literal `+rcrsr.N` (e.g. `## [0.12.0+rcrsr.1] - 2026-07-28`). The release
body is extracted by exact heading match, so a bare upstream heading is not
found and the tag push fails in CI before anything is built.

`contributing/scripts/test-release-workflow.sh` validates the whole pipeline
locally (version derivation, build, packaging, checksums, manifest, and an
offline run of `install.sh`) and asserts against `.github/workflows/release.yml`
so drift between the two is caught. Running the release workflow via
`workflow_dispatch` is a CI dry run: it builds and uploads artifacts but never
publishes a release, even against a tag.

## Upstream base

The fork tracks upstream **v0.18.0**. Moving the base never touches the
`+rcrsr.N` counter (see [Identifying the fork](#identifying-the-fork)).

Two fork-private capabilities are kept alongside upstream's newer equivalents
rather than retired, because upstream's version does not cover the case the
fork's exists for:

- **Writer transient-error retry.** Upstream's `create_writer_with_retry`
  classifies transient errors by downcasting to `io::Error`, which never
  matches tantivy's `LockError::LockBusy` — the exact case the fork's retry
  survives. The fork's retry stays the live path; upstream's segment-merge
  wait before releasing the writer was adopted on top.
- **JSON envelope `ambiguous` status.** Upstream added `begin`/`summary`
  dump-streaming markers; the fork's `ambiguous` constructor is kept beside
  them.

Upstream changes between the previous and current base that are user-visible,
with the fork's caveats:

- **Unknown `key:value` arguments on MCP tool calls are rejected** (v0.10.0)
  instead of silently ignored, on every surface (positional CLI args, `--args`,
  and serve-mode `tools/call`, where it surfaces as `isError: true`). Check
  argument names in any automation after upgrading.
- **A stale index no longer fails `codanna serve` at startup** (v0.10.1). Over
  stdio the server completes the MCP handshake and advertises **zero tools**,
  with instructions beginning `INDEX STALE - ALL TOOLS DISABLED` naming
  `codanna index` as the fix; it still exits with code 7 after the session, and
  a terminal still prints `index emission semantics changed`. **Fork note:**
  proxy mode is exempt because a proxy holds no index. If a proxy has to spawn
  a *fresh* backing server against a stale index, tool calls report a
  readiness timeout (`backing 'codanna serve --http' did not become healthy
  within …ms`) rather than the stale-index explanation; run `codanna index`
  to heal it.
- **`--fields` rejects unknown field names** (v0.11.1) with a JSON error
  envelope, `code: INVALID_QUERY`, exit code 2, and a hint listing the fields
  the tool actually returns (they differ per tool). Dotted paths are now
  accepted. **Fork note:** applies identically to the fork-only `find_symbols`
  and `reindex` tools; an ambiguous symbol name still exits 3 with
  `code: AMBIGUOUS` regardless of `--fields`.
- **v0.12.0 forces a one-time re-index of every existing index.** Symbol
  relationships are emitted differently (emission-semantics version 1 → 3),
  and the gate is absolute: an index from an older binary is refused (exit 7,
  or the zero-tool handshake over stdio). Run `codanna index` once per
  workspace and restart any MCP server. Cross-file resolution now **fails
  closed** — unresolvable calls are left unresolved instead of guessed — so
  expect relationship counts to *drop* on re-index (upstream measured −7.6% to
  −48%, mostly lost wrong answers). Re-baseline any tooling that asserts on
  caller or impact counts. `index.meta` and `get_index_info --json` also gain a
  descriptive `builder_commit` field. (In the fork, `index.meta` now lives per
  generation at `index/gen/<id>/index.meta` — see [Index generations](#index-generations).)
- **v0.13.0 migrates every transport to the MCP 2026-07-28 spec** (rmcp
  3.1.0), serving the new stateless generation alongside the legacy one through
  its deprecation window. `server/discover` is answered; stateless HTTP requests
  require the `MCP-Protocol-Version` header (and `Mcp-Name` on name-bearing
  methods); `subscriptions/listen` lets stateless clients opt into
  resource-change notifications; tool/prompt lists carry a cache contract.
  `codanna mcp-test` connects Discover-only and diagnoses a server that dies on
  the probe. No rebuild. **Fork note:** upstream removed its custom
  `notifications/codanna/*` wire in favor of standard MCP notifications, and the
  fork followed — see [Hot-reload notifications](#hot-reload-notifications-through-the-proxy).
- **v0.13.1 converges incremental indexing with a fresh index** across renames,
  edits, and deletions (files referencing a moved target are re-analyzed in the
  same run; already-lost relationships restore on the next edit or with
  `codanna index --force`). Watched file creation and deletion emit
  `notifications/resources/list_changed`; modification emits a URI-filtered
  `notifications/resources/updated`. `serve --watch` no longer livelocks on
  Linux. Known limitation carried forward: Windows path handling under-reports
  some relationships.
- **v0.17.0 forces a one-time re-index of every existing index** (emission
  semantics version 3 → 4: TypeScript/JavaScript `import { member as local }`
  now records the imported member, and relative imports whose target file is
  absent from the index no longer resolve by name to an unrelated symbol).
  Every command except `codanna index` refuses a v3 index with exit 7, and an
  MCP server started on one serves no tools. Run `codanna index` once per
  workspace; semantic workspaces re-embed. **Fork note:** the rebuild runs as a
  normal build-and-publish into a new generation, so a running server keeps
  serving the old one until the new one is published.
- **v0.17.0 defers newly configured roots to `codanna index`** when a command
  that loads no embedder (`retrieve`, `dump`, `mcp`) starts, so the root is not
  stored without embeddings. **Fork difference:** upstream skips the whole
  startup sync in that case, so a root removed from the config in the same
  edit lingers in the index. The fork defers only the added roots and still
  purges removed ones.
- **v0.17.0 caps local embedding CPU** with one ONNX Runtime pool shared by
  every embedding session, sized from `semantic_search.embedding_threads`.
  This is the fork's earlier fix taken upstream; the fork now uses upstream's
  implementation (see [Embedding stays within `embedding_threads`](#embedding-stays-within-embedding_threads)).
- **v0.17.1 moves to fastembed 7.1.1 / ONNX Runtime 1.28 over rustls.**
  OpenSSL leaves the dependency graph, so building from source no longer needs
  `libssl-dev`. The prebuilt ONNX Runtime binaries need glibc 2.38+ and
  libstdc++ from GCC 13+ on Linux. **There are no Intel macOS (x86_64)
  release binaries any more**, upstream or fork: ONNX Runtime has no Intel
  macOS build (1.28 in v0.17.1, 1.31 from v0.18.0). Fork release assets are
  linux-x64, macos-arm64 and windows-x64; the last fork release with an Intel
  macOS binary is `v0.16.0+rcrsr.12`.
- **v0.18.0 is a dependency release; no re-index is needed.** Emission
  semantics (4) and the Tantivy index format are unchanged. Notable effects:
  building from source needs **Rust 1.95+**; local embedding sessions always
  run on the CPU (fastembed 7.7.1 / ONNX Runtime 1.31); the linux-x64 release
  binary is built on Ubuntu 24.04 and needs **glibc 2.39+** (building from
  source still needs only glibc 2.38+); tree-sitter 0.27 can
  extract different symbols from files that contain parse errors (files that
  parse cleanly are unchanged), which shows up as files are re-indexed or at
  once with `codanna index --force`.
- **v0.18.0 makes an unparsable `.codanna/settings.toml` fatal.** Every command
  except `init` exits 6 and names `codanna init --force`, instead of running
  on defaults. **Fork note:** this includes `codanna serve --proxy` and the
  backing servers a proxy spawns, so a broken settings file now fails loudly
  rather than serving an index under default settings. **Fork difference:**
  `codanna ls` and the server management ops (`serve --stop`, `--stop-all`,
  `--reap`, `--list`) read no settings, so they report the error and still
  run. Upstream exits 6 for them too, which leaves a server whose workspace
  settings broke after it started impossible to stop with `codanna serve
  --stop`.

## Improvements

The sections below are the fork's additions over upstream — new capabilities
and behavior changes you get on top of the base.

## Proxy mode: one backing server per workspace

`codanna serve --proxy` lets several MCP clients share one backing server per
workspace instead of each loading its own index. Point every client at the
proxy: the first starts (or discovers) a backing server, the rest attach to it.
Use it when more than one tool or editor talks to codanna for the same project.

```bash
codanna serve --proxy
```

The backing server is a detached background process that outlives its clients,
so the next client reattaches to a warm index. It exits on its own after 4
hours idle by default (see [Idle shutdown](#idle-shutdown)). Both `--http` and
`--https` backing servers are supported; with `--https` the connection is
verified against codanna's own certificate.

The proxy never blocks the client on the backing server. It dials in the
background as soon as it starts and answers the MCP handshake (`initialize`)
and `tools/list` itself, immediately, from the same tool definitions the
backing server uses. While the backing server is unavailable, a tool call
returns an `isError` result instead of hanging or killing the proxy:

- Still starting (initial dial, or a redial after the backing server died):
  `codanna index not available yet — backend starting, check back shortly`.
- Last dial failed: `codanna backend unavailable:` followed by the workspace
  root, the underlying error, and a note that the next call retries. That
  call starts one new background dial; there is no autonomous retry loop.

Non-tool requests (resources, prompts, completion, log level, subscriptions)
get the same two messages as a JSON-RPC internal error. A dial failure is
also logged to stderr as `Proxy: backing MCP server unavailable: <error>`; the
proxy process exits only on a missing workspace root or a stdio failure.

### Idle shutdown

A backing server (`--http` or `--https`) exits cleanly after
`idle_shutdown_minutes` (default 240) with no MCP request activity, removing
its `.codanna/serve.json` record and registry entry exactly as Ctrl+C does. Set
the key to `0` to disable idle shutdown. Only real inbound MCP requests count as
activity — SSE keep-alive pings do not reset the clock, so a merely *connected*
client does not keep the server alive forever.

Idle shutdown is transparent to clients: the next tool call through a proxy
finds no live server and auto-spawns a fresh one, paying only startup latency
(see [Upstream revival](#upstream-revival)).

### Upstream revival

A connected `codanna serve --proxy` does not need restarting when its backing
server goes away (idle shutdown, crash, manual kill). The proxy holds one
connection to its upstream and never polls it; the *next* delegated call
notices the dead connection and returns the "not available yet" result
immediately, without waiting. It also starts a background redial running the
same discover-or-spawn logic used at startup (reusing a live backing server if
one exists, else spawning one). The call that noticed is not retried; call
again once the backend is up.

Limits worth knowing before you rely on it:

- **No inline retry, no loop.** A failed redial leaves the proxy in the
  "backend unavailable" state; the next call returns that error and starts one
  more background dial, at most one round per 2 seconds (calls inside that window
  get the cached failure text). There is no autonomous retry.
- **Single-flight per proxy, including on failure.** Concurrent requests
  hitting the dead connection share one dial; a failed dial is cached for the
  round so callers get the same error instead of each re-spawning (and each
  paying a full spawn-and-health-check timeout).
- **Never on a timeout.** A backing server that is merely slow (a large
  reindex, say) is not treated as dead and is not replaced; only a genuinely
  closed transport triggers revival.
- **`auto_spawn = false` fails closed, not silently.** With no live backing
  server and spawning disallowed, the call returns an actionable error
  naming the workspace and pointing at `codanna serve --http --watch` /
  `auto_spawn = true`.

### Discovery record identity

The proxy does not trust a `.codanna/serve.json` record naming an `--http`
backing server just because its PID is alive and looks like `codanna serve`.
Each `--http` server writes a fresh random per-launch token into the record and
echoes it from `/health`; discovery re-verifies it on every read, including on
every revive. A record whose token is missing or does not match is treated as
"no live server" and discovery spawns a fresh one on a new port. This hardens
`serve --proxy` against a same-user process racing a plausible record into
place. `--https` records are not probed this way — their identity already rests
on the pinned certificate at the real connection, and a probe rejection would
otherwise fall through to spawning plaintext `--http`.

One consequence: a backing server started by a codanna binary older than this
change (no token) is not discovered by a current proxy, which spawns its own
instead. That self-heals with no migration, but leaves the stale server
resident until it is stopped or idles out.

### Configuration

The workspace must be initialized (`codanna init`); the proxy refuses to
auto-spawn for a tree with no `.codanna/settings.toml`. All keys below are
optional and shown at their defaults:

```toml
[server]
auto_spawn = true           # let the proxy start a backing server when none is found;
                            # false = you start `codanna serve --http --watch` yourself
spawn_timeout_ms = 8000     # how long to wait for a spawned server to become ready
spawn_max_wait_ms = 120000  # keep waiting up to this long while that spawn is still
                            # alive (slow cold start) instead of reporting the backend unavailable
health_poll_ms = 100        # readiness poll interval while waiting
idle_shutdown_minutes = 240 # exit the backing server after N idle minutes (0 = never)
```

### Ports

An auto-spawned backing server binds a random free port on `127.0.0.1`; the
server records it and the proxy reads it back, so nothing on your side depends
on the number — clients only ever talk to the proxy over stdio. A backing
server you start yourself uses `--bind` or `[server] bind`, defaulting to
`127.0.0.1:8080` (HTTP) / `127.0.0.1:8443` (HTTPS). All backing servers listen
on loopback only.

### Server registry and `codanna ls`

Every `codanna serve --http`/`--https` process — auto-spawned or manual —
publishes itself to a per-user registry, separate from the per-workspace
`serve.json` discovery record: `serve.json` is for discovery within one
workspace, the registry is for lifecycle management across all of them. It
lives at `codanna/servers/` under your state directory (`$XDG_STATE_HOME` or
`~/.local/state` on Linux; `~/Library/Application Support` on macOS;
`%APPDATA%` on Windows), one file per running server named by pid, so nothing
contends. Proxies write a lightweight `role: proxy` entry at startup (status always
`healthy`), refresh it with the dialed scheme after each successful connect,
and remove it on graceful exit. Each entry records the `codanna` version that wrote it.

`codanna ls` is the top-level command for listing every codanna server process
visible to you, merging three sources into one table (PID / KIND / SOURCE /
PORT / SCHEME / STATUS / WORKSPACE / VERSION): registered backing servers,
registered proxies attributed to the backing server sharing their workspace
root, and *unknown* `codanna serve` processes found by a process-table scan with
no live registry entry (best-effort enriched from the process cwd,
`serve.json`, or a `--bind` argument). `ls` never reaps, signals, or rewrites
anything. `codanna serve --list` is **deprecated for one release cycle**: it
prints a notice to stderr and delegates to `ls`.

```bash
codanna ls                                  # list every codanna server process you own
codanna serve --stop <pid|workspace-path>   # SIGTERM a server; a numeric pid need not be registered, only identity-verified
codanna serve --stop <pid> --force          # SIGKILL instead
codanna serve --stop <pid> --timeout 10     # wait 10s (default 5) before escalating
codanna serve --stop <pid> --no-force       # give up instead of escalating to SIGKILL
codanna serve --reap                        # prune registry entries whose pid is dead
codanna serve --stop-all                              # SIGTERM every registered backing server
codanna serve --stop-all --include-proxies            # ...and every registered proxy too
codanna serve --stop-all --include-unknown            # ...and every unregistered pid that still looks like `codanna serve`
codanna serve --stop-all --force                      # SIGKILL every target
```

`--kill-all` is a **deprecated alias for `--stop-all`**, and `--include-rogue`
is a **deprecated alias for `--include-unknown`**, both kept for one release
cycle: they print a deprecation notice to stderr and behave identically to
their replacements otherwise.

These are lifecycle operations and cannot be combined with
`--http`/`--https`/`--proxy`/`--bind`.

- A numeric `--stop <pid>` selector accepts any pid that independently passes
  the `codanna serve` process-identity check, registered or not — no separate
  opt-in flag needed; stopping an unregistered pid this way prints a one-line
  note ("pid N was not registered; stopping anyway"). A workspace-root path
  selector still only resolves through the registry, since the path has no
  meaning outside a registered entry's `workspace_root`.
- `--stop` sends SIGTERM by default, so the server runs the same shutdown path
  as Ctrl+C and idle shutdown, removing its `serve.json` and registry entry.
  If the target has not exited within `--timeout` seconds (default 5),
  `--stop` escalates to SIGKILL on its own and reaps the registry entry
  directly (a SIGKILL'd process cannot self-deregister) — pass `--no-force`
  to opt out and just report the still-alive state instead. An initial
  `--force` (SIGKILL immediately, no escalation) still leaves the registry
  entry for `--reap` to prune, as before. `ls` skips dead-pid entries but
  never deletes them, keeping "what does the registry say" and "clean up"
  separate.
- `--stop-all` sweeps every live registry entry. Every target is attempted even
  if an earlier one fails; exit code is `0` only if all stopped. With
  `--include-unknown`, it additionally sweeps every unregistered pid a
  process-table scan finds that still looks like `codanna serve` (identity
  re-checked immediately before each is signaled); these need no registry
  cleanup, and are counted separately from registered targets in the summary
  line.
- Shutdown itself (SIGTERM, Ctrl+C, idle timeout, or workspace-gone) is
  bounded: `--http`/`--https` give any still-running watcher task up to ~3s
  to settle after cleanup (registry/discovery removal) has already run, then
  exit regardless rather than hang on it. A catch-up reindex still in flight
  at shutdown is aborted, not awaited — safe because of [index
  generations](#index-generations): an aborted build only orphans a
  half-built generation, reaped by GC on the next start, and never touches
  the live generation already being served. Stdio mode (`codanna serve`,
  no `--http`/`--https`) also now handles SIGTERM the same way — dropping its
  lockfile — instead of relying on the default disposition.

**VERSION column.** Registered rows show the version the server recorded at
startup (`-` for entries written by a pre-`version` build). Unknown rows have no
self-reported version, so the column instead compares the unknown row's binary on disk
to the `codanna ls` binary — by canonical path first, then by size and bytes if
the paths differ, so the same build installed at two locations (a mise dir vs
`~/.local/bin`) still reads as `same`. The unknown process is never exec'd or
`--version`-probed.

- `same` — identical binary, at the same path or a byte-identical copy.
- `other` — different path and different size/contents (or unreadable for
  comparison).
- `deleted` — the unknown row's binary is gone from disk (the Linux in-place-upgrade
  signature: `/proc/<pid>/exe` ending in `(deleted)`) or unreadable.
- `-` — the `codanna ls` binary's own path could not be resolved.

**STATUS column.** Registered servers show their self-reported `spawning` or
`healthy`; unknown rows show `running`. A proxy whose backing server is gone,
dead, or itself unknown shows `detached` instead of the `healthy` it recorded
(a proxy's entry status is always `healthy` and never reflects the backend, so
it would otherwise stay `healthy` forever). A detached proxy is still live and will
redial a backing server on its next delegated call; stop it with
`--stop-all --include-proxies` if you don't want that.

### Hot-reload notifications through the proxy

The watch lane rides standard MCP notifications: a modified watched file emits
a URI-filtered `notifications/resources/updated`; a created or deleted file
emits `notifications/resources/list_changed`. The proxy forwards these — along
with tool/prompt list-changed, progress, and logging notifications — verbatim
to each stdio client, so a client behind the proxy is as hot-reload-aware as one
connected directly. If you only run a single client, plain `codanna serve` is
unchanged.

## Index generations

Every full rebuild of the code index builds into a fresh **generation** and
publishes it atomically, so readers never see an empty or half-rebuilt index —
not during `codanna index --force`, not during a `reindex` MCP call, and not
during the watcher's catch-up after downtime. Upstream rebuilds in place: it
clears the live index first and repopulates it, and every query issued in
between sees whatever has been written so far.

An index whose on-disk schema is incompatible with the running build (different
field count, or a different field name or type at some position) is refused at
open with a `SchemaMismatch` error rather than read with mismapped fields. The
fix is `codanna index --force`. The CLI exits with code 2 (blocking error), the
same code as a corrupted index. **Known gap:** the degraded zero-tool
handshake covers only the emission-semantics gate. A `SchemaMismatch` during
`codanna serve` over stdio exits before that lane, so the hint goes to stderr
(discarded for client-spawned servers) and the client sees a connection
failure. Run `codanna index --force` first.

### Layout

```
.codanna/index/
├── current          # "<id>\n" — the generation being served; rewritten via tmp + rename
├── gen/
│   └── <id>/        # one generation: tantivy/, semantic/, index.meta, BUILDING | COMPLETE | DAMAGED markers
├── gc.lock          # serializes garbage collection and every change of `current`
│                    # (publish, rollback, recovery, migration, first-run setup)
├── publish.lock     # serializes the compare-and-swap publish
├── documents/       # document collections — a separate store, never part of a generation
└── resolvers/       # path-alias config cache, unchanged
```

`index.meta` lives **per generation** (`gen/<id>/index.meta`), not at the index
root. Generation ids are 19 lowercase hex characters (a millisecond timestamp
plus randomness), so they sort chronologically.

### Migration (one-time, forward-only)

The first command that opens an existing flat index (`index/tantivy/meta.json`
with no `current`) renames it into `gen/<id>/` and writes `current`. Nothing is
re-parsed. Older binaries will not find the flat layout afterwards — rebuild
with `codanna index` if you need to go back. `codanna index --status` on an
unmigrated index says so and is the one command that does *not* migrate (it is
strictly read-only).

### Who writes where

- **CLI writes publish a new generation**: `codanna index`,
  `codanna index --force`, `codanna mcp --watch`, and the pre-dispatch sync that
  reconciles `add-dir`/`remove-dir` against the config. Incremental runs
  hardlink-clone the current generation's Tantivy segments and embeddings (the
  `semantic/` files) first (`cp -al` semantics — milliseconds, near-zero extra
  disk; a file that cannot be hardlinked is copied) and then walk; `index.meta`
  is always copied, because it is written in place. An incremental run that
  changed nothing discards its build. `--force` builds from scratch.
- **The serving process mutates `current` in place** only for bounded per-file
  work: the watcher's per-file edits and batch removal waves, and scoped
  `reindex paths:[…]` calls. Every `paths`-less in-process reindex (`reindex`,
  `reindex force:true`, the watcher's catch-up) is staged into a new generation
  and swapped in under a brief write lock; readers keep querying the old
  generation until the swap.
- **Publish is compare-and-swap.** It holds `gc.lock` then `publish.lock`, so it
  can wait for a running GC pass, and GC cannot delete a generation being
  published. An incremental publish whose parent is no longer `current` (another
  process published in between) fails with `GENERATION_SUPERSEDED` and leaves
  the index as it was; a `--force` publish always wins. A from-scratch build
  refuses to start when free disk is below the current generation's size
  (`INDEX_NO_SPACE_FOR_BUILD`; run `--gc` first).
- **Hot-reload polls `current`**, not `meta.json`'s mtime, so the server's own
  writes never trigger a reload and an external `codanna index` is picked up as
  exactly one swap. Per-file edits that land while a staged build is in flight
  are journaled and replayed onto the new generation after the swap (bounded at
  10k entries; past that the watcher falls back to a full catch-up).

### Disk cost and GC

The current generation is kept together with the newest previous generations,
by creation time, as rollback targets; during a build there is also the
`building` one. GC runs before every build, after every publish, once at server
startup (in the background), and on `codanna index --gc` — never on a timer. It removes orphaned builds (a build
whose process died), damaged generations once a newer one has been served, and
it logs at `INFO` only when it actually removed something.

A `previous` generation is deleted as soon as **either** limit is exceeded:

| `[indexing]` key                    | Default | Deletes a `previous` generation that is                             |
| ----------------------------------- | ------- | ------------------------------------------------------------------- |
| `previous_generation_max_age_hours` | `24`    | older than this, counted from when it was created                   |
| `previous_generation_max_count`     | `3`     | not among this many newest `previous` generations, by creation time |

Setting either key to `0` deletes every `previous` generation on the next GC
pass — unlike `idle_shutdown_minutes`, `0` here does not mean "disabled". A
generation that a running build is cloning from is never deleted; it still
takes one of the counted places. Both keys are read when a process starts:
restart any running server after changing them, or its GC passes keep the old
limits.

While no valid current generation exists (a torn `current` file, or a damaged
generation), GC deletes no `previous` generation, because recovery will pick one
of them.

GC does not know which generation a running server has loaded. A server whose
file watcher runs (the default) also polls `current` and moves to a new
generation within seconds, with or without `--watch`. With `[file_watch] enabled
= false` and no `--watch`, a server stays on the generation it loaded, and
publishes by other processes can get that one deleted: restart the server after
re-indexing.

With the defaults there are normally at most 4 generation directories at rest (current
plus 3 previous) and normally at most 5 at peak (with a build in progress).
This bound does not include `documents/`, and it can be exceeded by concurrent
builders, by a GC pass skipped because another process holds `gc.lock`, by a
clone parent that a live build keeps pinned, by orphaned builds not yet
collected, and by retained `damaged` or `incompatible` generations. Incremental
builds share unchanged files with their parent, so the disk used is usually well
below the sum of the generation sizes.

The count limit shortens the rollback window: a few publishes in quick
succession push older generations out well before 24 hours have passed. Every
`paths`-less `reindex` (on the server or through `codanna mcp reindex`) and
every catch-up that has an indexed root to walk takes a `previous` place even
when nothing changed. An incremental `codanna index`, the pre-dispatch sync and
`codanna mcp --watch` publish nothing when nothing changed. Raise
`previous_generation_max_count` to keep more.

Ranking uses creation time, not when a generation was last served. After
`--rollback` to an older generation, the next publish makes it `previous` again
at its original rank, and the following GC can delete it. To keep it, raise
`previous_generation_max_count` and restart any running server before the next
publish (the age limit still applies). `--rollback` without an id picks the
newest `previous` generation, which after a rollback can be the one you just
left.

Sharing embeddings has limits: a change to a file with doc-comment embeddings
writes a new vector file for the new generation (the whole file, not only the
changed vectors), and a fresh rebuild (`--force`) always writes one.

### Inspecting and recovering

```bash
codanna index --status          # one row per generation (columns below)
codanna index --status --json
codanna index --gc              # reclaim stale generations now
codanna index --rollback        # point current at the newest previous generation
codanna index --rollback <id>   # …or at a specific one (refused if it fails validation)
```

The status columns are ID, STATE, AGE, TOUCHED, SIZE, UNSHARED, and ERROR (the
recorded validation failure of a `damaged` generation):

- **AGE** — time since the generation was created.
- **TOUCHED** — time since it was last written: the newer of `index.meta`'s
  `last_modified` and the Tantivy commit time (the modification time of
  `tantivy/meta.json`), so in-place edits by a serving process count.
- **SIZE** — the total size of the generation's files, shared ones included.
- **UNSHARED** — what deleting that one generation would free: the bytes in
  files that nothing else hardlinks. Bytes shared by two generations appear in
  neither row, so the column does not sum to the total.

`-` means the value is not available; UNSHARED is always `-` on non-Unix
platforms. `--json` reports TOUCHED and UNSHARED as `touched_seconds` and
`unshared_bytes` (`null` when unavailable).

States are `current`, `previous`, `building`, `orphan`, `damaged`, and
`incompatible` (built by a binary with different emission semantics).

If `current` is missing, torn, or names a generation that fails validation, the
next open logs a `WARN` naming the failure and the generation it rolled back to,
marks the bad one `DAMAGED` (kept for forensics until GC), and serves the newest
valid one. Recovery waits for a running GC or publish to finish, and keeps a
pointer that became valid meanwhile. `get_index_info` reports `generation: { id, state, recovered_from }`
so a client can tell that a rollback happened. If nothing on disk validates,
`serve` on a genuinely empty index root bootstraps an empty generation; a root
with damaged remnants refuses to start rather than build over the evidence —
run `--status` to see what is there, then `--gc` or remove `.codanna/index`.

### Tracked indexed paths

Two separate stores track directory roots, and they are pruned differently:

- **`settings.toml`'s `indexing.indexed_paths`** — the roots a startup
  catch-up or `--force` rebuild walks. Entries can go stale — a scratch
  directory indexed once and later deleted — and each such rebuild then
  warns once per stale entry (`Skipping stale indexed path …`) rather than
  failing on it. The warning points at `codanna remove-dir <path>`, which
  edits this file. Removing an entry from this list purges that root's
  indexed content (files, symbols, relationships, embeddings) at the next
  startup sync, except files still covered by another configured root. If the
  purge fails the sync errors and retries on the next start; on an index of
  100k or more files the purge errors rather than running partially. Removals are
  deferred while any configured root is temporarily unresolvable.

  Relative entries (`"."`, `"src"`) resolve against the workspace, not the
  directory you run `codanna` from. The anchor is the directory containing
  `.codanna/` (for a config file outside `.codanna`, its parent directory; a
  relative `--config` is first made absolute against the current directory),
  then `workspace_root`, then the current directory as a last resort.
  `settings.toml` keeps the entry exactly as written; only the in-memory
  list is resolved. A relative entry naming a missing directory keeps its
  absolute joined form, so it is skipped with a "not found" warning rather
  than re-resolved against a different directory.
  `--prune-indexed-paths` falls back to ghost-only pruning (with a warning)
  if the resolved list is unavailable. The `reindex` tool,
  `codanna mcp reindex` with no `paths`, the stale-generation check, and the
  path-emission bases read the resolved list too, so they work from any
  directory. Known limit: a running server freezes its settings at startup,
  so a root added to `indexed_paths` while it runs is indexed but dropped by
  the next catch-up rebuild. Restart the server after editing
  `indexed_paths`.
- **Each generation's `index.meta`** — the directory roots that generation
  was actually built from. Its own ghost (no longer a directory on disk) and
  stray (outside `workspace_root` *and* not listed under
  `indexing.indexed_paths` in `settings.toml`) entries are pruned with:

```bash
codanna index --prune-indexed-paths   # drop ghost and stray roots from the current generation's index.meta
```

Out-of-tree roots you configured deliberately are kept: indexing a project
from outside its directory is supported upstream, so `workspace_root` alone
is not a containment boundary. Like `--status`/`--gc`, it is a
metadata-only edit and never opens a new build generation. It does not
touch `settings.toml` — use `codanna remove-dir` for that store.

## Reindexing on demand (`reindex` MCP tool)

Upstream reindexing is CLI-only. The fork exposes it as a `reindex` MCP tool,
discoverable via `list_tools` in every serve mode (stdio, HTTP, HTTPS, proxy),
so an editor or agent can trigger it over the protocol without restarting the
server. It is also reachable as `codanna mcp reindex`.

```jsonc
{ "name": "reindex", "arguments": {} }                                 // incremental; unchanged files skipped
{ "name": "reindex", "arguments": { "paths": ["src/foo.rs", "src/bar/"] } }
{ "name": "reindex", "arguments": { "force": true } }                  // full rebuild into a fresh generation
{ "name": "reindex", "arguments": { "documents": true } }              // also refresh document collections
```

### Arguments

- `paths` — files or directories to reindex (default: all configured
  `indexed_paths`). Must resolve inside the workspace root; at most 1024.
- `force` (default `false`) — for a full reindex, builds a fresh generation
  from scratch instead of cloning the current one (see
  [Index generations](#index-generations)); the old generation keeps serving
  until the swap. For scoped `paths`, re-parses those files even when their
  content hash is unchanged, in place.
- `documents` (default `false`) — additionally reindex every configured
  document collection, discovering markdown files added since the last run
  (which upstream reindexing and the watcher never do). Totals are reported
  separately, and a failing collection is an error naming it, not a silent skip.

The call returns files reindexed, symbols, and elapsed milliseconds (plus
per-collection totals with `documents: true`); `output_format: "json"` gives a
structured envelope. The JSON result also carries `files_failed` (files that
failed to read, parse, or index) and `paths_failed` (paths that failed
outright); both are additive and `0` on a clean run.

With `force` or the stale-root fallback (a recorded root no longer
configured), the build starts empty, so any `paths_failed` makes the call fail
with `REINDEX_WALK_FAILED` (an internal error whose text includes recovery
steps). The build is discarded, the previous generation keeps serving, and no
reload is broadcast. Incremental runs (clone-from-current) and scoped `paths`
runs still succeed and report the counts, since the clone keeps the failed
root's unchanged rows and scoped runs work in place. Per-file failures never
block a publish. The text-mode result adds a "Failures: N file(s) and M
path(s) failed to reindex" line when either count is non-zero, and
`files_failed` includes index-stage failures. Known limit: an unreadable root
directory is skipped by the walker without counting as `paths_failed`, so this
check does not catch it.

### Concurrency contract

Read-only MCP tools, including `search_documents`, are safe to call in parallel
from multiple clients in every serve mode. Reindexing does not block reads: the
walk-and-parse work runs off the index write lock, which is held only briefly
before and after it. A full (`paths`-less) reindex is staged into a new
generation, so readers see the previous index unchanged until the swap; a
scoped `paths` reindex works in place, and readers may transiently see those
files repopulating.

`search_documents` takes a brief write guard per call to auto-sync collections
against disk, then searches under a read guard, so concurrent calls make
progress against each other. Embedding inference itself serializes on a single
model instance, but callers queue on a blocking-pool thread rather than
stalling the async runtime.

**Concurrent code reindexes are serialized, not queued.** Only one `reindex`
run — scoped, `force`, or the watcher's own catch-up — may be in flight at a
time. A second is rejected immediately with a retryable `REINDEX_IN_PROGRESS`
error ("Another full reindex is already in progress; retry shortly…") rather
than queued or allowed to race the first
([#44](https://github.com/rcrsr/rcrsr-codanna/issues/44)).

**Known limitation:** `reindex documents:true` holds the exclusive write guard
for each collection's full duration (one collection at a time). The work runs
on a blocking thread so unrelated async work continues, but document searches
against *that* collection wait until it finishes.

## Catch-up reindex on watch-queue overflow and after downtime

The unified file watcher runs whenever `--watch` is passed *or*
`[file_watch].enabled` is true — and it defaults to `true`, so a bare
`codanna serve` runs it too. The OS watch backend has a bounded event queue; a
bulk operation (`git rebase`, a branch switch, a large `git pull`) can overflow
it and drop events. Upstream silently misses those changes until you reindex
by hand.

The fork detects the overflow signal and, once file activity settles, fires one
catch-up reindex automatically:

- It waits for a quiet window and coalesces a burst of overflow signals into
  one catch-up rather than firing mid-operation.
- It runs off the watcher's event loop, so events keep draining while it works.
- A failed catch-up (transient lock/IO error) is retried on the next quiet
  window, bounded to five attempts per episode; successive catch-ups are
  throttled by a short cooldown. A `REINDEX_WALK_FAILED` refusal (an indexed
  root failed to index) counts as a failed attempt and broadcasts no reload.
- After a successful catch-up, another one fires only if a new staleness signal
  arrived after that walk began: a backend overflow/rescan, a watch backend
  error, a file change that could not be applied while the walk ran (for example
  because another process held the index writer), or the watcher's own fallback when it cannot replay edits onto a new generation.
  Other file events during the walk do not re-fire it; they are applied
  directly and replayed onto the new generation, deletions included. The index directory is never added to the
  watch set, even without an ignore rule or when a followed symlink points to
  it, and files found there are not queued for indexing. On macOS the recursive watch on the root still delivers its events, and
  the watcher discards them. If `index_path` is `.codanna` itself, that
  directory stays watched for `settings.toml`; its index files do not trigger a
  catch-up. On macOS, where the whole root is watched, a rescan that names only
  directories outside the watched set starts no catch-up; the watcher only looks
  for new, non-ignored files there. A rescan naming only
  `.codanna/` is disregarded unless watched directories lie below it. `target/`
  still needs an ignore rule.
- If it loses the race to an in-flight `reindex` MCP call, that rejection is
  not counted as a failure — the index is already being brought current — and
  it simply re-fires after the cooldown. If that rejection persists for roughly
  a minute, a `WARN` log notes that the other reindex appears wedged, re-emitted
  on a widening interval (10 → 20 → 40 min, then hourly).
- Separately, a watchdog on the reindex walk itself logs an `ERROR` if the walk
  runs longer than ten minutes (re-logged on the same widening cadence). It is
  observability only — it does not cancel the walk or release the serialization
  gate, because the walk runs on a blocking thread that cannot be interrupted
  and releasing the gate mid-write would re-open the race the gate prevents.
  Recovering a genuinely wedged reindex requires a restart.

### Startup catch-up (opt-in)

The same machinery can be armed once when the watcher starts, so files changed
while nothing was watching (a restart, a machine sleep, a deploy) re-converge
without waiting for an overflow. It is **off by default** (`startup_catch_up`)
and independent of `refresh_on_overflow` — the two keys are two triggers for
the same machinery, not one gated by both.

Know what you're opting into: this is incremental, not a wholesale rebuild.
It clones the current generation (Tantivy segments and semantic store files
hardlinked; `index.meta` byte-copied) and walks the registered `indexed_paths`,
skipping any file whose content hash is unchanged; only files that were
actually added, modified, or deleted while the watcher was down cost real
CPU/embedding time — an idle workspace's catch-up is cheap regardless of
workspace size. It is staged into a new generation (see
[Index generations](#index-generations)), so queries keep being answered from
the previous generation until the rebuild is published, and a process killed
mid-rebuild (OOM, `kill -9`, host crash) leaves only an orphaned build
directory for GC — the served index is untouched. The cost is CPU and transient
disk on every start and every proxy auto-respawn. The new generation shares
unchanged files with its parent, so the added disk is the Tantivy segments the
run writes, `index.meta`, and, if any embedding changed, a whole new vector
file. Each such run publishes a generation and so takes one of the `previous`
places (see [Disk cost and GC](#disk-cost-and-gc)). With no
`indexed_paths` still valid on disk, an episode has nothing to walk and skips
the clone entirely, converging quietly — no `ERROR` lines, no give-up. This
only reconciles files inside roots still registered in `indexed_paths`: if a
previously-indexed root is removed from config or its directory disappears,
and at least one other registered root is still valid, the next catch-up
automatically falls back to a one-time fresh rebuild so that root's symbols
don't linger; if every registered root has gone stale, `codanna index --force`
will also refuse (no paths exist to rebuild from) — run `codanna remove-dir
<stale-path>` to deregister it, or `codanna index <new-path>` to register a
valid one.

### Configuration

```toml
[file_watch]
refresh_on_overflow = true  # catch-up on watch-queue overflow (false = upstream behavior)
startup_catch_up = false    # arm one catch-up at watcher startup
```

`churn_threshold` is parsed but **reserved** — it has no effect, and a non-zero
value logs a one-time startup warning.

## `ignore_patterns` now excludes files during indexing

`[indexing] ignore_patterns` in `settings.toml` used to deserialize but was
never consulted ([#22](https://github.com/rcrsr/rcrsr-codanna/issues/22)). The
fork wires it into every walk — `codanna index`, `--dry-run`, incremental and
watch-triggered reindex, and the subtree registration when `serve --watch` sees
a new directory, so an excluded directory never gets watched.

It uses the **same gitignore dialect as `.codannaignore`** (`!` negation,
trailing `/`, `**`). Patterns are applied *after* `.gitignore`/`.codannaignore`,
so a `!` here can only re-include something excluded by an earlier
`ignore_patterns` entry, never something a gitignore file excluded — do that in
the gitignore file instead.

```toml
[indexing]
ignore_patterns = ["fixtures/**", "!fixtures/keep.rs"]
```

The four patterns codanna used to hard-code (`target/**`, `node_modules/**`,
`.git/**`, `*.generated.*`) are no longer in the default — the default
`.codannaignore` from `codanna init` already excludes them. Existing
`settings.toml` files are untouched; any patterns already there now take effect.

**This setting is fork-only.** Upstream resolved #22 by deleting the key. A
`settings.toml` written for the fork loads on upstream without complaint but
silently ignores `ignore_patterns`; move those patterns to `.codannaignore` if
you need identical behavior on both.

## Embedding stays within `embedding_threads`

Since v0.17.0, upstream caps local embedding CPU itself: every embedding
session shares one ONNX Runtime pool sized from
`semantic_search.embedding_threads`, with spin-waiting off. The semantic pool
and the document store also sort inputs by length and embed them in batches
of 8. This was the fork's fix (#111), and the fork now uses upstream's version.
The pool is committed once, at the first embedding in a process, so editing
`embedding_threads` under `serve --watch` takes effect only after a restart.

What the fork still adds is the same length-sort and batch-of-8 treatment on
`FastEmbedGenerator::generate_embeddings`. Upstream still embeds that path
unsorted in fastembed's default batch of 256. That path serves the default
indexing stage (`EmbedStage`) and every other `EmbeddingGenerator` caller, so
there one long text pads a whole batch. The fork sorts texts longest-first,
embeds in batches of 8 (`EMBED_BATCH_SIZE`), and returns results in input
order. Measured on 256 mixed-length texts (about 20 to 4000 chars,
AllMiniLML6V2, release build, fresh process, two runs each): wall time fell
from 9.75s / 9.60s to 5.86s / 5.90s, and peak RSS from about 7.6 GiB to about
580 MiB (model-load baseline is about 195 MB). Dynamically quantized models
(the `*Q` variants, for example `AllMiniLML6V2Q`) are exempt: fastembed rejects
batching for them, so they embed each call as a single batch. Reproduce with
the ignored test `vector::embedding::tests::bench_mixed_length_batch`; set
`EMBED_BENCH_MODE=baseline` for the old unsorted call.

## Indexing no longer depends on the working directory

Two read paths (batch READ and single-file watch reindex) opened
workspace-relative paths against the process cwd instead of `workspace_root`.
Running from the workspace root was never affected, but embedding `IndexFacade`
from another cwd produced a silently empty index that still reported success,
and `serve --watch` started from elsewhere failed every reindex with
`No such file or directory`. Both now resolve against `workspace_root` and are
covered by regression tests.

## Workspace lookup stops at the repository boundary

Without `--config`, codanna looks for `.codanna/` in the current directory and
then in each parent. That walk used to run to the filesystem root, so
`codanna index .` at the root of an uninitialized Git repository could pick up
an ancestor `~/.codanna/settings.toml` and scan your home directory
([bartolli/codanna#142](https://github.com/bartolli/codanna/issues/142)). At each directory,
walking upward, the fork now applies three rules in this order:

1. A `.codanna/` directory makes that directory the workspace. Your home
   directory is the exception: its `.codanna/` counts only if it holds a
   `settings.toml` **and** no submodule or linked worktree was passed on the
   way up, because it otherwise holds just codanna's global data. A rejected
   home `.codanna/` ends the walk.
2. A `.git` **file** starting with `gitdir:` marks a linked worktree if its
   target ends in `worktrees/<name>`, or a submodule if its target is under the
   `modules` of a `*.git` or worktree git directory. The walk continues, so the
   workspace of an enclosing repository still applies. A submodule of a
   repository whose git directory is not named `*.git` counts as standalone.
3. Any other `.git` entry (a directory, a `--separate-git-dir` file, a dangling
   symlink) marks a standalone repository: the walk stops.

When nothing is found, `codanna index` initializes `.codanna/` in the current
directory (unless you pass `--config`). In your home directory it does not: with
no `~/.codanna/settings.toml`, it writes nothing and exits with an error; run
`codanna init` there to create a home workspace. If the discovered workspace
directory is a repository root (it has a `.git` entry) and has no
`settings.toml`, `index` creates the file there; otherwise it initializes the
current directory. `serve` in an uninitialized repository writes
`.codanna/index` in the current directory, without a `settings.toml`.
`add-dir`, `remove-dir`, `documents add-collection`, `documents remove-collection`, and `serve --proxy`
fail instead of using a configuration outside the repository.

The other commands, such as `retrieve`, `config`, `list-dirs` and `serve`, run
on the built-in defaults in an uninitialized repository and print the existing
`No configuration file found` warning. Settings from an ancestor workspace do
not apply there: for example, `server.mode = "proxy"` in
`~/.codanna/settings.toml` has no effect.

`CI_` environment variables override settings, and `__` separates nested levels,
with or without `--config` (`CI_INDEXING__PARALLELISM=8` sets
`indexing.parallelism`). A single underscore is part of the field name. The
overrides are never written to `settings.toml`. A variable that names a whole
table with a value that is not a table, such as `CI_SERVER=yes` set by CI
runners, is ignored.

`reindex` with explicit paths confines them to `workspace_root` (or the
`--config` file's workspace, see below), else to the current directory.

A `--config` path names exactly that file: a relative one is no longer searched
for in parent directories, and a path that is not a file prints a warning and
uses the defaults.

### Behaviour change: parent workspaces over several repositories

A workspace in a parent directory of several standalone repositories is **no
longer inherited** from inside those repositories. To keep using it, name its
configuration explicitly:

```bash
codanna --config /work/parent/.codanna/settings.toml index
```

A file created by `codanna init` already records `workspace_root`. A file that
sits directly inside a `.codanna/` directory and sets none gets the directory
holding that `.codanna/` for finding the server and confining `reindex` paths.
Paths in its index stay as they were stored before. A file kept elsewhere must
set it, as a top-level key above the first `[table]`:

```toml
workspace_root = "/work/parent"
```

A submodule or linked worktree still inherits a parent workspace only when no
`.git` directory lies between it and that workspace, and the workspace is not
your home directory. The workspace directory's own `.git` does not count,
because its `.codanna/` is checked first. So a submodule of a repository that
sits under a parent workspace, or a worktree nested inside such a repository,
no longer inherits that workspace.

### Check for an accidental home configuration

Look for `~/.codanna/settings.toml`. If you did not create it on purpose, delete
that file (not the `~/.codanna/` directory, which holds global data). The fix
does not delete it for you, and non-Git directories under your home directory
still inherit it.

## Symlinks and `follow_links`

`[indexing] follow_links` governs two things: the directory walks of code
indexing (`index <dir>`, `reindex`, and the syncs `serve` runs) and the file
watcher of `serve --watch`.

With the default `follow_links = false`, neither follows a symlink found
inside an indexed directory: symlinked directories are not descended into, and symlinked files
are skipped, wherever they point. When the watcher sees an indexed file that has
become a symlink, or now sits behind a symlinked parent directory, it drops that
file's symbols. **Behaviour change:** symlinked files used to be indexed,
including ones pointing outside the workspace.

With `follow_links = true`, symlinks are followed only when their target is
inside `workspace_root`, or inside the walked directory when no
`workspace_root` is set. If `workspace_root` is set but cannot be resolved (for
example, the workspace was moved), directory indexing and `reindex` stop with an
error, and the watcher logs an error and indexes nothing. Indexing a single file
by name still succeeds. Set `workspace_root` to the workspace's current path, or
set `follow_links = false`.

Two things follow symlinks regardless of this setting:

- A path you name yourself, such as `codanna index <link>` or a `reindex` path
  that is a link.
- `documents` collection walks, which index symlinked files (they do not descend
  into symlinked directories).

An indexing run drops the symlinked files an earlier version found inside an
indexed directory. Rows stored under a path outside the workspace, which the
watcher could write when a file was replaced by a symlink, are not dropped that
way. `codanna index --force` rebuilds from the configured roots and clears them,
provided those roots still hold at least one indexable file.

## Document collection controls (`search_documents`)

Additions to `search_documents` and `codanna documents search`:

- **Per-collection default visibility.** `default = false` on a
  `[documents.collections.<name>]` opts it out of searches that name no
  `collection`; naming it explicitly still searches it. Set it at creation with
  `codanna documents add-collection --no-default`; `documents list` annotates
  such collections `(non-default)` (the `--json` form does not carry this yet).
- **Negated glob patterns.** `patterns` accepts gitignore-style `!` entries
  (`["**/*.md", "!docs/internal/**"]`), resolved with the same `ignore` crate
  machinery as `.codannaignore`, so a later `!` actually excludes.
- **Multi-select.** `--collection` and `--exclude-collection` are repeatable
  (allowlist union / denylist on top of the resolved defaults). Over MCP,
  `collection` accepts a string or array and `exclude_collections` an array;
  `codanna mcp search_documents` accepts the same `collection:` /
  `exclude_collections:` / `threshold:` keys.
- **Input validation.** An unknown collection name in `collection` or
  `exclude_collections` is `code: INVALID_QUERY` naming the bad value and
  listing configured names — not a `NOT_FOUND` indistinguishable from a real
  miss. `limit: 0` is likewise rejected (deliberately *not* the `0 = unlimited`
  convention `get_file_outline` uses).
- **`threshold`** (cosine similarity, `[-1, 1]`, same meaning as
  `semantic_search_docs`) drops scored hits below it before `limit`; an empty
  result after the cut is `status: not_found`. No effect on the no-embedding
  fallback path, which scores every hit 0.0.
- **`meta.collections` / `meta.excluded_collections`** on every JSON `success`
  and `not_found` envelope echo the *resolved* filter actually searched.
- **JSON `content_preview` is plain text** — no ANSI escapes or `>>`/`<<`
  markers; the text format keeps them.
- **Clearer tool descriptions.** `semantic_search_docs` (doc comments extracted
  from code symbols) and `search_documents` (indexed markdown collections) now
  each say which corpus they search and point at the other, so an agent picks
  the right one from `list_tools` alone.

- **Collections indexed after server start are visible without a restart.**
  `search_documents` loads the document store on demand, so running
  `codanna documents index` against a live server works on the next call. The
  watcher does not track a late-loaded store; the per-search auto-sync covers it.

Known follow-ups: `codanna documents search --json` still emits highlighted
previews, and KWIC highlighting matches substrings rather than whole words.

## MCP tool enhancements for agent workflows

Every change is additive — omit the new parameters and behavior is identical to
upstream.

- **Structured JSON output.** Every tool accepts `output_format: "text" |
  "json"` (default `"text"`). JSON is an envelope with `status`, `code`,
  `exit_code`, `message`, `data`, and `meta.schema_version`; `status`
  distinguishes `success`, `not_found`, `ambiguous`, and `error`. It is the same
  envelope the CLI `--json` path emits.
- **Batch symbol lookup.** `find_symbols` takes `names: [...]` (up to 1024) and
  returns a per-name map of `found` / `not_found` / `ambiguous` (with
  candidates) in one round-trip.
- **Canonical `name` parameter.** `find_symbol`, `get_calls`, `find_callers`,
  and `analyze_impact` all accept `name`; the old `function_name` /
  `symbol_name` still work as aliases. `find_symbol` also takes a typed
  `symbol_id`.
- **Symbol-scoped reads.** `get_file_outline(path)` lists every symbol in a
  file with kind, signature, visibility, and line range; `read_symbol(name |
  symbol_id)` returns one symbol's exact source span, refusing with a staleness
  report if the file's hash no longer matches the index.
- **Slimmer `analyze_impact`.** `count_only` (symbol and file counts only),
  `max_results` (truncates and flags `truncated` in `meta`), and `group_by:
  kind | file`.
- **File-watch state in server instructions and `get_index_info`.** Server
  instructions gain an INDEX FRESHNESS clause telling agents whether a file
  watcher is active for the serving process — "active" means the unified
  watcher actually started (a `--watch` stdio session, or `--http`/`--https`
  with the watcher spawned), not just `[file_watch] enabled = true` in
  config, since a disabled or failed-to-start watcher never picks up edits.
  `get_index_info` reports the same state: `Active`/`Inactive`/`Unknown` in its
  text output, and `file_watch: true | false | null` in JSON, where `null` means
  the CLI one-shot path (`codanna mcp get_index_info`, which has only a
  facade and no running server; text output says `Unknown`) rather than a
  guessed `false`.

### Test/production classification on `find_callers`

`find_callers` tags each caller `production` or `test`, accepts `filter: all |
production | test` and `count_only`, so "is this safe to delete" becomes "zero
*production* callers". Classification starts from configurable path patterns:

```toml
[caller_classification]
test_path_patterns = ["tests/", "/test/", "*_test.*", "test_*.py", "*.spec.*", "__tests__/"]
```

**Rust `#[cfg(test)]` modules are detected.** Path patterns cannot see an
inline `#[cfg(test)] mod tests` inside a production file, which on a Rust
codebase inverted the feature: a symbol called only by its own unit tests looked
load-bearing. For Rust callers where the path heuristic says `production`,
codanna parses the caller's current source with tree-sitter and re-classifies callers
inside a `#[cfg(test)]` span as `test`. Details:

- Computed at query time from the source on disk — no reindex, nothing
  persisted. Rust only.
- Staleness-guarded: if the file's hash no longer matches the index, or it is
  unreadable or fails to parse, classification falls back to the path heuristic
  for every caller in that file. Every failure path degrades toward
  `production`, so a stale file cannot turn "unsafe to delete" into "safe".
- `#[cfg(feature = "test")]`, `#[cfg(any(test, …))]`, and `#[cfg(not(test))]`
  are correctly *not* test spans (they can compile in a non-test build);
  `#[cfg(all(test, …))]` is.
- Cost is one read and one parse per distinct Rust caller file per call, run
  on a blocking thread outside the index lock; files with no `cfg` substring
  skip the parse.

## Identifying the fork

Fork builds carry a `+rcrsr.N` suffix on the upstream version:

```bash
codanna --version        # e.g. codanna <upstream-version>+rcrsr.N
```

MCP clients see the same string in the `initialize` handshake. The suffix is
semver build metadata — it does not change how the version compares, so a fork
build counts as the same release as its upstream base. `N` is a running count
of fork additions over the whole life of the fork: it only ever counts up, and
moving to a newer upstream base does not reset it. A higher `N` always means
more fork work, but says nothing about which upstream release you are on — read
the base version for that.
