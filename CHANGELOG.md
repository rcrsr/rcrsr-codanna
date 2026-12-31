# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.18.0+rcrsr.15] - 2026-12-31

### Added

- **`index --status` shows when a generation was last written and what deleting it would free:** new TOUCHED and UNSHARED columns, and `touched_seconds` and `unshared_bytes` in `--json`. TOUCHED is the newer of `index.meta`'s `last_modified` and the Tantivy commit time. UNSHARED counts only files no other generation hardlinks, so it does not sum to the total; it is `-` on non-Unix platforms. See RCRSR-README.md § Index generations. ([#101](https://github.com/rcrsr/rcrsr-codanna/issues/101), [#124](https://github.com/rcrsr/rcrsr-codanna/issues/124)) ([#126](https://github.com/rcrsr/rcrsr-codanna/pull/126))

### Changed

- **Behaviour change:** at most 3 previous generations are kept, in addition to the 24-hour age limit. The new `[indexing] previous_generation_max_count` key (default `3`, `0` keeps none) sets the limit. After upgrading, the next GC pass deletes previous generations beyond the newest 3, even ones younger than the age limit, which shortens the rollback window. Both retention keys are read when a process starts, so restart any running server after changing them. ([#124](https://github.com/rcrsr/rcrsr-codanna/issues/124)) ([#126](https://github.com/rcrsr/rcrsr-codanna/pull/126))
- **Behaviour change:** `codanna serve` without `--watch` now hot-reloads an index published by another process whenever its file watcher runs, which is the default. It used to stay on the generation it had loaded, which garbage collection could delete while the server kept writing to it. With `[file_watch] enabled = false` and no `--watch`, restart the server after re-indexing. ([#124](https://github.com/rcrsr/rcrsr-codanna/issues/124)) ([#126](https://github.com/rcrsr/rcrsr-codanna/pull/126))
- **Fork version counter moves to `+rcrsr.15`** for the private additions above (the `index --status` TOUCHED and UNSHARED columns and the `[indexing] previous_generation_max_count` key). The upstream base stays v0.18.0. ([#126](https://github.com/rcrsr/rcrsr-codanna/pull/126))
- **Development tooling:** The Conduct tooling configuration is upgraded, with no change to codanna's behavior. ([#122](https://github.com/rcrsr/rcrsr-codanna/pull/122))

### Fixed

- **A watcher catch-up reindex no longer keeps re-arming itself:** any file-change event during a catch-up walk, such as an ordinary source edit or, on macOS, the build's own writes under `.codanna/`, left the index marked stale, so another catch-up followed and published another generation. Only a new overflow-class signal, or a change that could not be applied during the walk, does that now. On macOS a rescan naming only unwatched directories starts no catch-up; new files there are still picked up. Files and directories deleted during a catch-up are removed from the new generation too. The index directory is never added to the watch set, even without an ignore rule; the exception is an `index_path` of `.codanna` itself, which stays watched for `settings.toml` while its index files do not trigger a catch-up. This cause of the disk filling up was identified from the code; the report was not reproduced. ([#124](https://github.com/rcrsr/rcrsr-codanna/issues/124)) ([#126](https://github.com/rcrsr/rcrsr-codanna/pull/126))
- **Generations share unchanged embeddings:** every incremental build copied the semantic store and rewrote it. Its files are now hardlinked from the parent generation and rewritten only when the embeddings change. The semantic "Updated" time shown by `get_index_info` is now the last real change, also in a running server, and "Created" is no longer reset by each save. ([#124](https://github.com/rcrsr/rcrsr-codanna/issues/124)) ([#126](https://github.com/rcrsr/rcrsr-codanna/pull/126))
- **Garbage collection can no longer delete a generation while it is being published:** a long rebuild overtaken by newer publishes could be deleted by a concurrent GC pass although the publish reported success. Publishing now waits for a running GC pass. Pointer recovery, flat-layout migration and first-run setup now take the same locks, so they cannot undo a concurrent publish or point at a generation being deleted. A catch-up reindex cancelled at shutdown while it waits is not published, and a server keeps answering queries while a broken pointer waits to be repaired. While no valid current generation exists, previous generations are kept. ([#124](https://github.com/rcrsr/rcrsr-codanna/issues/124)) ([#126](https://github.com/rcrsr/rcrsr-codanna/pull/126))
- **Code indexing walks and the watcher no longer read symlinked files when `follow_links` is off:** with the default `[indexing] follow_links = false`, a symlinked file was still indexed, even when it pointed outside the workspace, and `serve --watch` indexed the target when an indexed file or its parent directory was replaced by a symlink. **Behaviour change:** symlinked files are now skipped, including ones pointing inside the workspace. Paths you name yourself (`index <link>`) are still followed, and `documents` collection walks still follow symlinked files. `codanna index --force` clears rows the watcher may have stored from outside the workspace. See RCRSR-README.md § Symlinks and `follow_links`. ([#123](https://github.com/rcrsr/rcrsr-codanna/pull/123))
- **An unresolvable `workspace_root` no longer turns off symlink confinement:** with `follow_links = true`, a `workspace_root` that could not be resolved let symlinks be followed anywhere. Directory indexing and `reindex` now stop with an error that names the path, and the watcher logs it and indexes nothing. Indexing a single named file still succeeds. The watcher also applies the containment check to files that become symlinks after they were indexed. ([#123](https://github.com/rcrsr/rcrsr-codanna/pull/123))
- **The watcher removes rows when no `workspace_root` is configured:** with a `--config` file that omits it, `serve --watch` looked up removed files under a path relative to the current directory, while the index stores them by absolute path, so their rows could stay behind. ([#123](https://github.com/rcrsr/rcrsr-codanna/pull/123))
- **Workspace lookup no longer crosses a repository boundary** ([bartolli/codanna#142](https://github.com/bartolli/codanna/issues/142)): `codanna index .` at the root of an uninitialized Git repository could inherit `~/.codanna/settings.toml` and scan the home directory. The upward search for `.codanna/` now continues past a submodule's or linked worktree's `.git` file and stops at any other `.git` entry. The home directory's `.codanna/` counts only if it holds a `settings.toml` and no such file was passed on the way up. **Behaviour change:** a parent workspace over several standalone repositories is no longer inherited from inside them; pass `--config <parent>/.codanna/settings.toml`, which takes its workspace from that location. A relative `--config` path is no longer searched for in parent directories, and a path that is not a file now warns. `index` no longer auto-initializes the home directory (it exits with an error when there is no home workspace), and creates `settings.toml` in a repository root whose `.codanna/` lacks one. `serve --proxy` forwards `--config` as an absolute path, and finds the server of the workspace holding that file when it sets no `workspace_root`. A relative `--config` no longer misplaces the index of a workspace below the current directory. MCP `reindex` confines explicit paths to the current directory when no workspace is known. An existing `~/.codanna/settings.toml` is not deleted, and non-Git directories under your home directory still inherit it. See RCRSR-README.md § Workspace lookup stops at the repository boundary. ([#123](https://github.com/rcrsr/rcrsr-codanna/pull/123))
- **`add-dir` and `documents add-collection` no longer create `~/.codanna/settings.toml`:** in a directory under your home directory with no workspace of its own, a `~/.codanna/` holding only global data was taken for one, and either command wrote a settings file there. Both now report that no configuration file was found. ([bartolli/codanna#142](https://github.com/bartolli/codanna/issues/142)) ([#123](https://github.com/rcrsr/rcrsr-codanna/pull/123))
- **`documents add-collection` and `remove-collection` honor `--config` when loading:** they loaded the discovered workspace settings and then saved them over the `--config` file, replacing its contents. They now load the same file they save, and record `workspace_root` in a `.codanna/` settings file they create. ([bartolli/codanna#142](https://github.com/bartolli/codanna/issues/142)) ([#123](https://github.com/rcrsr/rcrsr-codanna/pull/123))
- **`CI_` environment overrides use `__` everywhere and are no longer saved:** with `--config`, a single underscore separated nested levels, so `CI_INDEXING__PARALLELISM` did not work there. `__` now separates levels with or without `--config`, and a non-table value for a whole table (`CI_SERVER=yes`) is ignored. **Behaviour change:** the undocumented single-underscore form (`CI_LOGGING_DEFAULT`) stops working. `index <path>`, `add-dir`, `remove-dir`, `documents add-collection` and `documents remove-collection` no longer write `CI_` overrides to `settings.toml`. ([bartolli/codanna#142](https://github.com/bartolli/codanna/issues/142)) ([#123](https://github.com/rcrsr/rcrsr-codanna/pull/123))
- **`codanna index <path>` prints the real index location:** run from a subdirectory of the workspace, it printed `Index saved to: .codanna/index`, although the index was in the workspace root. It now prints the resolved path, as `codanna index` without paths already did. ([bartolli/codanna#142](https://github.com/bartolli/codanna/issues/142)) ([#123](https://github.com/rcrsr/rcrsr-codanna/pull/123))

## [0.18.0+rcrsr.14] - 2026-11-23

### Changed

- **Fork base advanced from upstream v0.17.1 to v0.18.0.** This release carries upstream's 0.18.0 dependency release (see `[0.18.0]` below): tree-sitter 0.27, Tantivy 0.27, fastembed 7.7.1 / ONNX Runtime 1.31 with CPU-only embedding sessions, rmcp 3.11, reqwest 0.13, sysinfo 0.40, and Rust 1.95 as the minimum toolchain. Emission semantics and the Tantivy index format are unchanged; existing indexes keep working without a rebuild. ([#120](https://github.com/rcrsr/rcrsr-codanna/pull/120))
- **One `reqwest` crate instead of two:** upstream moved `reqwest` to 0.13 with `rustls-no-provider`, so the fork's `rmcp_reqwest` alias (a second reqwest 0.13 instance for the proxy's rmcp transport and `serve_tls::pinned_client`) is folded into the single `reqwest` dependency. Because the rustls backend is now compiled into every build, the `ring` crypto provider is installed at startup in every feature configuration, not only with `https-server`. ([#120](https://github.com/rcrsr/rcrsr-codanna/pull/120))
- **`pid_is_alive` treats an unreadable process table as alive:** upstream's guard (sysinfo 0.40 can fail to open the process table) is combined with the fork's zombie check, so lock and staging reclaim only proceed on a completed lookup that finds the pid gone, exited, or a zombie. ([#120](https://github.com/rcrsr/rcrsr-codanna/pull/120))
- **A broken `settings.toml` no longer blocks server management:** upstream v0.18.0 exits 6 for every command but `init` when `.codanna/settings.toml` fails to parse. `codanna ls` and `codanna serve --stop`/`--stop-all`/`--reap`/`--list` read no settings, so the fork reports the error and runs them. ([#120](https://github.com/rcrsr/rcrsr-codanna/pull/120))
- **One-time process-table warning:** when the process table cannot be read, codanna logs one warning per process that names the fail-safe effects (locks and registry entries are kept; the proxy waits out the spawn timeout), instead of one warning per liveness poll. `codanna ls` and memory metrics now report that case instead of staying silent. ([#120](https://github.com/rcrsr/rcrsr-codanna/pull/120))
- **Fork version counter moves to `+rcrsr.14`** for the private additions above (server management that runs on a broken `settings.toml`, the one-time process-table warning, and the fork-pointed Intel Mac installer message). ([#120](https://github.com/rcrsr/rcrsr-codanna/pull/120))
- **Installer points Intel Macs at the fork's last Intel release:** `install.sh` on an Intel Mac names `v0.16.0+rcrsr.12` and the fork's installer, instead of upstream's installer and 0.17.0. ([#120](https://github.com/rcrsr/rcrsr-codanna/pull/120))

## [0.18.0] - 2026-11-22

Dependency release: tree-sitter 0.27, Tantivy 0.27, ONNX Runtime 1.31 through fastembed 7.7.1 with embedding sessions kept on the CPU, and reqwest 0.13 for remote embedding. Emission semantics version is unchanged (4) and so is the Tantivy index format; existing indexes keep working without a rebuild.

### Changed

- fastembed `=7.7.1` and ort `=2.0.0-rc.15` (ONNX Runtime 1.31). Embedding sessions request the CPU device policy. ONNX Runtime 1.31 and later select an execution provider automatically and register CoreML on macOS, which re-plans on every sequence length codanna sends. The Homebrew build of 0.17.1 links Homebrew's ONNX Runtime (1.32 when measured) and ran embedding through CoreML; the 0.17.1 release binaries and source builds on its own pins (ONNX Runtime 1.28) did not. Search results on an index embedded by 0.17.1 are unchanged: the same ranking, scores within 1e-6.
- tree-sitter 0.27.2 (was 0.26.13). The runtime's error recovery changed, so a file the grammar cannot fully parse can yield different symbols. Across eighteen test corpora 16 symbol rows differ, all in three files that contain parse errors under both versions. In one of them, a Kotlin file where an anonymous object delegates to a call and has a body (`object : T by f() { ... }`), the enclosing class and one field are no longer indexed and six methods index as functions. No difference was found in files that parse without errors. Rows change as files are re-indexed, or at once with `codanna index --force`.
- Grammar crates: tree-sitter-php 0.25.2, tree-sitter-c-sharp 0.24.0, tree-sitter-clojure-orchard 0.2.9. Parser output on the test fixtures is unchanged.
- Remote embedding client on reqwest 0.13.5 (rustls with the ring provider). Certificate trust is the operating system's store plus bundled roots; it was bundled roots only.
- Building from source needs Rust 1.95 (was 1.85), set by sysinfo 0.40 and parking_lot 0.13.
- The Linux release binary is built on the pinned `ubuntu-24.04` runner instead of `ubuntu-latest`.
- Tantivy 0.27.0, rmcp 3.11.0, tokio 1.54.1, sysinfo 0.40.4, comfy-table 8.0.1, dirs 7.0.0, parking_lot 0.13.0, axum-server 0.9.2, notify 8.2.2, and patch bumps across the rest of the manifest.

### Fixed

- A `.codanna/settings.toml` that fails to parse is an error: every command except `init` exits 6 and names `codanna init --force`. Before, the command ran on default settings. A `--config <path>` that fails to load also exits 6.
- `install.sh` on an Intel Mac names 0.17.0 as the last release for that platform and prints the command that installs it.

### Removed

- Cargo features `tower-http` and `rustls`. `tower-http` was an unused optional dependency; `rustls` is now a required dependency. `http-server` and `https-server` build the same servers as before.

## [0.17.1+rcrsr.13] - 2026-10-13

### Changed

- **Fork base advanced from upstream v0.16.0 to v0.17.1.** This release carries upstream's 0.17.0 and 0.17.1 changes (see those sections below). **Every existing index is rebuilt once:** emission semantics moved to version 4, so run `codanna index` once per workspace. Intel macOS (x86_64) release binaries are dropped, because ONNX Runtime 1.28 has no Intel macOS build. Building from source no longer needs OpenSSL. ([#118](https://github.com/rcrsr/rcrsr-codanna/pull/118))
- **Process-wide ONNX thread cap now uses upstream's implementation:** the fork's global cap ([#111](https://github.com/rcrsr/rcrsr-codanna/pull/111)) is retired in favor of upstream's shared, capped pool, which takes `semantic_search.embedding_threads` as a parameter and has a capped fallback for each session. The fork's length-sorted batch-of-8 embedding in `FastEmbedGenerator` ([#114](https://github.com/rcrsr/rcrsr-codanna/pull/114)) is kept, because upstream's generator path still embeds unsorted. ([#118](https://github.com/rcrsr/rcrsr-codanna/pull/118))
- **Single-root force reindex seeds Phase 2 from the index:** the fork's shortcut that reused Phase 1's in-memory symbol cache for single-root force reindexes is removed. That cache cannot prove a file is absent, and upstream's dangling-relative-import check needs that. Force reindexing a single-root workspace now pays one symbol scan of the index, the same as upstream. ([#118](https://github.com/rcrsr/rcrsr-codanna/pull/118))

### Fixed

- **A configured root awaiting `codanna index` no longer blocks purging removed roots:** upstream 0.17.0 skips the whole startup sync of a non-semantic command (`retrieve`, `dump`, `mcp`) while any newly configured root is unindexed, so a settings change that swapped one root for another left the dropped root's symbols and embeddings in the index until the next `codanna index`. Only the added root is deferred now; removed roots are purged by the startup sync as before 0.17.0. ([#118](https://github.com/rcrsr/rcrsr-codanna/pull/118))
- **Phase 1 no longer builds a symbol cache nothing reads:** every indexing path seeds Phase 2 from the index, so the in-memory cache Phase 1 filled with every symbol was discarded on every run, costing time and peak memory. It is gone, and `Pipeline::index_and_resolve` now seeds Phase 2 from the index like the other paths, so it sees other roots' symbols and the dangling-relative-import check. ([#118](https://github.com/rcrsr/rcrsr-codanna/pull/118))
- **CLI index progress rate decayed between batches:** the files/s figure on the progress bars divided the count by live wall-clock time since the bar started, but the count only advances when a batch finishes, so the rate fell continuously while a batch was running and jumped when it completed. The rate is now measured up to the last counter change, so it holds steady mid-batch and updates only when a batch lands. The elapsed time shown beside it is still live wall-clock. ([#117](https://github.com/rcrsr/rcrsr-codanna/pull/117))

## [0.17.1] - 2026-10-11

Dependency release: local embedding runs on ONNX Runtime 1.28 through fastembed 7.1.1, OpenSSL leaves the dependency graph on every platform, and the lockfile moves past the open advisories in the HTTP stack. No index or emission change; existing indexes keep working without a rebuild.

### Changed

- fastembed `=7.1.1` and ort `=2.0.0-rc.13` (ONNX Runtime 1.28). The thread cap from 0.17.0 now also applies per session: when the shared pool cannot be committed, each session runs `embedding_threads` intra-op threads with spin-waiting off instead of every CPU.
- Every network path uses rustls: model downloads, the ONNX Runtime binary download at build time, and remote embedding. `openssl-sys` is absent from the dependency graph; building from source no longer needs `libssl-dev`.
- Lockfile refreshed within semver: h2 0.4.20, quinn-proto 0.11.19, rustls-webpki 0.103.15 (past RUSTSEC-2026-0258, RUSTSEC-2026-0185, RUSTSEC-2026-0049 and their siblings), rmcp 3.5.1, tantivy 0.26.2, tokenizers 0.23.2.
- Linux floor for `cargo install`: glibc 2.38+ and libstdc++ from GCC 13+, set by the prebuilt ONNX Runtime binaries (Ubuntu 24.04, Debian 13, Fedora 39 and later). The release binaries are built on Ubuntu 24.04 (glibc 2.39). README states both.
- Search results on an index embedded by 0.17.0 or earlier are unchanged: the same ranking, scores within 1e-6. Indexing with semantic search uses about 40 percent less CPU on the reference machine than 0.17.0.

### Added

- `contributing/scripts/brew-formula-check.sh`: runs the homebrew-core formula through Homebrew's CI shape (`brew style`, from-source install with the fetch hook and `cargo install --offline`, `brew test`, `brew audit --strict`) in the `ghcr.io/homebrew/brew` image before a pull request.

### Removed

- macOS x86_64 (Intel) release binaries and the cargo-binstall override for that target. ONNX Runtime 1.28 has no Intel macOS build, in Microsoft's releases or in the ort crate's prebuilt binaries, so neither the release binary nor `cargo install` can target it. Release binaries are Apple Silicon only; 0.17.0 is the last release for Intel Macs.
- The `brew-update.yml` workflow and the tap `bartolli/homebrew-codanna`. Homebrew installs come from homebrew-core (`brew install codanna`).

## [0.17.0] - 2026-10-11

Watcher, indexing-pipeline, resolution, and local-embedding fixes from the contributor PR batch and reported issues. Emission semantics version 4: existing indexes are rebuilt once (see the note at the end of this section).

### Changed

- `semantic_search.embedding_threads` also sizes one process-wide ONNX Runtime thread pool shared by every local embedding session: about `2N-1` busy threads at peak, clamped to `1..=logical CPUs`, fixed at the first embedding in a process. Before, each of the N sessions ran its own pool sized to every logical CPU with spin-waiting on, so a reindex kept `N x CPUs` threads busy whatever `indexing.parallelism` said. Embedding batches are length-sorted and 8 texts per call (was 64, unsorted) in symbol indexing and in the document store, which bounds the ONNX arena by the batch instead of the corpus mix. Embeddings and search scores are unchanged. (GH #138)
- TypeScript and JavaScript `import { member as local }` records the imported member name; calls through the alias resolve to the member. Emission semantics version 4.
- macOS watcher: each handler root registers one recursive FSEvents watch, once per process, instead of one watch per directory; FSEvents stopped delivering events above 4,096 registered paths. Other platforms keep one non-recursive watch per directory, registered in one batch per site.

### Fixed

- TypeScript and JavaScript relative imports whose target file is absent from the index are negative evidence: a name imported through such a path no longer resolves by name to an unrelated symbol, including symbols in other languages. Files governed by a tsconfig or jsconfig with `moduleSuffixes` or `rootDirs` are exempt.
- The resolution cache loaded at most 1,000,000 symbols; larger indexes lost cross-file edges. Every symbol loads. (PR #125)
- A watch event for an unchanged file rewrote the semantic snapshot and sent a notification; the cached result is preserved. (PR #137)
- Vector payload writes are buffered; one write syscall per `f32` before. (PR #131)
- Watcher event delivery never blocks the FSEvents thread; a full channel could wedge the watcher and keep a stdio server from exiting.
- `serve --watch`: a settings reload watches the roots it adds and records them in index metadata, so the next command does not re-index them (GH #129); hot reload holds the facade write guard across the load, so a commit cannot land between the load and the swap.
- `codanna index` beside a busy index writer fails with the error instead of reporting success with zero relationships; the watcher reports the affected roots and the heal.
- A failed relationship store or commit in Phase 2 is an error and nothing from that batch is reported written. Phase 2 releases the Tantivy writer when it returns; a reindex that resolved only definitions used to hold the lockfile, and `codanna index` beside `serve --watch` failed with `LockBusy`.

### Added

- `contributing/scripts/resource-profile.py`: wall, CPU, peak RSS, and running-thread profile of one `codanna index` run in a fresh workspace.

Indexes written by 0.16.0 or earlier carry emission version 3. Every command except `codanna index` refuses them with exit code 7 and the rebuild instruction; an MCP server started on one serves no tools and names the rebuild. Run `codanna index` once per workspace: it rebuilds from scratch, and workspaces with semantic search enabled re-embed.

## [0.16.0+rcrsr.12] - 2026-10-02

### Fixed

- **A stale on-disk Tantivy schema silently mismapped field handles:** opening an index whose schema differed from the build's (field count, or a field's name or value type at a position) read the wrong fields instead of failing. Opening now checks the on-disk schema and refuses with a `SchemaMismatch` error that names the index path and says to run `codanna index --force`; the CLI exits with the blocking-error code (2), the same as a corrupted index, and a clone-from-current build of a stale generation fails the same way (a fresh build never opens the stale parent). ([#42](https://github.com/rcrsr/rcrsr-codanna/issues/42)) ([#115](https://github.com/rcrsr/rcrsr-codanna/pull/115))
- **A full reindex that lost an indexed root published a partial or empty generation and reported success:** a reindex whose build starts empty (a `force` reindex, the stale-root fallback where a recorded root is no longer configured, or a build with no current generation) published whatever the walk produced even when an indexed root failed to index (`paths_failed > 0`). It now discards the build and returns `IndexError::ReindexWalkFailed` (status code `REINDEX_WALK_FAILED`); the served generation is unchanged and no reload is broadcast. The MCP `reindex` tool returns an internal error whose text includes the recovery steps, and the watcher's catch-up reindex counts the refusal as a failed attempt (bounded by the 5-attempt cap per episode) without broadcasting a reload. Incremental (clone-from-current) reindexes still publish and report `paths_failed`, because the clone keeps the failed root's unchanged rows; scoped `paths` reindexes mutate in place and can only report; per-file failures (`files_failed`) alone never block a publish. Known limit: an unreadable root directory is skipped by the walker without counting as `paths_failed`, so this check does not catch it. ([#115](https://github.com/rcrsr/rcrsr-codanna/pull/115))
- **Document collections indexed after server start never loaded:** a server started before `codanna documents index` kept reporting "document search not available" until restarted. `search_documents` now loads the document store on demand through a shared slot, so collections indexed after start become searchable without a restart; a failed load leaves the slot empty and further calls return nothing without reloading until a 10-second cooldown elapses, after which the next call retries. The file watcher does not track a late-loaded store; the per-search auto-sync covers it. ([#64](https://github.com/rcrsr/rcrsr-codanna/issues/64)) ([#115](https://github.com/rcrsr/rcrsr-codanna/pull/115))
- **Default embedding paths still padded batches to the longest text and spiked memory:** the length-sort and batch-of-8 fix from #111 only covered the semantic pool's `embed_parallel`; the indexing `EmbedStage`, document embedding (`src/documents/store.rs`), and any other `EmbeddingGenerator` caller called `FastEmbedGenerator::generate_embeddings` with fastembed's default batch of 256. It now sorts texts longest-first, embeds in batches of 8, and restores input order, so every path gets the fix from one place. Dynamically quantized models (the `*Q` variants such as `AllMiniLML6V2Q`) are the exception: fastembed rejects batching for them, so they keep one batch per call and gain no padding reduction. Measured on 256 mixed-length texts (about 20 to 4000 chars, AllMiniLML6V2, release build): wall time fell from 9.75s / 9.60s to 5.86s / 5.90s, and peak RSS from about 7.6 GiB (7,987,276 KiB) to about 580 MiB (593,836 / 584,576 KiB); model-load baseline is about 195 MB. ([#113](https://github.com/rcrsr/rcrsr-codanna/issues/113)) ([#114](https://github.com/rcrsr/rcrsr-codanna/pull/114))
- **Embedding during indexing pinned every core and used gigabytes of memory regardless of `indexing.parallelism`:** fastembed gives each of the `semantic_search.embedding_threads` model instances its own ONNX Runtime thread pool sized to every CPU, with spin-waiting on, so a full or catch-up reindex kept `embedding_threads × ncpu` threads busy (84 on a host with 28 logical CPUs, enough to wedge it). Batches of 64 texts were also padded to their longest text, so most of each model call was spent on padding, and ONNX Runtime kept the resulting peak memory for the life of the process. All embedding sessions now share one process-wide ONNX Runtime pool capped at `embedding_threads` threads with spin-waiting off. Texts are sorted by length and embedded in batches of 8. Measured on a full index of 9.5k symbols on a 16-core / 32-thread host: CPU time fell from 1165s to 46s, wall time from 41s to 10s, and peak RSS from 12 GB to 1.4 GB. Incremental reindexes use the same path and benefit equally. ([bartolli/codanna#138](https://github.com/bartolli/codanna/issues/138)) ([#111](https://github.com/rcrsr/rcrsr-codanna/pull/111))

### Changed

- **`reindex` results report failures:** the JSON `data` gains additive `files_failed` and `paths_failed` fields (files that failed to read, parse, or index, and paths that failed outright), and the watcher's catch-up reindex logs a warning when either is non-zero. Existing fields are unchanged, but `IndexStats.files_failed` now also counts index-stage failures (it was read and parse failures only), so the CLI "Files failed" count can rise, and the text-mode result gains a "Failures: N file(s) and M path(s) failed to reindex" line when either count is non-zero. ([#115](https://github.com/rcrsr/rcrsr-codanna/pull/115))
- **Stricter `mcp-test` smoke check:** `contributing/scripts/full-test.sh` now fails the MCP smoke test on a tracing WARN or ERROR line in the output as well as on a non-zero exit (one benign first-run message is allowlisted), and prints the log on failure. ([#115](https://github.com/rcrsr/rcrsr-codanna/pull/115))

## [0.16.0+rcrsr.11] - 2026-09-30

### Fixed

- **`serve --proxy` blocked the MCP client while the backing server spawned:** the proxy dialed (and possibly spawned) the backing server before answering `initialize`, so a cold start could exceed the client's handshake timeout. The proxy now dials in the background, answers the handshake and `tools/list` immediately, and tool calls return a not-ready `isError` result until the backend is up. ([#108](https://github.com/rcrsr/rcrsr-codanna/issues/108)) ([#109](https://github.com/rcrsr/rcrsr-codanna/pull/109))
- **Index-reading commands re-ran a forced full reindex on every start when `indexing.indexed_paths` used a non-canonical spelling:** `serve`, `retrieve`, `mcp`, and `dump` re-parsed and re-embedded every file each start when `settings.toml` held a relative `.`, a symlink, or a `..` path, because the pre-dispatch sync compared raw config paths against the canonical paths stored in the index; a `codanna index` run moments before did not help, and for `serve --http` the rebuild ran before the listener bound, so `serve --proxy` auto-spawn could exceed `spawn_max_wait_ms`. Paths are now compared canonically, a newly configured root is caught up incrementally (unchanged files are hash-skipped; a full forced index only on an empty index), and a configured root that does not exist is skipped with a warning and retried on the next start instead of aborting the sync. ([#108](https://github.com/rcrsr/rcrsr-codanna/issues/108)) ([#109](https://github.com/rcrsr/rcrsr-codanna/pull/109))
- **Removing a directory from `indexing.indexed_paths` left its symbols, relationships, and embeddings in the index:** the startup sync dropped the root from tracked paths and counted it as removed, but the cleanup step was a no-op, so search results kept returning content from directories no longer configured. The sync now purges, in one batched cleanup, every stored file under a removed root that is not also under a root that stays configured (nested roots are respected, and a root whose directory was deleted from disk is still purged). If the purge fails, the sync errors before the root is dropped, so the next start retries. A purge on an index of 100k or more files errors instead of running partially, and removals are deferred while any configured root is temporarily unresolvable. ([#108](https://github.com/rcrsr/rcrsr-codanna/issues/108)) ([#109](https://github.com/rcrsr/rcrsr-codanna/pull/109))
- **Relative `indexing.indexed_paths` entries were resolved against the current directory instead of the workspace:** running `retrieve`, `serve`, `mcp`, or `index` from a subdirectory resolved `"."` to that subdirectory, treated it as a newly added root, re-synced it, and published a new index generation whose stored root pointed at the wrong directory. Relative entries now resolve against the workspace anchor (the directory containing `.codanna/`, or the config file's parent for a config outside `.codanna`; a relative `--config` is first made absolute), then `workspace_root`, then the current directory. `settings.toml` keeps each entry as written. The CLI sync, seed, `--force`, `codanna index` with no paths, `mcp --watch`, and `--prune-indexed-paths` use the resolved list. The `reindex` tool, `codanna mcp reindex`, the stale-generation check, and path-emission bases read the resolved list too. Known limit: a running server freezes its settings at startup, so a root added to `indexed_paths` live is indexed but dropped by the next catch-up rebuild; restart the server after editing `indexed_paths`. ([#108](https://github.com/rcrsr/rcrsr-codanna/issues/108)) ([#109](https://github.com/rcrsr/rcrsr-codanna/pull/109))

### Changed

- **`serve --proxy` no longer exits when the backing server cannot be spawned or reached:** a failed dial is reported as an `isError` tool result (`codanna backend unavailable: ...`) and the next call retries; the process exits only on a missing workspace root or stdio failure. `initialize`, `get_info`, and `tools/list` are answered locally by the proxy, and a mid-session revive no longer blocks the calling request: a call that finds the backing server dead returns not-ready immediately and redials in the background. The proxy's registry entry is written at startup with status `healthy` and refreshed with the dialed scheme after each connect. ([#108](https://github.com/rcrsr/rcrsr-codanna/issues/108)) ([#109](https://github.com/rcrsr/rcrsr-codanna/pull/109))

## [0.16.0+rcrsr.10] - 2026-09-30

### Fixed

- **MCP server instructions no longer imply the index may be stale when scoping `get_calls`/`find_callers`/`analyze_impact` as approximate:** the caveat, still scoped to exactly those three tools, previously read "treat as hints" without saying why; it now explains that these tools report call edges resolved statically at index time (an edge is only recorded when its target resolves unambiguously), so an empty or short result is not evidence that the index is stale or that other tools are unreliable. Server instructions also gain an INDEX FRESHNESS clause: `find_symbol`/`search_symbols`/`get_file_outline`/`read_symbol` report indexed facts, `read_symbol` refuses stale spans, and whether a file watcher is active for the serving process (when it is, on-disk edits including uncommitted ones are picked up automatically). `get_index_info` now reports the same file-watch state in both its text and JSON output. ([#105](https://github.com/rcrsr/rcrsr-codanna/issues/105)) ([#106](https://github.com/rcrsr/rcrsr-codanna/pull/106))

## [0.16.0+rcrsr.9] - 2026-09-25

### Fixed

- **`serve --proxy` omitted `resultType` for 2026-07-28 clients:** the proxy's upstream leg negotiates a legacy session, so the backing server stripped `resultType: "complete"` and the proxy forwarded results without it; Claude Code rejected `tools/list` with "missing required resultType". Forwarded results now carry `resultType: "complete"` when absent (still stripped for legacy downstream clients). ([#103](https://github.com/rcrsr/rcrsr-codanna/pull/103))
- **`serve --proxy` gave up on a slow-starting backing server:** when a spawned server outlived `spawn_timeout_ms` (cold index load, first embedding-model download), the proxy exited with `SpawnTimeout` while the server kept starting. The conduct launcher then fell back to its own bridge, which could not see the not-yet-listening server and spawned a second, unregistered one on the same index (`codanna ls` showed a `spawning` row plus an `unknown` one). The proxy now keeps waiting while that spawn is alive, up to the new `[server] spawn_max_wait_ms` (default `120000`); a spawn that dies still fails immediately. ([#103](https://github.com/rcrsr/rcrsr-codanna/pull/103))

### Changed

- **Previous-generation GC is now age-based, not count-based:** `gc()` used to keep the single newest `previous` generation indefinitely; it now deletes any `previous` generation older than `indexing.previous_generation_max_age_hours` (default `24`), regardless of count, since a rollback target's value decays with the age of the source tree, not with generation count. Set the new config knob to `0` to delete every `previous` generation on the next GC pass instead of waiting. ([#102](https://github.com/rcrsr/rcrsr-codanna/pull/102))

## [0.16.0+rcrsr.8] - 2026-09-15

### Added

- **`codanna serve --stop --timeout <secs>` / `--no-force`:** `--stop` now escalates to SIGKILL on its own, and reaps the target's registry entry directly, if the target has not exited within `--timeout` seconds (default 5) of the initial SIGTERM; `--no-force` opts out and reports the still-alive state instead, matching the previous behavior. ([#97](https://github.com/rcrsr/rcrsr-codanna/pull/97))
- **`codanna serve --stop-all --include-unknown`:** `--stop-all` can now additionally sweep unregistered pids that still independently pass the `codanna serve` process-identity check (re-validated immediately before each is signaled), not just registered targets; these need no registry cleanup and are counted separately from registered targets in the summary line ("stopped N registered, M unknown"). `--include-rogue` is kept as a deprecated alias for one release cycle. ([#97](https://github.com/rcrsr/rcrsr-codanna/pull/97))
- **`codanna index --prune-indexed-paths`:** drops tracked `indexed_paths` entries from the current generation's `index.meta` that are ghosts (no longer a directory on disk) or strays (outside `workspace_root` and not listed under `indexing.indexed_paths` in `settings.toml`). Configured out-of-tree roots are kept, since indexing a project from outside its directory is supported upstream. Metadata-only, like `--status`/`--gc`. ([#97](https://github.com/rcrsr/rcrsr-codanna/pull/97))

### Changed

- **`codanna ls`:** the SOURCE column value for an unregistered `codanna serve` pid discovered only by the process-table scan is now `unknown` (previously `rogue`). ([#97](https://github.com/rcrsr/rcrsr-codanna/pull/97))
- **`codanna ls`:** the STATUS column value for a registered proxy whose backing server is gone, dead, or unknown is now `detached` (previously `orphaned`); the proxy is still live and will revive a backing server on its next delegated call, which "orphaned" misread as dead.
- **`codanna index --status`:** the human-readable output is now a fixed-width table like `codanna ls` (`ID STATE AGE SIZE ERROR`) with humanized age (`23h 19m`) and size (`27.6 MiB`) instead of one `key=value` line per generation. `--status --json` is unchanged.
- **`codanna serve --stop <pid>` no longer requires registry membership:** a numeric `--stop <pid>` selector now accepts any pid that independently passes the `codanna serve` process-identity check, registered or not -- the previous `--include-rogue` opt-in for `--stop` is gone, since the identity check was always the real safety net, not registry membership. Stopping an unregistered pid this way prints a one-line note. A workspace-root path selector is unaffected: it still only resolves through the registry. `--include-rogue`/`--include-unknown` are now exclusively `--stop-all` flags (see above); using either with `--stop` is rejected at the CLI level. ([#97](https://github.com/rcrsr/rcrsr-codanna/pull/97))
- **`codanna serve --kill-all` renamed to `--stop-all`:** matches the SIGTERM-by-default, `--force`-for-SIGKILL semantics of `--stop`, which `--kill-all` never implied. `--kill-all` is kept as a deprecated alias for one release cycle: it still works, but prints a deprecation notice to stderr. ([#97](https://github.com/rcrsr/rcrsr-codanna/pull/97))
- Minimum supported Rust version raised to 1.89 (from 1.85), enabling stable `std::fs::File::try_lock`/`unlock`.
- **Index generations:** Full code reindex now builds into a fresh on-disk generation and publishes it atomically instead of clearing and rebuilding the live Tantivy index in place; concurrent readers never observe an empty or half-populated index during reindex, the `reindex` MCP tool, or watcher catch-up. Includes new `codanna index --status`/`--gc`/`--rollback` commands and fixes for dropped semantics in staged reindex and missing publishes on deletion-only runs. ([#96](https://github.com/rcrsr/rcrsr-codanna/pull/96))
- **Stale indexed paths warn instead of silently walking nothing:** a startup catch-up or `--force` rebuild now logs one `WARN` per tracked root (from `settings.toml`'s `indexing.indexed_paths`) that no longer exists on disk, pointing at `codanna remove-dir <path>`; the `ReindexHasNothingToRebuild` refusal is reserved for the case where every tracked root is gone. ([#97](https://github.com/rcrsr/rcrsr-codanna/pull/97))
- **Bounded, interrupting shutdown:** `--http`/`--https` now bound the post-signal watcher-handle joins to ~3s and exit regardless of whether they settle (registry/discovery cleanup already ran first), and the unified watcher's shutdown path now `abort()`s an in-flight catch-up reindex instead of waiting for it to finish -- safe because of index generations: an aborted build only orphans a half-built generation, reaped by GC on the next start. Stdio mode now also handles SIGTERM (dropping its serve lockfile) instead of relying on the default disposition. ([#97](https://github.com/rcrsr/rcrsr-codanna/pull/97))
- **Watcher catch-up reindex is now incremental:** the overflow/rescan, backend-error, and `startup_catch_up` recovery paths now run a `CloneCurrent` staged build (clone the current generation -- Tantivy segments hardlinked, the semantic store and `index.meta` byte-copied -- then the ordinary hash-skip walk) instead of a forced full re-parse and re-embed of every indexed root, so a checkout stampede or short downtime costs roughly what the files that actually changed cost, not a full rebuild. Vanished files inside a still-configured, still-present root are still cleaned up by the walk. If a previously-indexed root was removed from `indexing.indexed_paths` or its directory disappeared, and at least one other configured root remains valid, the catch-up automatically falls back to a one-time fresh rebuild instead of carrying that root's rows forward forever; with no configured root left valid at all, an episode now converges quietly (skipping the clone entirely) instead of logging five `ERROR` lines and giving up. A full rebuild remains available on demand via `codanna index --force` / `reindex force:true`; no `catch_up_mode` knob was added. ([#95](https://github.com/rcrsr/rcrsr-codanna/issues/95)) ([#98](https://github.com/rcrsr/rcrsr-codanna/pull/98))
- **Post-open semantic attach and enable-rule deduplicated:** the three copies of the "reattach semantic search + restore `indexed_paths` after opening a generation" block (`load_facade_impl`, `open_build` clone path, `swap_in`) now share `IndexFacade::attach_persisted_state`, and the two drifting copies of the "should this facade enable semantic search" rule (`main.rs` and `reindex_locked`) now share `IndexFacade::wants_semantic_search`. Behavior is unchanged; only the log wording at those sites is now uniform. ([#94](https://github.com/rcrsr/rcrsr-codanna/issues/94)) ([#98](https://github.com/rcrsr/rcrsr-codanna/pull/98))

## [0.16.0+rcrsr.7] - 2026-09-11

### Fixed

- **`codanna serve` idle-shutdown exit and `codanna ls` display fixes:** idle-shutdown on `--http` and `--https` modes now exits cleanly instead of hanging when background `--watch` tasks ignore SIGTERM. `codanna ls` also corrects misreported binary versions at different paths and no longer shows orphaned proxies as healthy. ([#92](https://github.com/rcrsr/rcrsr-codanna/pull/92))

## [0.16.0+rcrsr.6] - 2026-09-09

### Added

- **`codanna serve --kill-all` / `--include-proxies`:** stop every registered server in one command instead of one `--stop <pid>` at a time. Sweeps every live (non-stale) registry entry, signaling each the same way `--stop` does (SIGTERM by default, SIGKILL with `--force`); by default only backing-server entries are targeted, and `--include-proxies` (requires `--kill-all`, mutually exclusive with `--stop`) widens the sweep to registered proxies too. Every target is attempted regardless of an earlier target's failure, and the command exits `0` only if all of them stopped. ([#89](https://github.com/rcrsr/rcrsr-codanna/pull/89))
- **`codanna ls` gains a VERSION column:** registered rows (server or proxy) show the `codanna` version the process recorded when it started; rogue rows (no live registry entry) instead show `same`, `other`, `deleted`, or `-`, from a pure path comparison between the rogue binary on disk and the `codanna ls` process's own binary -- never an exec or `--version` probe of the rogue process. ([#89](https://github.com/rcrsr/rcrsr-codanna/pull/89))
- **Server registry gains a `version` field:** `RegistryEntry` now records the `codanna` version (`env!("CARGO_PKG_VERSION")`) of the process that wrote it, backing the new `codanna ls` VERSION column. Defaults to an empty string via `#[serde(default)]` so entries written by older builds still deserialize. ([#89](https://github.com/rcrsr/rcrsr-codanna/pull/89))

## [0.16.0+rcrsr.5] - 2026-09-09

### Added

- **`search_documents` relevance threshold:** the MCP tool (and `codanna mcp search_documents threshold:<score>`) now accepts an optional `threshold`, a minimum cosine similarity score (range [-1, 1], same metric `semantic_search_docs` uses). Scored results below it are dropped before `limit` applies, and an empty result after the cut returns `status: not_found`, so a caller can tell "nothing relevant" from "best of a bad lot". Omitting `threshold` reproduces the previous behavior exactly. The no-embedding fallback path (which scores every hit at 0.0) is unaffected. ([#65](https://github.com/rcrsr/rcrsr-codanna/issues/65)) ([#81](https://github.com/rcrsr/rcrsr-codanna/pull/81))
- **`search_documents` echoes its resolved collection filter:** JSON envelopes from the MCP tool and the CLI wrapper now carry `meta.collections` and `meta.excluded_collections` on both `success` and `not_found`, reflecting the post-merge sets actually searched and excluded (including collections dropped by `default = false`), so a caller can see which collections a result came from. Both fields are additive and omitted when unset. ([#66](https://github.com/rcrsr/rcrsr-codanna/issues/66)) ([#81](https://github.com/rcrsr/rcrsr-codanna/pull/81))

- **`codanna ls` — top-level listing of every codanna process:** merges three sources into one read-only table (PID / KIND / SOURCE / PORT / SCHEME / STATUS / WORKSPACE): registered backing servers, registered proxies attributed to the backing server that shares their workspace root, and *rogue* `codanna serve` processes found by a full process-table scan that have no live registry entry (marked `rogue`, with workspace/port filled in best-effort from the process cwd, `.codanna/serve.json`, or a `--bind` argument). Rogue detection requires the executable basename to be `codanna` *and* an exact `serve` argument token, so unrelated processes that merely mention "codanna" never match. `ls` never reaps, signals, or rewrites registry files. Proxies (`codanna serve --proxy`) now write a lightweight `role: proxy` registry entry on connect and remove it on graceful exit; a crashed proxy's leftover entry is pruned by the existing staleness/`--reap` machinery. `RegistryEntry` gains a `role` field (`server` | `proxy`) that defaults to `server`, so entries written by older builds still parse. ([#82](https://github.com/rcrsr/rcrsr-codanna/issues/82)) ([#83](https://github.com/rcrsr/rcrsr-codanna/pull/83))
- **`codanna serve --stop <pid> --include-rogue`:** an explicit opt-in that lets `--stop` target a pid that is *not* in the per-user registry, as long as it still independently passes the `looks_like_codanna_serve` identity check — so a rogue server surfaced by `codanna ls` can actually be cleaned up. Without the flag, `--stop` keeps its registered-only contract unchanged; with it, a non-codanna pid is still refused. ([#82](https://github.com/rcrsr/rcrsr-codanna/issues/82)) ([#83](https://github.com/rcrsr/rcrsr-codanna/pull/83))

### Changed

- **`search_documents` rejects bad input instead of returning a plausible empty result:** an unknown name in `collection` or `exclude_collections` now returns `code: INVALID_QUERY` with a message naming the bad value and listing the configured collection names, instead of an ordinary `NOT_FOUND` indistinguishable from a genuine miss; `limit: 0` is likewise rejected with `INVALID_QUERY` rather than silently returning zero results (`get_file_outline`'s `max_results: 0` = unlimited is unchanged). The pre-existing `ConflictingCollectionFilter` error (a name in both `collection` and `exclude_collections`) is reclassified from `INDEX_ERROR` to `INVALID_QUERY` for consistency, via a new `DocumentStoreError::is_invalid_input` classifier. Validation runs once, in `DocumentsConfig::validate_search_inputs`, before auto-sync and before any config-sourced defaults are merged in, and is shared by the MCP tool and the CLI JSON path. `codanna mcp search_documents` now also accepts `exclude_collections:` and `threshold:` as argument keys (the former was carried by the request struct but rejected by the CLI's key vocabulary). ([#66](https://github.com/rcrsr/rcrsr-codanna/issues/66), [#67](https://github.com/rcrsr/rcrsr-codanna/issues/67)) ([#81](https://github.com/rcrsr/rcrsr-codanna/pull/81))

### Deprecated

- **`codanna serve --list` deprecated in favor of `codanna ls`:** `--list` now prints a one-line deprecation notice to stderr, then delegates entirely to the same merge/table-building logic `codanna ls` owns, so the two commands always agree on their output. `--list` is kept for one release cycle for compatibility; prefer `codanna ls` going forward. ([#83](https://github.com/rcrsr/rcrsr-codanna/pull/83))

### Fixed

- **`discover_or_spawn` notices a dead spawned child instead of waiting out `spawn_timeout_ms`:** the spawn-wait loop now polls the spawned backing server's exit status alongside the health/record poll. If the child exits before the deadline (e.g. an index-format mismatch that makes `codanna serve --http` exit immediately with code 7), the proxy fails within milliseconds with a new `DiscoveryError::SpawnedProcessExited { code, stderr }` that carries the child's exit code and a bounded tail of its stderr, instead of a generic `SpawnTimeout` after the full 8 s wait with no hint of what went wrong. The child's stderr is redirected to a temp file (never a pipe), so a healthy backing server that outlives the proxy is never exposed to `EPIPE`. A slow-but-alive child still yields `SpawnTimeout` as before. ([#80](https://github.com/rcrsr/rcrsr-codanna/issues/80)) ([#83](https://github.com/rcrsr/rcrsr-codanna/pull/83))
- **`search_documents` JSON output no longer embeds terminal escapes:** with `output_format: json`, `content_preview` is now plain text — no ANSI color sequences (`\x1b[1;36m` / `\x1b[0m`) and no `>>`/`<<` highlight markers — while KWIC windowing is preserved. The text-format render keeps its highlighting unchanged. Implemented by turning off the existing `[documents.search] highlight` knob for JSON callers at preview-generation time, so no post-hoc stripping is needed. The sibling `codanna documents search --json` command shares the root cause and is deliberately left for a follow-up; word-boundary KWIC matching (the secondary note in the issue) is likewise out of scope here. ([#68](https://github.com/rcrsr/rcrsr-codanna/issues/68)) ([#81](https://github.com/rcrsr/rcrsr-codanna/pull/81))

## [0.16.0+rcrsr.4] - 2026-09-08

### Added

- **Release SOP:** Documented this fork's release version/tag scheme, changelog stamping rules, and pre-tag verification steps. ([#78](https://github.com/rcrsr/rcrsr-codanna/pull/78))

### Changed

- **Upstream base v0.16.0:** advanced the fork's upstream base from v0.13.1 to v0.16.0 (through 0.13.2, 0.13.3, 0.14.0, and 0.15.0; see the version sections below for upstream's changes) and bumped dependencies (rmcp 3.1.4, tree-sitter 0.26.13, thiserror 2.0.20, clap 4.6.6, ignore 0.4.33, rcgen 0.14.9, async-trait 0.1.92). The crate version is now `0.16.0+rcrsr.4` (base advanced from v0.13.1, and the monotonic `+rcrsr` counter incremented from `.3` to `.4` for the fork-private reconciliation in this release). Index format stays v3; no data migration or forced rebuild. Fork-private capabilities reconciled against the new base ([#76](https://github.com/rcrsr/rcrsr-codanna/pull/76)):
  - **KEEP unchanged** (additive; the base still lacks the capability): `serve --proxy` mode, the reindex watch-queue overflow catch-up (`refresh_on_overflow`), the `reindex` MCP tool's serialization gate (`reindex_gate`), scoped document collections, `read_symbol`'s complete-span reads (`get_file_outline`, `SymbolSpan`/`extract_span`).
  - **ABANDON** (base converged on an equivalent solution): the fork's inline 1-indexed `range.start_line`/`end_line` JSON-boundary logic in `search.rs`/`symbols.rs` — upstream now emits the same 1-indexed convention at the same boundary; the fork's duplicate inline `+1` was removed in favor of upstream's.
  - **UNION** (adopted upstream's slice, kept the fork's delta): `io/envelope.rs` now carries upstream's `begin`/`summary` dump-streaming markers alongside the fork's pre-existing `ambiguous(message, data)` constructor and its `ResultCode` handling.
  - **KEEP — convergence verified false** (a naive "take upstream" would have reintroduced a bug): `storage/tantivy/writer.rs`'s retry stays on the fork's `is_transient_writer_error`, which matches the concrete `LockFailure(LockBusy, _)` / `LockFailure(IoError)` / `IoError` variants. Upstream's own new `create_writer_with_retry` classifies via `source().downcast::<io::Error>()`, which never matches `LockError::LockBusy` on tantivy 0.26 — a lookalike that does not cover the case the fork's retry (#41) exists to survive. Upstream's 0.13.3 segment-merge-wait fix (`wait_merging_threads()` before releasing the writer) was adopted as an additional layer composed with, not replacing, the fork's retry.
  - **EXTEND** (re-verified, already landed): the fork's first-class `#[tool] reindex` (discoverable in `list_tools`, `codanna mcp reindex` CLI, `documents` reindex) stays wired to all three `server.rs` constructors, `KNOWN_TOOLS`, and the CLI match arm, sitting on top of upstream's `handle_force_reindex`/`run_reindex` primitive.

### Fixed

- **Backing-server lifecycle:** Proxy backing servers now have a per-user registry for lifecycle management and spawn-deduplication. Default idle shutdown is 4 hours. ([#77](https://github.com/rcrsr/rcrsr-codanna/pull/77))

## [0.16.0] - 2026-08-29

Receiver-typed call resolution reaches seven more languages: local and parameter declarations now supply receiver types for PHP, Java, Kotlin, Go, Swift, GDScript, and C#. Index format and emission semantics are unchanged (v3); receiver bindings are resolved in memory and never persisted.

### Added

- Variable-binding channels (`find_variable_types` / `extract_parameter_type`) for PHP (typed and promoted parameters, constructor-assigned locals, typed properties), Java (local declarations, `var` with constructor initializer), Kotlin (annotated properties and parameters), Go (composite literals, `var` declarations, `&T{}`), Swift (annotation- and initializer-typed `let`/`var`, labeled and `inout` parameters, `Type.init`), GDScript (`var x: Type`, `X.new()` on `=` and `:=`, typed parameters), and C# (parameters with `ref`/`out`/`in`, generics reduced to the base identifier, nullable and qualified types). Member calls on receivers bound by these declarations now resolve; factory-call initializers (`makeThing()`, `NewT()`) stay unbound by design.
- `resolution_precision` example: per-edge precision verdicts (class-match / inherited / implementor / mismatch) for receiver-typed call edges against corpus source, with tree-sitter extraction for PHP, Java, Kotlin, Go, and Swift alongside the original JS-family heuristics.

### Fixed

- A resolution tier that rejected its own candidate ended resolution for that call; rejected picks now fall through to the typed-receiver arm.
- PHP binding names carry the `$` sigil, matching the receiver form on call rows; the join between the two previously dropped every PHP variable receiver.
- C# annotation-typed locals bound raw type text (`List<Item>`, `Session?`, `Foo.Bar`) that could never match a member's class; both capture arms now reduce to the same base-identifier form.

Indexes built at 0.15.0 or earlier lack the new receiver-typed edges until one `codanna index --force` with this version; incremental re-index adopts them per file as files change.

## [0.15.0] - 2026-08-28

Fixes Rust call resolution for module-anchored qualified calls and updates the bundled Claude Code plugin skills and README demos. Index format and emission semantics are unchanged (v3).

### Fixed

- Rust free-function calls qualified with `crate::`, `super::`, or `self::` resolve on the static-call path. The anchor resolves against the calling file's module identity; a candidate matches in the resolved module or a segment-aware descendant (definitions re-exported one level down, as in the six-file parser layout). Multiple surviving candidates pass through the existing disambiguation gate; unresolvable anchors fail closed. These calls previously resolved to nothing, so `crate::`-style call edges were missing from call graphs.

### Added

- Demo recordings: committed scenes under `contributing/demos/` regenerate the README's animated loops; the README embeds them by absolute raw URLs so surfaces that ship the README without the repository (crates.io) render them.

### Changed

- codanna-toolset 0.18.0: the graph skill's disc renderer builds on vault-graph 1.8.0; detail-panel signature blocks are syntax-highlighted via vendored highlight.js themes (dark and light); disc relation rows carry the same-name qualifier shared with the x-ray skill; both skills share the detail-panel mechanics.
- The crates.io package additionally excludes `assets/` (demo media).

Indexes built at 0.14.0 or earlier under-report module-anchored call edges until one `codanna index --force` with this version. This is separate from v0.14.0's multi-root adoption note, which covered cross-root edges.

## [0.14.0] - 2026-08-25

Adds `codanna dump` for bulk graph export and fixes silent cross-root edge loss in multi-root workspaces. Index format and emission semantics are unchanged (v3); single-root indexes need no rebuild.

### Added

- `codanna dump` streams the whole index as JSON Lines in the envelope's streaming mode: a `begin` envelope, one `result` envelope per symbol and per relationship, and a terminal `summary` envelope with totals and index provenance (emission version, builder commit). Row ordering is unspecified. Design discussion in #119.
- `codanna dump` filters: `--symbols` / `--edges` select row types; `--relation <kind>` keeps one relationship kind (`calls`, `defines`, `uses`, `implements`, `extends`); `--kind <kind>` keeps one symbol kind. Unknown values are rejected before any line is written (exit `2`); a stale index refuses with exit `7`.
- Claude Code plugin marketplace served from the repository: `/plugin marketplace add bartolli/codanna` installs `codanna-toolset@codanna` (codebase graph and x-ray skills built on `codanna dump`).

### Fixed

- Multi-root workspaces (more than one `codanna add-dir` root) silently dropped cross-root call edges: resolution ran once per root against only that root's symbols, so edges such as `tests/` into `src/` survived only under one registration order and were lost on `codanna index --force`, on reversed `add-dir` order, and when a newly added directory was indexed by the startup sync or a running server. Resolution now runs once after every root has been walked, seeded from the persisted index, on every lane: `codanna index`, `codanna index --force`, startup config sync, watcher batch sync, and the MCP reindex tool. Reported with an eight-configuration repro by @mmeyer (#121).

### Changed

- The crates.io package excludes `agents/` and `.claude-plugin/` (Claude Code marketplace payloads; not part of the library or binary).

Multi-root indexes built by earlier versions under-report cross-root edges until one `codanna index --force` with this version.

## [0.13.3] - 2026-08-21

Index-maintenance patch release. Segment merges that Tantivy schedules on each commit now complete before the index writer is released; previously the writer closed first and cancelled them, so every commit left one more segment behind and a long-running `serve --watch` grew without bound in segments, open files, disk, and memory. Batch incremental indexing also closes a one-second change-detection gap. Index format, emission semantics, and settings are unchanged; no rebuild is required.

An index built by an earlier version compacts on its first commit after upgrading: one merge of the accumulated segments. On a long-served large index that single commit can take seconds, during which queries wait; no `codanna index --force` is needed.

### Fixed

- Committing a batch waits for the merges the commit scheduled, then reloads the reader over the merged segments. The segment count under repeated commits stays within the merge policy's level width instead of growing by one per commit; every index compacts, including full builds. Contributed by @aniravi24 (#120).
- Batch incremental indexing (`codanna index` over registered roots, watcher batch sync) detects a file rewritten within the same second as its indexed version. The modification-time fast path applies only to files whose modification time is older than the current second; per-file watcher events were unaffected.

### Changed

- `codanna --version` and `-V` append the build commit: `codanna 0.13.3 (e7dbb76)`, with a `-dirty` suffix when built from a modified tree. Binaries built without a `.git` directory (brew source builds, crates.io installs) print the bare version.
- Dependencies: clap 4.6.6, ignore 0.4.33, rmcp 3.1.4, tree-sitter 0.26.12, thiserror 2.0.20, rcgen 0.14.9, async-trait 0.1.92, testcontainers 0.28.0.

## [0.13.2] - 2026-08-04

Windows path-handling and resolution-correctness patch release. Module identity, stored-path emission, notification URIs, and rendered paths now use one path-component contract on every platform, closing the 0.13.1 known limitation "on Windows, path handling degrades symbol resolution": the Windows test suite runs the same ten targets as Linux and macOS with zero failures. Two resolver fixes restore relationships that earlier binaries never recorded. Index format, emission semantics, and settings are unchanged; no automatic rebuild.

The resolver fixes apply when files are indexed: an index built by an earlier binary under-reports the affected relationships until the referencing files are re-indexed. `codanna index --force` heals the whole index at once.

### Fixed

- Indexing a project from outside its directory resolves the same relationships as indexing from inside it. Module identity now comes from the parse; it was previously re-derived against the invoking directory, which silently unbound cross-file imports for out-of-tree runs.
- Relative imports between files with dots in their stems (bundled or generated artifacts such as `three.core.js`) resolve by file identity. These imports previously never bound: the dot was indistinguishable from a module separator in the text-based derivation.
- Module paths derive from path components on every platform. On Windows, the previous text-based derivation produced module identities that matched nothing, which starved import resolution.
- Relative file paths in tool results, CLI output, and resource-update notifications carry `/` separators on every platform; notification URIs byte-match subscription URIs on Windows.
- Absolute paths in CLI output, MCP diagnostics, logs, and error messages render without the Windows verbatim prefix (`\\?\C:\...` renders as `C:\...`). Stored index data is unchanged.
- `codanna index --force` validates its rebuild sources before clearing the index. A nonexistent path argument, or a configuration whose indexed paths no longer exist, refuses with exit 1 and leaves the index untouched; both cases previously cleared the index and rebuilt nothing.

### Known Limitations

- A symbol moved between two files that are both edited in one change set can lose its callers' relationships until those callers are next re-indexed; under-report only, heals on edit or `codanna index --force`.
- In large bundled-JavaScript codebases, a rename wave can drop a small number of relationships that a fresh re-index restores; under-report only.
- Windows testing covers in-tree indexing (the project indexed from its own directory); out-of-tree indexing on Windows is untested.

## [0.13.1+rcrsr.3] - 2026-08-05

### Breaking Changes

- **`Symbol.range.start_line`/`end_line` are now 1-indexed everywhere they were previously 0-indexed** — see the matching `### Fixed` entry below for the full surface list. If your integration added its own `+1` to compensate, remove it or every reported line will silently double-shift.
- **`read_symbol`'s `source` now includes leading indentation, and any text preceding the declaration on its first line, for every indented symbol in every language** — see the matching `### Fixed` entry below. A consumer that assumed `source` started exactly at the declaration keyword must re-check how it parses `source`.

### Changed

- **Upstream base v0.13.1:** advanced the fork's upstream base from v0.12.0 to v0.13.1 and migrated the MCP stack from rmcp 2.x to 3.1.0; the crate version is now `0.13.1+rcrsr.3` (base advanced from v0.12.0, and the monotonic `+rcrsr` counter incremented from `.2` to `.3` for the fork-private fixes in this release — the base bump alone would have kept it at `.2`). The fork's proxy mode, reindex tool, watcher catch-up, `ignore_patterns`, and MCP-tool additions (`find_symbols`, `read_symbol`, `get_file_outline`) were reconciled with upstream's v0.13 incremental-refactor and envelope rework through a merge rather than a linear rebase, so both feature sets survive intact. Emission semantics and on-disk index format are inherited from upstream unchanged relative to v0.12.0; no forced rebuild beyond the v0.12→v0.13 upstream jump. ([#71](https://github.com/rcrsr/rcrsr-codanna/pull/71))

### Fixed

- **`Symbol.range` lines are now 1-indexed on every JSON surface — read this if you compensated with your own `+1`:** `range.start_line`/`range.end_line` on a `Symbol` were emitted 0-indexed at the JSON boundary while every other line field (`call_line`, outline/candidate `line`, `read_symbol`'s human-readable `location`) was already 1-indexed — an inconsistency the project's own 0.10.0 changelog entry incorrectly advertised as resolved ("range objects 0-indexed, scalar line fields 1-indexed, one convention on every surface"). `range.start_line`/`end_line` are now 1-indexed to match. **Columns are unchanged** — `start_column`/`end_column` remain 0-indexed exactly as stored; only the two line fields shifted. This touches the flattened/embedded `range` object wherever a `Symbol` backs a JSON payload: `find_symbol` success payloads, `get_calls`/`find_callers` rows (the `range` embedded via the flattened `CallRelation`/`CallerRelation`) **and their ambiguous-candidate lists**, `analyze_impact`'s symbol listings **and its ambiguous-candidate list**, `read_symbol`'s ambiguous-candidate list, and the `symbol` embedded in every `semantic_search_docs` / `semantic_search_with_context` hit (including the nested `context.relationships` symbol lists) — `get_calls`, `find_callers`, `analyze_impact`, and `read_symbol` all route their ambiguous outcome through the same `ambiguous_envelope(entity, name, candidates: Vec<Symbol>)` helper, so the shift applies equally to every candidate's `range` there. (`find_symbol` appears in this list for its success payload only: it never treats multiple matches as ambiguous, so it has no candidate list.) The surface is not limited to MCP: the `codanna retrieve describe|callers|calls|implementations|search --json` family emits the same `SymbolContext` payloads on success and shifts identically, as does any MCP client reading these envelopes over `codanna mcp <tool> --json` — with the exception of `read_symbol` and `get_file_outline`, whose `codanna mcp <tool> --json` CLI shortcut hard-codes text output (`src/cli/commands/mcp.rs`) and never reaches the JSON render chain, so the shift there is only visible to a real MCP client, not that CLI invocation. **If your integration already added its own `+1` to `range.start_line`/`end_line` to work around the old behavior, remove it now — leaving it in place will silently double-shift every reported line.** `schema_version` deliberately stays `1.0.0`: the envelope's structure (field names, nesting, status vocabulary) is unchanged; only a value inside an existing field changed, which this project's versioning does not treat as a schema break. Storage is unaffected — ranges remain 0-indexed on disk; the shift is applied only at (de)serialization on `Symbol::range`. ([#61](https://github.com/rcrsr/rcrsr-codanna/issues/61), [#70](https://github.com/rcrsr/rcrsr-codanna/pull/70))
- **`read_symbol` no longer strips leading indentation, or text before an export modifier, from `source`:** `extract_span` previously started slicing a symbol's first source line at `range.start_column` (the column of the declaration keyword itself, e.g. `class`), which silently dropped both leading whitespace and any modifier keyword preceding the keyword on the same line — most visibly `export ` before `export class Foo`. The first line is now sliced from byte 0, the same convention already used for every interior and trailing line of a multi-line span. The visible effect is broader than the export case that surfaced it: **leading indentation now appears on the first line of `source` for every indented symbol, in every language** — a Python method's `source` now begins with its leading spaces/tabs instead of starting at `def`. This is an intentional, accepted trade-off (documented on `extract_span`): a declaration that does not start its own line (e.g. two class declarations on one line) now absorbs the preceding text of that line too, rather than reconstructing "the start of the statement" with a language-specific heuristic. `read_symbol`'s derived `signature` field is unaffected — it is computed independently from parser byte offsets, not from `extract_span`. ([#62](https://github.com/rcrsr/rcrsr-codanna/issues/62), [#70](https://github.com/rcrsr/rcrsr-codanna/pull/70))
- **`serve --proxy` revives a dead backing-server connection instead of failing every call until a manual restart:** a delegated MCP call (`tools/call`, `tools/list`, etc.) that observes a dead transport (`ServiceError::TransportClosed` or `TransportSend`) — the backing server crashed, was killed, or its process exited — now triggers exactly one reconnect attempt before the call is retried once against the fresh connection, reusing `discover_or_spawn` verbatim as the reconnect primitive so a revive re-decides against a fresh discovery record, handles a stale PID, and single-flights across processes exactly the way startup discovery already does. Limits, by design: **one retry only** — a second dead-transport failure after the revive is returned as an error rather than looped or backed off; **dead-transport only** — a slow-but-alive backing server (`ServiceError::Timeout`, or the proxy's own call timeout) never triggers a revive, since replacing a merely-slow connection would be wrong; **single-flight per proxy process, on failure too** — concurrent delegated calls that all observe the same dead generation share one reconnect dial instead of racing multiple spawns, gated by a generation counter over the connection slot; a dial that fails still advances the generation and caches the error for that round, so same-generation waiters get the shared error back instead of each re-dialing (previously only a successful dial was shared, so N waiters against a slow-failing `auto_spawn` paid N full spawn-and-health-check timeouts back to back). If the workspace's discovery record has `auto_spawn = false` and no server is running, the revive does not fall back to spawning one: it returns an actionable error naming the workspace root and the underlying discovery failure, rather than reviving. ([#63](https://github.com/rcrsr/rcrsr-codanna/issues/63), [#70](https://github.com/rcrsr/rcrsr-codanna/pull/70))
- **`serve --proxy` discovery verifies a backing `--http` server's identity via a per-launch token, not just a live PID:** `.codanna/serve.json` previously trusted any record whose PID was alive and whose cmdline looked like `codanna serve`, which a same-user local process could satisfy by racing a plausible-looking record into place ahead of the real server. Each `--http` backing server now writes a fresh random token into the record and echoes it back from `/health`; discovery re-verifies that token on every read — the fast path and the spawn-wait loop alike, so it also applies on every `serve --proxy` revive, not just at proxy startup. A record whose token doesn't match, or that has none at all (written by an older codanna binary, pre-token), is rejected exactly like "no live server": discovery falls through to spawning a fresh one on a new port. `--https` records are deliberately not probed this way — their identity already rests on the pinned certificate checked at the real connection site, and probing them here would fall through to spawning `--http`, silently downgrading a rejected TLS connection to plaintext instead of surfacing the cert mismatch. One consequence worth knowing: a backing server started by an older, pre-token binary is no longer discovered — the proxy ignores it and spawns its own on a new port, at the cost of one extra resident process until the stale one is stopped or idles out. ([#63](https://github.com/rcrsr/rcrsr-codanna/issues/63), [#70](https://github.com/rcrsr/rcrsr-codanna/pull/70))

## [0.13.1] - 2026-08-02

Incremental-refactor and watcher-notification patch release. Renames, renames combined with edits, and deletions now converge the incremental index to the same relationship set as a fresh index: files that reference a moved or deleted target are re-analyzed in the same run, so each relationship follows the current source evidence. Applies across batch indexing, `serve --watch`, and `mcp <TOOL> --watch`. Resource subscribers receive list-change notifications when watched files are created and one list-change notification when they are deleted. Index format, emission semantics, and settings are unchanged; no automatic rebuild.

If an earlier version processed a rename or deletion, relationships already lost from that index restore on the next edit of the referencing files, or all at once with `codanna index --force`.

### Fixed

- Byte-identical file and directory renames preserve inbound relationships; incremental discovery pairs deleted and new paths by content hash when the pairing is unique in both directions.
- Files referencing a renamed, edited-and-renamed, or deleted target are re-analyzed in the same incremental run. A relationship survives only where the referencing file's imports and calls still support it: a rename plus content edit recovers the relationships its callers' evidence supports, and a stale import that still names the old path no longer retains its relationship.
- `serve --watch` settles removal waves through the shared incremental lane. Directory events route by disk truth, so a directory rename reported as modify events with no per-file events still converges; genuine directory deletion still removes the subtree.
- Watched file creation emits `notifications/resources/list_changed`; modification of a known file remains a URI-filtered `notifications/resources/updated`. Deleting a watched file emits one list-change notification, including when the file was created during the same watch session.
- `serve --watch` no longer livelocks on Linux. inotify reports an open event for every directory read, including the watcher's own catch-up walks, so each walk triggered the next; the storm also starved the debounced-change drain, silencing reindexing and notifications. Access-class events are now ignored (they observe state, never change it), and the drain runs on a fixed cadence that sustained event streams cannot defer. The test suite now runs on Linux ahead of every release.

### Known Limitations

- A symbol moved between two files that are both edited in one change set can lose its callers' relationships until those callers are next re-indexed; under-report only, heals on edit or `codanna index --force`.
- Re-indexing after a rename or deletion re-analyzes every file that referenced the target; incremental latency scales with the number of referencing files.
- On Windows, path handling degrades symbol resolution: some relationships that resolve on Linux and macOS are under-reported. Windows now runs in the test pipeline as a non-blocking witness; fixes are tracked for a later release.
- A delete followed by recreation inside one debounce-and-refresh window can omit the recreation's second list-change notification.

## [0.13.0] - 2026-08-01

MCP 2026-07-28 migration release. All transports serve the new generation — the spec revision that removes protocol-level sessions and the `initialize` handshake — alongside the legacy generation through its deprecation window: dispatch is per-session on stdio, per-request on HTTP/HTTPS. Index format, emission semantics, and settings are unchanged; no rebuild.

### Added

- MCP 2026-07-28 stateless generation on stdio, HTTP, and HTTPS (rmcp 3.1.0): `server/discover` answered as the required RPC and stdio back-compat probe; HTTP requests with 2026-07-28 `_meta` are served per-request without minting a session (`MCP-Protocol-Version` header required; `Mcp-Name` header required on name-bearing methods); tool results carry `resultType: "complete"` on the stateless wire and omit it for legacy peers per spec.
- `subscriptions/listen`: stateless clients opt in to resource-change notifications with per-category and per-URI filters; notifications are tagged with the subscription id. Sessions without opt-in receive nothing unsolicited.
- Tool and prompt list results carry the cache contract: `ttlMs` 3600000, `cacheScope` "private" (the stale server serves `ttlMs` 0).
- Protocol conformance matrix instrument for contributors: `contributing/scripts/mcp-conformance-matrix.sh` runs the release binary across {stdio, http} x {legacy, stateless} x {fresh, stale index} plus TLS and probe-death cells in scratch workspaces.

### Changed

- `codanna mcp-test` connects Discover-only (2026-07-28). Against a server that dies on the probe — every shipped release up to 0.12.0 — it fails with a diagnostic naming the probe death instead of a raw connection error; the legacy `initialize` fallback is removed because no shipped server survives the probe to trigger it.

### Fixed

- Stdio serve no longer dies on a pre-handshake `server/discover` probe: the probe is answered with a full discover result on both the live and the stale-index server. Previously any 2026-07-28 client's first contact killed the process before serving anyone. Reported with a working fix by Vinicios Lugli (#117); both fixes carry co-author credit.
- A fresh, never-indexed workspace serves all tools on every `serve` start: the emission gate reads only real indexes (`index.meta` present). Previously the skeleton directory that serve itself created on first start was refused as stale on the second start — zero tools, permanently, for any directory resolving to a shared unindexed `.codanna`.
- Multiple serve processes watching one workspace: the losing watcher of the Tantivy writer logs the hot-reload convergence path at info instead of an error per edit burst, and semantic search saves stage in per-save directories — concurrent savers (a second serve, `codanna index` under a live serve) could previously destroy each other's in-flight save or promote a partially written vector file.

### Removed

- The `notifications/codanna/*` custom wire notifications (file-reindexed, file-created, file-deleted, index-reloaded). No wire consumer existed; standard MCP notifications carry the watch lane on both protocol generations.

## [0.12.0+rcrsr.2] - 2026-07-30

### Added

- **Watcher startup catch-up (opt-in):** a new `[file_watch]` key, `startup_catch_up` (default `false`), arms exactly one catch-up reindex the moment the unified watcher's event loop starts, so file changes made while the watcher was not running (a restart, a machine sleep, a deploy) are re-converged automatically instead of requiring a manual reindex. This is a distinct, independent trigger from `refresh_on_overflow` — the two keys each gate their own condition ("watcher just started" vs. "backend reported watch-queue overflow") against the same underlying catch-up machinery (debounce window, cooldown, bounded retries); enabling one does not require or imply the other, and neither depends on whether `--watch` was passed on the command line. It is opt-in and defaults to `false` because arming it means a full clear-and-rebuild of the index on every process start, not just on detected staleness — on a large index, MCP query results can be degraded or empty while it runs. In proxy mode this cost recurs on every auto-respawn of the backing server (`discover_or_spawn`, `src/serve_discovery.rs`), so a short `idle_shutdown_minutes` on a large workspace can turn into respawn-triggers-rebuild churn; leave `startup_catch_up` off unless you specifically need it. Nothing changes for existing users on upgrade. ([#59](https://github.com/rcrsr/rcrsr-codanna/pull/59))

### Fixed

- **Watcher contention WARN backoff:** a sustained streak of catch-up-vs-`reindex(force: true)` contention rejections no longer re-logs the same `WARN` on every rejection past the threshold — a flat once-per-5s cadence that emitted roughly 17,000 lines a day during a multi-hour wedge. Re-emission is now rate-limited on a widening interval (10 minutes, then 20, then 40, then capped at hourly), mirroring the existing wedged-reindex watchdog cadence, so a long-wedged gate holder stays visible without flooding a log aggregator and without ever going silent. ([#59](https://github.com/rcrsr/rcrsr-codanna/pull/59))
- **`reindex(force: true)` no longer empties the index when there is nothing to rebuild from:** previously, calling the MCP `reindex` tool with `force: true` and no explicit `paths` would clear the index and then report success even when `indexing.indexed_paths` had nothing to rebuild from — either because the list had no entries, or because every registered path had since been renamed, deleted, or replaced by a broken symlink (`add_indexed_path`/`remove_indexed_path` never prune the list against disk, so a vanished directory stays registered forever). It now refuses the clear unless at least one registered path still exists on disk as a directory and, if none does, returns a typed `IndexError::ReindexHasNothingToRebuild` error and leaves the existing index untouched. ([#59](https://github.com/rcrsr/rcrsr-codanna/pull/59))

## [0.12.0+rcrsr.1] - 2026-07-29

### Added

- **serve proxy mode:** stdio<->HTTP delegation discovering or spawning workspace MCP servers for multi-client sharing with HTTPS endpoint pinning. ([#1](https://github.com/rcrsr/rcrsr-codanna/pull/1))
- **MCP reindex tool:** server-driven in-place force-reindex exposed as a first-class tool in list_tools across all serve modes. ([#3](https://github.com/rcrsr/rcrsr-codanna/pull/3))
- **Watcher overflow catch-up:** Detects OS watch-queue overflow during bulk git operations and debounces reindex until changes settle. ([#4](https://github.com/rcrsr/rcrsr-codanna/pull/4))
- **MCP agent-workflow tooling:** Structured JSON envelopes, batch lookups, scoped reads, canonical name parameters, and find_callers role classification. ([#19](https://github.com/rcrsr/rcrsr-codanna/pull/19))
- **Release 1 batch:** Document-collection indexing, proxy hot-reload notifications with idle shutdown, and parallel-safe search_documents. ([#20](https://github.com/rcrsr/rcrsr-codanna/pull/20))
- **Document-collection filtering:** Per-collection visibility defaults, negatable patterns, multi-select/exclude filters, and clarified tool descriptions. ([#37](https://github.com/rcrsr/rcrsr-codanna/pull/37))
- **Path-based PR labeling:** workflow maps changed files to existing `area:*` labels via `.github/labeler.yml` for automated PR triage; the labeler action is pinned to a commit SHA rather than the mutable `v5` tag because the job runs under `pull_request_target` on every fork PR with a live `pull-requests: write` token and no first-time-contributor approval gate, so a repointed tag would execute against every open and future fork PR unattended. ([#48](https://github.com/rcrsr/rcrsr-codanna/pull/48))

### Fixed

- **Indexing path resolution:** three read paths opened workspace-relative paths as-is, resolving them against the process CWD instead of `workspace_root` — the batch READ stage (fed relative paths by `DiscoverStage`, which normalizes them to compare against the index's stored rows), single-file re-index (fed relative paths by the watch handler), and `DiscoverStage::is_modified` (calling `get_file_mtime` and `fs::read_to_string` directly on the workspace-relative path). The third path's failure mode was the most severe: with `workspace_root` set and CWD elsewhere, the mtime fast path never matched and the fallthrough read errored; that error propagated out of `run_incremental()`, failing the *entire* incremental reindex, not one file. It only appeared on the second and later incremental runs (first pass indexes into a fresh index, so the modified-file branch never executes). All three now resolve against `workspace_root` first. The CLI and server were unaffected in practice because they run from the workspace root; an in-process embedder with a different CWD indexed nothing and got no error — `index_directory` returned `Ok` with `files_indexed` counted and `symbols_found` zero — and `serve --watch` failed every re-index with `No such file or directory`. ([#48](https://github.com/rcrsr/rcrsr-codanna/pull/48))
- **Wedged-reindex visibility:** A full reindex whose walk exceeds ten minutes now logs an `ERROR` naming the elapsed time, the fact that further reindex requests are being rejected with `REINDEX_IN_PROGRESS` meanwhile, and that a restart is the only recovery; it re-logs on a widening interval while stuck — 10 minutes, then 20, then 40, then hourly thereafter, indefinitely. This covers the case the existing catch-up `WARN` misses — a wedged reindex with no watcher running, which was previously silent at every log level. Observability only: the walk is not cancelled and the serialization gate is not released, since the walk runs on an uninterruptible blocking thread and releasing the gate mid-write would re-open the race it guards. ([#46](https://github.com/rcrsr/rcrsr-codanna/pull/46))
- **Ignore/exclusion config:** ignore patterns and follow_links now take effect; malformed patterns error instead of silently failing. ([#36](https://github.com/rcrsr/rcrsr-codanna/pull/36))
- **Vector read-path concurrency:** Concurrent document searches no longer serialize on exclusive locks; blocking work runs off the async runtime. ([#32](https://github.com/rcrsr/rcrsr-codanna/pull/32))
- **Index lock retry:** Tantivy writer acquisition for the code-symbol index now retries with backoff on on-disk directory-lock contention (`LockBusy` and related transient IO errors), covering `clear()` and `remove_file_documents()` in addition to the batch path. ([#41](https://github.com/rcrsr/rcrsr-codanna/pull/41), [#43](https://github.com/rcrsr/rcrsr-codanna/pull/43))
- **Reindex serialization:** Concurrent full reindex runs (an MCP `reindex(force: true)` racing the watcher's overflow catch-up) are now serialized instead of racing; the loser is rejected immediately with a typed, retryable `REINDEX_IN_PROGRESS` error rather than tripping `clear()`'s `BatchInProgress` reject. The watcher's catch-up path no longer burns its bounded retry budget on such a rejection. Hot-reload's wholesale facade swap now carries the reindex-serialization gate across into the replacement facade, so an in-flight reindex permit isn't silently dropped mid-run; a sustained streak of catch-up contention rejections now escalates to a `WARN` log after about a minute, flagging a possibly wedged reindex. ([#45](https://github.com/rcrsr/rcrsr-codanna/pull/45))
- **--fields serialization hardening:** `--fields` projection no longer aborts the process on envelope serialization failure; both emission sites (`render_envelope_json` in the MCP CLI command and `emit_envelope_json` in retrieve) now return an `INTERNAL_ERROR` envelope with a non-zero exit instead of panicking, matching the unknown-field error path. Not reachable with today's payload types — the guard was load-bearing only by accident. ([#48](https://github.com/rcrsr/rcrsr-codanna/pull/48))
- **Watcher responsiveness on directory creation:** handling a created directory walked the same subtree twice (once for directories, once for files), synchronously and inline on the async runtime worker while holding the index read lock, with no debounce; it is now a single combined walk that runs off the runtime on a blocking thread, with the read lock released first. That walk is not scoped to the created subtree — it covers the whole owning indexed root, deliberately, to anchor the ignore chain there — so created-directory paths are now debounced and coalesced by owning root as well: a burst costs one walk per root per settled batch instead of one per created directory, regardless of nesting or sibling spread. Deferring the walk past the burst also means the snapshot sees more of the newly-materialized tree, and a catch-up reindex can no longer fire while directory discovery is still queued. A `git checkout`, `npm install`, or archive extraction under a watched root no longer stalls the watcher. Discovery results are unchanged; only the walk count and where it runs changed. ([#48](https://github.com/rcrsr/rcrsr-codanna/pull/48), [#51](https://github.com/rcrsr/rcrsr-codanna/pull/51))
- **get_index_info plural formatting:** symbol-kind names in user-visible output no longer receive a naive plural `s`, which produced strings like "Classs". ([#48](https://github.com/rcrsr/rcrsr-codanna/pull/48))
- **Rust #[cfg(test)] caller classification:** Callers in #[cfg(test)] modules are now correctly classified as test code; existing indexes are corrected at query time without reindex. ([#52](https://github.com/rcrsr/rcrsr-codanna/pull/52))
- **Fork install path:** the release pipeline named its assets from the raw `Cargo.toml` version, so the fork's `+rcrsr.N` build metadata landed in the filename — a character GitHub rewrites on upload, leaving every archive under a name neither the installer nor `cargo binstall --git` would ever request. Asset filenames and the archive's inner directory now carry a sanitized version (`+` → `-`), while the git tag and `codanna --version` keep the `+` unchanged. The four binstall `pkg-url`/`bin-dir` overrides carry the sanitized version as a literal, since binstall's templating has no transform syntax to derive it; `tests/binstall_metadata_tests.rs` guards those literals against drift. Manifest platform extraction switched from a `-`-separator regex to an exact prefix strip, which the sanitized version would otherwise have broken silently. The installer scripts, inherited from upstream verbatim, resolved releases from `bartolli/codanna` and now point at this fork; `install.sh` additionally prefers the native arm64 build when run from a Rosetta-translated shell. A tag push is now gated on the full test suite instead of running it twice in parallel with neither run gating, `workflow_dispatch` exercises the pipeline as a dry run, and release notes come from the matching `CHANGELOG.md` section rather than an auto-generated commit shortlog. ([#56](https://github.com/rcrsr/rcrsr-codanna/pull/56))

### Changed

- **Upstream base v0.12.0:** rebased from v0.9.23 through v0.10.0, v0.10.1, and v0.11.1 to v0.12.0 (see the version sections below for upstream's changes). Breaking on upgrade: emission semantics move from 1 to 3, so every existing index is refused — exit 7 in a terminal, or the degraded zero-tool handshake over stdio — and one `codanna index` per workspace heals it. Relationship counts drop on rebuild because upstream's fail-closed resolution no longer emits unevidenced edges; re-baseline caller and impact assertions against a fresh index rather than reading the drop as a regression. ([#48](https://github.com/rcrsr/rcrsr-codanna/pull/48))
- **Fork build counter monotonic:** version suffix `+rcrsr.N` is now monotonic across the fork's lifetime and never resets on upstream rebases. ([#48](https://github.com/rcrsr/rcrsr-codanna/pull/48))

## [0.12.0] - 2026-07-26

Pick-discipline and lane-parity release. Every bare-name resolution pick is evidence-gated: import bindings resolve exact-first then exactly-one at every surface, member picks require containment or kind evidence, and candidate order never decides an edge — insertion-order dependence is gone. Incremental re-indexing keeps the edges pointing into a changed file: cleanup captures inbound edges and rebinds them to the replacement symbols by containing type, then peer ordinal, then line, so re-indexing a file no longer sheds its callers' edges (previously up to 8.8% of a corpus call graph after two file touches). `serve --watch` indexes newly created files and directories.

### Breaking Changes

- Emission-semantics version 3 (was 1): indexes built by earlier binaries refuse before any tool runs — read commands exit `7` with the heal command; `codanna index` rebuilds from scratch automatically with a message. One rebuild per workspace crosses the gap.
- `indexing.ignore_patterns` setting removed. No code path ever consumed it; exclusion is `.gitignore` + `.codannaignore` (gitignore syntax, per-directory chains), honored identically by batch indexing and the watcher. Settings files still carrying the key load clean.
- `module_path` round-trips absent-vs-empty faithfully: a symbol without module identity persists the field absent instead of `""`. JSON consumers treating the empty string as the no-module sentinel must read absence; Java rows are the main visible surface.
- Resolved-relationship counts drop where the new gates refuse unevidenced picks: ktor 22132 -> 20451 composed (-7.6%), MediatR 267 -> 139 (-48%), three.js -892 in the import-binding class. Stratified source reads of the dropped masses: the three.js src-side sample is 20/20 wrong cross-bundle picks; the ktor sample is 4/20 wrong (stdlib and cross-module captures) and 16/20 correct-by-luck single-candidate picks the resolver could not evidence. Dropped recall returns through evidence supply (receiver inference), not through restored guessing.

### Added

- Self-form and bare calls in a class body resolve to inherited members, and self-form calls resolve to cross-file members of the same type (split definitions), extending the class-membership evidence channel.
- `builder_commit` in `index.meta` and `get_index_info --json`: the commit the building binary was compiled from, suffixed `-dirty` when built from a modified tree. Descriptive only; absent for tarball builds and indexes written before the stamp existed.

### Fixed

- Incremental re-index preserves cross-file edges into the changed files across all three entry points (`codanna index`, `serve --watch`, `mcp <tool> --watch`), including under range-shifting edits. Indexes built by earlier versions heal the accumulated loss at the forced rebuild. File renames are outside this guarantee: a renamed file's inbound edges still drop until a force re-index.
- `serve --watch` indexes created files and directories: registered roots are watched directly, a directory created under one extends the watch set to its traversable subtree with catch-up, and eligibility is decided by the batch walker itself, so `.gitignore`/`.codannaignore` bind identically on both lanes. Previously a file created during a watch session stayed out of the index until a manual re-index.
- Recorded workspace paths load canonicalized: a symlink component in a hand-edited or copied `settings.toml` no longer disables the workspace-root module-path tier or forks single-file re-index identity from the batch lane.
- PHP enum declarations are containers with class evidence and enum cases are `Constant` members; calls resolve through enum receivers.
- `self` in Python nested defs binds to the lexical enclosing method's class, recovering calls the 0.11.1 veto refused.
- Defines cards count members of every kind, not methods only.
- `codanna index` on an already-registered path reports registration state instead of a claim about index contents.

## [0.11.1] - 2026-07-24

### Fixed

- `this.name()` inside an arrow function resolves to the enclosing method's class member instead of a same-named local or the arrow's own symbol. A self-alias receiver (`this`, `self`, `$this`) on a caller carrying no class-member evidence no longer falls through to scope lookup in JavaScript, TypeScript, Python, PHP, Kotlin, and Java; JavaScript and TypeScript recover the call site through its innermost non-arrow enclosing callable, and a site with no such evidence produces no edge. Resolved-relationship counts move down where the resolver refuses picks it cannot prove: three.js 33695 -> 33491, laravel -6, ktor -2, pydantic -9. Python nested functions and PHP closures capturing `self`/`$this` fall into the refused class — their calls are dropped rather than resolved by scope proximity. Existing indexes converge through incremental re-index; `codanna index --force` adopts the change across every file at once.

## [0.11.0] - 2026-07-24

### Added

- `function_wrappers` parser option for TypeScript (`[languages.typescript.parser_options]`): functions declared through named wrapper calls are extracted with their inner call edges. A declared name matches the call's full dotted text (`Effect.gen` matches `Effect.gen(...)` only) or its final property name (`memo` matches both `memo(...)` and `React.memo(...)`); curried forms (`wrap("name")(fn)`) descend. Emission is unchanged when the option is absent. Closes #115; dotted-text matching adopted from PR #116. The generated `codanna init` settings carry a commented example.

### Changed

- `--fields` projects dotted paths (`symbols.name,symbols.range.start_line`) with output nesting preserved. An unknown first segment rejects with an `INVALID_QUERY` envelope listing the available fields (exit `2`); unknown names previously dropped silently, returning output that looked complete. Scripts passing misspelled field names now fail the call.

### Fixed

- A language whose parser cannot construct (for example a malformed `parser_options` value) fails the indexing run with an error naming the language and cause, on every entry path: `codanna index` exits `2` before touching the index, watch-triggered re-index and MCP force-reindex surface the error on stderr. Previously the run reported success while every file of the language was silently skipped.
- A failed re-index leaves the file's existing rows in place. Single-file re-index parses the new content before removing old rows; directory re-index validates parser construction for the change-set's languages before cleanup. Previously a parser-construction failure durably removed the changed files' rows until the next successful index run.
- `codanna index` after deleting `.codanna/index` runs a single indexing pass in the command phase. Previously the pre-command config sync re-indexed every configured root against the freshly created empty index and the command phase then reported "Index up to date".

## [0.10.1] - 2026-07-23

### Fixed

- `codanna serve` (stdio) on a gate-refused index completes the MCP handshake instead of exiting before it: the `instructions` field carries the heal command and the semantic re-embed cost note, `tools/list` is empty, and the process exits `7` when the session ends. MCP clients that spawn the server and discard stderr previously showed only a generic connection failure with no heal instruction. HTTP/HTTPS serve and all read commands keep the immediate exit-`7` refusal.

## [0.10.0] - 2026-07-23

Evidence-gated resolution release. Resolved-relationship counts move in both directions and both movements are fixes: recall rises where new evidence channels resolve calls that previously returned nothing (pydantic +3904, codanna self-index +937, gin +616), and counts drop where the resolver now refuses picks it cannot prove (ktor -46%, nlohmann -12%), with witnessed pick-corrections as the precision counterpart. Every call edge now carries its exact call site. An emission-semantics gate makes binary upgrades safe: an index built by a different-semantics binary can no longer be silently mixed with new rows.

### Breaking Changes

- `codanna mcp` process exit codes use the envelope vocabulary: not-found exits `1` (was `3`), blocking errors exit `2`. Automation keying on exit `3` must update.
- Unknown `key:value` arguments reject on every surface — positional, `--args`, and serve-mode `tools/call` (serve rejects via `isError: true`; tool schemas advertise `additionalProperties: false`). Misspelled argument keys previously ignored now fail the call.
- JS/TS/Go `call_line` values shift -1 to true 1-indexed source lines (a stored-range pre-increment double-counted with the JSON boundary's own shift), and every plain-call edge gains `call_line`/`call_column`. Consumers caching old call-site values must re-read.
- Out-of-tree indexes emit `file_path` relative to the file's indexed root, matching in-tree shape and the schema's documented contract. Consumers of absolute out-of-tree paths must resolve against their indexed root. Existing indexes serve the corrected shape without a rebuild.
- Emission-semantics gate: an index built by a binary with different output semantics is refused before any tool runs — read commands exit `7` with the heal command; `codanna index` rebuilds from scratch automatically with a message. Existing indexes heal on first `codanna index` after upgrade; no manual `rm -rf` required.
- Resolved-relationship counts change across the board (see lead paragraph); cached counts will not match.

### Added

- Call-site metadata on every `Calls` edge: `call_line` (1-indexed editor coordinate) and `call_column` (0-indexed machine coordinate) on `get_calls`/`find_callers` JSON rows; text output names the callee definition and the call site separately. Exactness is fixture-locked for Rust, Python, JS, TS, and Go across call forms.
- Emission-semantics version stamp in `index.meta` with a load-time gate (see Breaking Changes). The stamp is ignored by older binaries; downgrades parse cleanly.
- Variable-binding receiver inference: constructor-shaped assignments feed an in-memory binding channel, resolving typed-receiver method calls (largest single recall source; bindings are never persisted).
- Self-form member resolution through the caller's own class-membership evidence, with `super()` parent-chain resolution and identity-anchored inheritance walks; instance calls with multiple surviving candidates fail closed instead of guessing.
- Kotlin module paths are package-true and package-grained in both provider and fallback modes; the import matcher compares packages.
- Go methods carry class-membership scope from their receiver, feeding self-form and receiver resolution (previously Go methods were scope-blind).
- Rust `Defines` edges rescue out-of-line impl members by site identity: a same-file candidate at the edge's exact definition line resolves outright, disambiguating same-name members that share one definer (a field and its accessor).
- Receiver-type identity anchoring: when a receiver's type name denotes a specific class in the caller's file, copy selection uses that identity instead of failing closed on name ties in multi-copy corpora.
- `parser_census` example binary: per-language audit of parser evidence emission (caller identity, receivers, static flags, scope, Defines/Extends, binding emission) — companion to `dump_edges`.
- `search_symbols` rows carry 1-indexed `line` and `language_id`.
- `find_symbol symbol_id:<id>` resolves identically on CLI JSON, one-shot MCP, and serve.
- `get_index_info` reports the full `symbol_kinds` map (unsampled; values partition `symbol_count`) and a `semantic_search` status object; relationship queries return complete edge sets (hub answers are no longer capped).
- Java methods and constructors emit `Method` kind (was `Function`); Swift protocol conformance emits `Implements` (was `Extends`).

### Changed

- Resolution is evidence-gated at three layers: per-language scope serves only file-local and internal-import identities; the post-scope ladder resolves only an exactly-one same-module survivor that is not a class member; a file-scoped-private veto applies where the language vouches for it. Fallback guessing paths are removed.
- `rmcp` 2.1 -> 2.2; `tree-sitter` 0.26.11; `tree-sitter-clojure-orchard` 0.2.8 (parser emission verified unchanged across all 15 languages); `tokio` 1.53; patch bumps across `serde`, `serde_json`, `clap`, `regex`, `thiserror`, `toml`, `rustls`, `tokio-util`, `async-trait`, `glob`, `sysinfo`, `bitflags`, `anyhow`, `crossbeam-channel`, `ignore`. `fastembed` stays pinned at 5.6.0 (ONNX Runtime glibc floor) and `reqwest` at 0.12.

### Fixed

- Windows: forced re-indexing of a large repository no longer fails to save semantic vectors. Contributed by Fan Chen (#112).
- Path-form variants (`codanna index src`, `./src`, absolute) canonicalize to one identity before indexing — the same directory indexed under two spellings no longer double-indexes.
- JS/TS: inline default-export declarations (`export default function Foo() {}`, `export default class Foo {}`) extract as Public symbols; previously only the split `function Foo(){}; export default Foo;` form indexed. Anonymous default exports still produce no symbol.
- C, Lua, and PHP method calls attribute to their real enclosing caller instead of an empty caller identity.
- Qualified static calls (`Type::method`) no longer emit a duplicate bare-name edge — the twin absorbs into one metadata-carrying edge per call site.
- GDScript/Kotlin import scope serves only internal identities; external-import names no longer leak into resolution.
- Call edges in minified or vendored single-line files attribute to the true enclosing caller.
- `codanna mcp` coordinates are self-consistent across text and JSON: range objects 0-indexed, scalar line fields 1-indexed, one convention on every surface.
- Serve-mode and CLI text output are byte-identical for the non-semantic tool set on both stdio and HTTP transports.

## [0.9.23] - 2026-07-03

Resolver precision release. Resolved-relationship counts drop across the board, and the drop is the fix: method-call edges that resolve now target the call site's actual receiver, method calls whose receiver type cannot be named return nothing instead of a guess, and resolution output is deterministic run to run. On the recall side, Python imports resolve across package boundaries and re-exports, and `super()` calls resolve to the parent's method instead of the caller's own override.

### Breaking Changes

- Resolved-relationship counts drop across indexed codebases. The resolver previously picked the first same-name candidate for method calls with unknown receiver types; those calls now return unresolved. Import, inheritance, and function-call edges keep their semantics. Cached counts will not match.
- Full rebuild required (`rm -rf .codanna && codanna init && codanna index <root>`, or `--force`). Mandatory for watcher-served indexes: through 0.9.22 the watcher's single-file path never persisted id counters, so each watch-triggered reindex could mint duplicate `symbol_id`s. Rebuilding with 0.9.23 corrects existing duplicate ids; the atomic counter commit prevents recurrence. Also rebuild-not-migrate: `scope_context` values written by older versions read as no-scope-info, and Python imports and method names index differently (see Added).
- CLI `--json`: ambiguous symbol names return an `INVALID_QUERY` envelope with the candidate list and exit 2, replacing aggregation across same-named symbols; backend query failures return `INDEX_ERROR` and exit 2 instead of an empty result.
- `LanguageBehavior::resolve_method_call` removed (no remaining call path). External implementors drop their overrides.
- `indexing.project_root` config field removed; it was never read.

### Added

- Python package-level import graph: relative imports normalize to absolute form at parse time; re-exports (explicit, aliased, `import *`) resolve through `__init__` to the definition site; class inheritance emits `Extends` edges (previously mis-emitted as `Implements`); methods index under bare names, with `Class.method` dotted lookup now a query-layer feature across all languages.
- `super()` calls resolve to the parent class's directly-declared member: single hop through the `Extends` edge in base-list order; no parent declaring the member yields no edge rather than a guess.
- `dump_edges` example binary: full edge dumps for run-to-run diffing; `--dups` lists every `symbol_id` with more than one indexed doc.
- Deletion-only indexing runs report `Removed N deleted file(s), M symbol(s) from index`; `Index up to date` now means no changes in either direction.

### Changed

- Symbol cards request one context set on every surface (implementations, definitions, callers, extends, uses): CLI `find_symbol --json`, `semantic_search_with_context`, MCP `find_symbol`, `retrieve_symbol`, `retrieve_search`. `extends`/`extended_by`/`uses` previously rendered null on the CLI and retrieve paths.
- Resolution is order-independent: candidate lists sort by identity (file path, line, id), not session insertion order; repeated runs over the same tree produce identical edge sets.
- One resolution policy for MCP text and CLI JSON: symbol lookup (refuse-and-list on ambiguity), the `SymbolKind` vocabulary, and receiver formatting are a shared service (`src/mcp/service.rs`).
- Module decomposition: `src/indexing/pipeline/` split by responsibility with `run_phase1` as the single Phase 1 orchestrator; `tantivy.rs` split into schema/codec/writer/query; `config.rs` and `mcp/mod.rs` split likewise.
- Hot paths move and borrow instead of cloning; `CompactString` backs its alias with `Arc<str>`.
- `rmcp` 1.7 -> 2.1: model types align with the MCP 2025-11-25 spec revision; tool results carry spec `ContentBlock` values (wire format for text content unchanged; MCP text and CLI outputs byte-identical). Logging notifications keep emitting for client compatibility; the spec deprecates them under SEP-2577.
- `tower-http` 0.6 -> 0.7; patch/minor bumps across `anyhow`, `bitflags`, `chrono`, `console`, `ignore`, `indicatif`, `memmap2`, `rand`, `regex`, `rustls`, `sysinfo`, `tree-sitter`, `tree-sitter-swift`.

### Fixed

- Method calls on receivers whose type is neither inferred nor indexed fail closed instead of resolving by insertion order.
- Call sites attribute to the enclosing same-name symbol, so a test stub no longer absorbs the real function's callers.
- Import-path matching respects segment boundaries (`crate::widgets` no longer matches `crate::widget`); same-module checks bound their prefix match to the caller language's separator, closing private-symbol leaks across string-prefix sibling modules.
- Batch-incremental indexing resolves against the persisted index; edges through an unchanged re-export survive consumer-only changes.
- Module paths resolve for out-of-tree indexed roots; TS/JS resolver-provider config lookup keys on absolute file path.
- Id counters commit atomically with their docs on rolling commits, final commits, and the watcher single-file path.
- `find_symbol` and `analyze_impact` headers render from the name-matched doc, keeping each row self-consistent even against an index carrying duplicate ids.
- `scope_context` persists as JSON via serde, replacing a Debug-string scrape that silently decoded most parent kinds to none.
- Embedding pool acquire is bounded (60s, then a `PoolExhausted` error) instead of blocking forever; checked-out instances release on drop, panic-safe; the embed fan-out runs on a dedicated rayon pool.
- Semantic saves stage to a temp path and rename into place; vector storage drops its mmap before writing the backing file; Tantivy rolls back on cleanup errors instead of half-committing.
- `codanna serve` lock acquisition race closed; the lock releases before `process::exit`.
- Panicked read workers and failed symbol writes surface as indexing errors instead of being swallowed.
- Profile rollback failures propagate instead of being discarded.
- Config guidance templates and variables serialize in insertion order.

### Removed

- Dead code with no callers: `SymbolStore`, `IndexTransaction`, `ResolutionMemo`, unused vector wiring.

## [0.9.22] - 2026-05-19

Method-call resolution accuracy: static calls disambiguate by receiver type, instance calls infer the receiver from caller-parameter types, and inheritance-aware resolution lands for PHP.

### Breaking Changes

- Method-call resolution is stricter. Calls that previously resolved to a wrong-class same-name method now return unresolved. Downstream consumers of `find_callers`, `analyze_impact`, and `get_calls` will see fewer (but more accurate) edges; cached resolution counts will not match.
- Re-index recommended. The new Tantivy fields `relation_receiver` and `relation_static_call` drive receiver disambiguation; existing indexes load with defaults (`receiver=none`, `static=false`) and skip the new filtering until re-indexed. The on-disk format itself is additive — no migration step required.

### Added

- Static method calls disambiguate by receiver type. `Foo::bar()` (Rust), `Foo.bar()` (Python/TS/Java/Go), and equivalents now resolve to the candidate whose containing type matches the receiver. No-match returns unresolved instead of silently selecting an unrelated same-name method.
- Instance method calls resolve via caller-parameter type inference for Rust, Python, TypeScript, Go, Java. In `fn f(x: Foo) { x.bar() }`, `bar` resolves against `Foo`'s methods.
- PHP `parent::method()` resolves cross-file via per-language inheritance resolver built from `Extends` relationships; `self::` and `static::` resolve to the caller's class.
- Method calls across 12 parsers (TypeScript, JavaScript, Java, Go, Kotlin, Swift, C++, PHP, C, Lua, GDScript, Python) carry receiver name and static-call flag; per-language `is_static` heuristics (Pascal-leading receiver, imported-package match, `::` token, etc.).
- Clojure interop: `(.method obj)` resolves as instance call; `(Class/staticMethod)` resolves as static call.
- Kind-compatibility filter rejects resolutions where the (source-kind, target-kind, relationship-kind) triple is invalid - e.g. a method-call relationship cannot resolve to a field.
- MCP server: `allowed_hosts` and `allowed_origins` config; unset flows to rmcp defaults.

### Changed

- Tantivy relationship schema gains `relation_receiver` and `relation_static_call` fields (additive; see Breaking Changes).
- `tantivy` 0.24 -> 0.26, `sha2` 0.10 -> 0.11 (`hex = "0.4"` added as runtime dep), `rmcp` -> 1.7 (consume-self `StreamableHttpServerConfig` builder).
- `reqwest` pinned to 0.12 / `rustls-tls` -> ring (0.13's `rustls` feature pulls aws-lc-rs + bindgen).

### Fixed

- Receiver-compatibility suffix matching now uses each language's module separator (Python `.`, Go `/`, Java `.`) instead of hardcoded `::`. Previously matched only Rust and PHP path conventions.
- Broken compare links in CHANGELOG.md.

## [0.9.21] - 2026-05-15

### Fixed

- `documents stats <collection>` returns per-collection file count. `collection_stats` filters `file_states` by `state.collection == name`; prior count summed all collections (#103).

### Removed

- `gpu-*` feature scaffolding (`gpu-cuda`, `gpu-tensorrt`, `gpu-coreml`, `gpu-directml`, `gpu-openvino`, `gpu-rocm`): commented `Cargo.toml` entries, matching `[lints.rust] unexpected_cfgs` `check-cfg`, `tests/semantic/gpu_*.rs`, `tests/semantic_tests.rs` gateway. Upstream `fastembed = "=5.6.0"` exposes none of these features.
- `[lints.clippy]` table. CI runs `cargo clippy --all-targets --all-features -- -D warnings`; `uninlined_format_args` is a default clippy lint at `warn`, so `-D warnings` denies it without a table entry. `clippy.toml` header references the CI command.

## [0.9.20] - 2026-05-01

### Fixed

- `documents index --collection X` no longer wipes chunks belonging to other collections in the same index. `detect_changes` scopes its removed-files scan by `state.collection` so cross-collection paths in `file_states` are not classified as removed (#100).
- `codanna serve` (stdio) acquires `.codanna/index/serve.lock` on startup; a duplicate invocation against the same index exits 1 with guidance to use HTTP mode for shared access. Stale lockfiles are reclaimed via `sysinfo` PID-liveness check (#101).

### Changed

- Clippy lint pass: `unnecessary_sort_by` to `sort_by_key` with `Reverse` (php behavior, vector engine), `explicit_counter_loop` to `(1..).zip` (python parser), `collapsible_match` arm guards (kotlin/php/typescript parsers), redundant `.into_iter()` after `.zip()` removed (embed pipeline, embedding pool).

## [0.9.19] - 2026-04-03

### Fixed

- `mcp get_index_info` reports persisted remote semantic metadata in lite facade loads (PR #98)
- Remote embedding model name shown instead of local default in status messages (PR #98)
- `index-parallel` persists `index.meta` so MCP status reads do not trigger unnecessary sync (PR #98)
- Windows test portability: Java, Lua, and path tests use TempDir instead of hardcoded Unix paths (PR #98)

### Changed

- `index-parallel` command retired; `index` uses the same pipeline path
- `format_semantic_status()` shared helper for remote/local status formatting
- GitHub Actions upgraded to Node 24: checkout v6, upload-artifact v7, download-artifact v8, github-script v8
- `softprops/action-gh-release` v1 to v2 (Node 20, no Node 24 release yet)
- `Swatinem/rust-cache@v2` in full-test, quick-check, and autofix workflows
- full-test.yml: redundant build steps removed, release build conditional on tags only
- Local CI scripts synced with updated workflows

### Removed

- `index-parallel` CLI command and `save_document_index_metadata` from IndexPersistence

## [0.9.18] - 2026-03-25

### Added

- Remote embedding backend: OpenAI-compatible HTTP endpoint as alternative to local fastembed (PR #97)
- CODANNA_EMBED_API_KEY env var for Bearer auth on remote embedding servers
- CODANNA_EMBED_URL, CODANNA_EMBED_MODEL, CODANNA_EMBED_DIM env var overrides
- Remote embedding config documentation in `codanna init` output
- Nix flake for reproducible builds and `nix run` support (PR #94)
- GetIndexInfoRequest manual JsonSchema impl for OpenAI function-calling compatibility (PR #96)

### Fixed

- Dimension mismatch detection: `enable_semantic_search` no longer overrides `semantic_incompatible` flag
- `--force` with CLI paths warns about configured roots that will not be rebuilt
- `--force` suppresses misleading "Already indexed" message
- `process::exit` removed from `create_semantic_search` in index_parallel (returns gracefully)
- Highlight range overlap panic in document search
- DimensionMismatch propagated through persistence and hot-reload paths

### Changed

- EmbeddingBackend enum wraps local fastembed pool and remote HTTP embedder
- Shared `load_symbol_languages` helper (deduplicated load/load_remote)
- API keys env-var only: secrets not stored in config files

## [0.9.17] - 2026-03-15

### Added

- Clojure language support: parser, behavior, definition, resolution modules (PR #80)
- Clojure test fixtures, examples, grammar analysis, and audit report

### Changed

- Grammar audit tests split into per-language modules under abi15_grammar_audit/

## [0.9.16] - 2026-03-15

### Fixed

- Embedding pool initialized on incremental index when loaded from disk (#88)
- Semantic save errors logged instead of silently discarded
- get_index_info reports live embedding count instead of stale metadata
- Debug printlns removed from semantic search

## [0.9.15] - 2026-03-15

### Changed

- rmcp 1.2.0, rand 0.10.0, and 18 other dependency updates

### Fixed

- System git backend for SSH config support
- Profile install for symlinked directories
- Windows installer script and rustls enablement

### Removed

- git2 crate (system git backend)

## [0.9.14] - 2026-01-29

### Added

- Lua language support: parser, behavior, definition, resolution modules
- Lua test fixtures and comprehensive examples
- Lua grammar analysis and audit report documentation

### Changed

- Updated rmcp to 0.14.0 (CallToolRequestParams, InitializeRequestParams, StreamableHttpServerConfig API)
- Updated clap to 4.5.56, chrono to 0.4.43, thiserror to 2.0.18, rcgen to 0.14.7, sysinfo to 0.38.0

### Fixed

- Vector storage clippy panicking_unwrap false positive

## [0.9.13] - 2026-01-16

### Added

- Go project resolver provider for go.mod parsing and module path resolution
- Python project resolver with multi-backend support (Poetry, Hatch, Maturin, Setuptools, PDM, Flit)
- Kotlin project resolver with source layout config (jvm, standard-kmp, flat-kmp)
- PHP PSR-4 provider for composer.json autoload namespace resolution
- C# project resolver for .csproj SDK-style projects (RootNamespace, AssemblyName extraction)
- Shared helper functions in helpers.rs for provider implementations
- `[[languages.X.projects]]` config block for per-project source layout override
- PHP method call tracking (member_call_expression, scoped_call_expression)
- Animated spinner during pipeline warmup phase (DISCOVER/READ/PARSE/COLLECT)

### Changed

- Settings.languages uses IndexMap for alphabetical ordering in init output
- LoggingConfig.modules uses IndexMap for consistent ordering
- Empty indexes now auto-trigger force mode for dual EMBED+INDEX progress bars
- DualProgressBar shows preparing spinner when both bars at 0%

### Fixed

- Languages without providers no longer show empty config_files in settings.toml
- Rustdoc invalid-html-tags error in C# provider doc comments

## [0.9.12] - 2026-01-14

### Added

- Unified JSON envelope format (Envelope type) with schema_version, status, code, exit_code, message, hint, data, meta
- `--fields` flag for JSON field filtering on data payload (mcp and retrieve commands)
- QueryContext abstraction for symbol resolution and error handling in retrieve commands
- `lang` field to Meta struct with `with_lang()` builder method
- `paths.rs` module with normalize_for_module_path, strip_source_root, strip_extension helpers
- `format_path_as_module` as required trait method for language-specific path formatting
- Document collections info to get_index_info output

### Changed

- Migrated all 9 MCP tool commands to unified Envelope format for --json output
- Migrated retrieve symbol/callers/calls/describe/search/implementations to Envelope format
- Lazy load ML model for embedding generation (deferred until first semantic search)
- Flattened tuple output in get_calls/find_callers to avoid nested array waste
- Standardized search_symbols output with nested symbol object
- Unified logging to stderr for all commands
- Skip embedding pool loading for retrieve commands via load_facade_lite()
- `module_path_from_file` now accepts `extensions: &[&str]` parameter (fixes deadlock when registry lock held)

### Removed

- `file_extensions()` method from LanguageBehavior trait (duplicated LanguageDefinition::extensions())
- `file_extensions()` implementations from all 12 language behaviors
- `init_with_config_stderr` function (replaced by unified init_with_config)
- Tantivy-based resolution methods from trait: `resolve_import`, `build_resolution_context`, `resolve_import_path`, `classify_import_origin`, `resolve_import_path_with_context`
- Dead Go behavior methods: `get_current_package_path_for_file`, `get_project_root_for_file`
- `store_file_info` from DocumentIndex (replaced by `store_file_registration`)

### Breaking

- `--json` output format changed for mcp and retrieve commands (now uses Envelope schema)

## [0.9.11] - 2026-01-12

### Fixed

- MCP servers now load document store on all transports (stdio, HTTP, HTTPS)
- Consolidated document store loading into reusable helper

### Documentation

- Added transport notes to MCP Persistent and MCP Network docs

## [0.9.10] - 2026-01-07

### Changed

- Bump version to 0.9.10
- Update serde_json from 1.0.148 to 1.0.149
- Disable ort dev-dependency (commented out)

### Fixed

- Pipeline wall_time tracking (aa01269)
- Add EMBED to pipeline metrics (aa01269)

### Documentation

- Fix JSON examples in MCP tools
- Add lang parameter to tools documentation
- Update architecture for v0.9.0
- Add install methods documentation

### CI

- Add standalone brew-update workflow

## [0.9.0] - 2026-01-05

### Added

- Parallel indexing pipeline with 5-stage architecture (DISCOVER, READ, PARSE, COLLECT, INDEX)
- SemanticEmbedStage for parallel embedding generation
- EmbeddingPool with configurable model instances for parallel embedding
- Progress bars for Phase 1 and Phase 2 indexing with dual progress bar support
- Pipeline metrics with stage timing, memory tracking, and bottleneck detection
- GPU execution provider feature flags (CUDA, TensorRT, CoreML, DirectML, OpenVINO, ROCm)
- GPU embedding benchmarks for CPU vs accelerator comparison
- Incremental file-level change detection with mtime fast path
- Document search auto-sync with mtime-based change detection
- Install scripts for curl-based installation (install.sh, install.ps1)
- IndexFacade as unified interface wrapping DocumentIndex, Pipeline, and SemanticSearch
- `--watch` flag to mcp command for pre-tool reindex
- `--no-progress` flag (progress enabled by default)

### Changed

- Replaced SimpleIndexer with IndexFacade across codebase
- Consolidated thread settings into single parallelism value (derives stage threads)
- Batch embeddings in groups of 64 for throughput
- DocumentIndex.writer uses RwLock instead of Mutex for concurrent writes
- Release workflow: removed slim variants (8 builds to 4 builds)
- Release workflow: use macos-latest for both macOS targets
- Manifest format simplified (removed variant field)

### Removed

- SimpleIndexer (6000+ lines, replaced by IndexFacade)
- SymbolCache and related cache methods
- Slim build variants from release pipeline
- Unused retrieve commands: Uses, Defines, Dependencies

### Fixed

- Multi-directory symbol ID collisions by querying IDs before spawning threads
- Pipeline metrics logging race with StatusLine
- Child paths incorrectly processed when parent already indexed

## [0.8.9] - 2025-12-30

### Changed

- Extracted 14 CLI command handlers from main.rs to src/cli/commands/
- Moved Clap argument definitions to src/cli/args.rs
- Replaced unreachable!() arms with single exhaustive match pattern
- Made indexer optional for commands that don't require index access

### Removed

- Unused rkyv dependency
- Unused bincode dependency

### Fixed

- Parse command tests failing without index directory
- Added index.db and index.scip to .gitignore

## [0.8.8] - 2025-12-30

### Added

- `language_id()` method to LanguageBehavior trait for cross-language resolution filtering
- `RelationRole` enum for relationship disambiguation (From/To)
- `resolve_instance_method()` and `resolve_method_call()` methods to LanguageBehavior
- `MethodCallResolver` struct for per-file variable types and method call storage
- `CapturedIncomingRelationship` for relationship preservation during file reindex
- `get_implemented_traits()` query for symmetric trait display
- Bidirectional relationship display in MCP (implements/implemented_by, extends/extended_by)
- `symbol_id:XXX` format support in find_symbol for direct lookup
- Calculator example files for method call resolution testing

### Changed

- Replaced `variable_types` + `method_calls_by_file` with unified `method_call_resolvers`
- Simplified `resolve_symbol_for_relationship()` - kind filtering moved to behavior layer
- Language filtering added to `build_resolution_context_with_cache` candidate verification
- `find_symbol` MCP tool includes all ContextIncludes flags
- Upgraded serde_json from 1.0.145 to 1.0.148
- Upgraded tempfile from 3.23.0 to 3.24.0
- Upgraded testcontainers from 0.26.2 to 0.26.3

### Removed

- Legacy conversion methods from MethodCall (`to_simple_call`, `from_legacy_format`)

## [0.8.7] - 2025-12-20

### Added

- Custom MCP requests: `requests/codanna/index-stats`, `requests/codanna/force-reindex`
- Custom MCP notifications: `file-reindexed`, `file-deleted`, `index-reloaded`
- HotReloadWatcher for external index changes (CI/CD, other processes)
- Debug logging for unmatched file watcher events

### Changed

- Renamed IndexWatcher to HotReloadWatcher with clearer purpose
- Moved hot reload watcher from `mcp/watcher.rs` to `watcher/hot_reload.rs`
- Removed source file polling from HotReloadWatcher (UnifiedWatcher handles this)
- Notification listener now spawned in HTTPS server for client notifications
- Simplified async fn signature for `on_custom_request`

### Removed

- `check_and_reindex_source_files()` from hot reload watcher (redundant with UnifiedWatcher)
- `with_mcp_server()` method (notifications now use broadcaster pattern)

## [0.8.6] - 2025-12-20

### Added

- Unified watcher module replacing three separate implementations
- Path registry for tracking monitored files across multiple watchers
- Debouncer module to prevent duplicate event processing
- Handler trait with code, config, and document implementations
- Logging module with tracing-subscriber and per-module level support
- RUST_LOG environment variable support for runtime log level control
- Documents command documentation in CLI reference
- Logging configuration section in configuration guide

### Changed

- Replaced debug_print macros with tracing calls across indexer and parsers
- MCP servers now use unified watcher and structured logging
- Language parsers updated to use tracing
- README restructured with Quick Start moved to top
- Features presented as table with documentation links
- Advanced features (Profiles, Documents) moved to collapsible sections

### Removed

- documents/watcher.rs (replaced by unified watcher)
- indexing/fs_watcher.rs (replaced by unified watcher)
- indexing/config_watcher.rs (replaced by unified watcher)

## [0.8.5] - 2025-12-18

### Added

- Document embedding system for RAG (Retrieval-Augmented Generation)
- Document chunking with hybrid strategy (paragraph-based sizing with merge/split)
- DocumentStore with tantivy metadata index and mmap vector storage
- Semantic search for documents filtered by collection and path
- File watcher for automatic document re-indexing on changes
- CLI commands: `documents add-collection`, `remove-collection`, `index`, `search`, `list`, `stats`
- MCP tool `search_documents` for AI assistant integration
- Settings section `[documents]` with chunking and search configuration
- Documentation in `docs/user-guide/documents.md`
- KWIC (Keyword In Context) preview mode with highlighting

### Changed

- Upgraded rmcp from 0.11.0 to 0.12.0
- Upgraded fastembed from 5.4.0 to 5.5.0
- Upgraded tree-sitter from 0.26.2 to 0.26.3
- Upgraded console from 0.16.1 to 0.16.2
- Upgraded rcgen from 0.14.5 to 0.14.6
- Settings save now preserves inline comments via `add_config_comments`

### Fixed

- `add-dir` command now handles already-indexed paths gracefully (shows message instead of error)
- `add-dir`/`remove-dir`/`list-dirs` skip index loading and semantic search initialization
- `-c` short flag conflict resolved (removed from `--collection` in documents commands)
- `documents index` now syncs stale collections even when no collections configured

## [0.8.4] - 2025-12-12

### Changed

- Migrated from rmcp 0.9.1 to 0.11.0
- Replaced SSE transport with streamable HTTP transport
- Updated MCP HTTP/HTTPS server to use StreamableHttpService
- Updated tree-sitter from 0.25.10 to 0.26.2
- Fixed tree-sitter Node API calls to use u32 instead of usize
- Updated fastembed from 5.3.1 to 5.4.0
- Updated axum-server from 0.7.3 to 0.8.0
- Updated tower-http from 0.6.7 to 0.6.8
- Updated git2 from 0.20.2 to 0.20.3
- Updated criterion from 0.8.0 to 0.8.1
- Updated testcontainers from 0.25.2 to 0.26.0
- MCP endpoint changed from `/mcp/sse` to `/mcp`
- MCP client config type changed from `"sse"` to `"http"`
- Updated HTTP server documentation with new transport configuration

### Removed

- Removed `transport-sse-server` feature from rmcp
- Removed SSE-specific transport code
- Removed early address parsing in HTTPS server

### Fixed

- Fixed clippy unnecessary_unwrap warnings in Swift test files

## [0.8.3] - 2025-11-30

### Added

- Swift language support with tree-sitter-swift parser
- SwiftParser with class, struct, enum, protocol, function, property extraction
- SwiftBehavior with Swift module path formatting
- SwiftResolutionContext with Swift scope order
- SwiftProvider for project structure handling
- Swift ERROR recovery for `@unchecked Sendable` syntax
- Nested type extraction in ERROR-recovered Swift classes
- TypeScript ERROR recovery for `export type *` pattern
- Kotlin context receiver function detection from `infix_expression` pattern
- Test suite for Swift error recovery, relationships, visibility, nested types
- Test suite for TypeScript error recovery
- Test suite for Kotlin context receivers, value classes
- Test suite for PHP readonly classes
- Swift grammar documentation and audit reports
- Example Swift files for testing
- tree-sitter-swift dependency

### Fixed

- Swift nested types now extracted when parent class has ERROR nodes
- TypeScript `export type * as Name` now resolves as Module symbol
- Kotlin `context(...)` receiver functions now extracted as Function symbols
- Swift recursive helper functions converted to static methods for clippy compliance

### Changed

- Swift parser handles both regular and ERROR-recovered class declarations
- Kotlin audit.rs includes `infix_expression` in key_nodes tracking
- Updated grammar-versions.lock with Swift grammar info

## [0.8.2] - 2025-11-28

### Added

- JavaScript language support
- JavaScriptProvider for jsconfig.json parsing and path alias resolution
- JavaScriptParser with class, function, method, arrow function, export extraction, etc
- JavaScriptBehavior with ES module path formatting and .js extension handling
- JavaScriptResolutionContext with JavaScript scope order (local → module → imported → global)
- Example JavaScript projects: React app, Next.js app, vanilla JavaScript
- JavaScript inheritance resolution with extends/extended_by relationships
- Test suite for JavaScript nested functions
- Project resolution documentation in docs/advanced/project-resolution.md

### Fixed

- JavaScript module path normalization now strips .js/.jsx/.mjs/.cjs extensions
- JavaScript class inheritance resolution (extends relationships now resolve correctly)

### Changed

- Refactored JavaScript behavior to use shared normalize_js_import helper
- Updated all language documentation to include JavaScript
- JavaScript audit reports regenerated with current timestamps

### Documentation

- Added docs/advanced/project-resolution.md explaining tsconfig.json/jsconfig.json resolution
- Added JavaScript to supported languages list across all documentation

## [0.8.1] - 2025-11-25

### Fixed

- Added AllMpnetBaseV2 support for fastembed 5.3.0 compatibility

### Changed

- Updated fastembed from 5.2.1 to 5.3.0
- Updated tower-http from 0.6.6 to 0.6.7

## [0.8.0] - 2025-11-19

### Added

- Resolution pipeline: Multi-symbol disambiguation with relationship-aware resolution
- Java language support with complete six-file architecture
- JavaProvider for Maven pom.xml parsing and dependency resolution
- Storage: find_symbols_by_module() for package-scoped resolution
- Symbol relationships: extends, extended_by, uses, used_by
- Symbol context: ClassMember now tracks class_name
- JavaParser with class, interface, method, field, enum extraction
- JavaBehavior with package-based module path formatting
- JavaResolutionContext with Java scope order (local → class → imported → package)
- JavaInheritanceResolver for interface and class hierarchy tracking
- Reranking comparison integration test
- Java audit test in abi15_grammar_audit.rs
- Java-specific inheritance test in tantivy.rs

### Changed

- Symbol map: HashMap<String, SymbolId> → HashMap<String, Vec<(SymbolId, SymbolKind)>>
- ClassMember: unit variant → struct with class_name field
- Relationship flags: expanded from 4 to 6 bits (added EXTENDS | USES)
- Version: 0.7.0 → 0.8.0
- Updated 15 dependencies (anyhow, bitflags, clap, crossbeam-channel, etc)
- Commented out release profile optimizations for faster dev builds

### Fixed

- MCP protocol: Added peer info registration in initialize handler
- mcp-test command: Moved to early execution before index loading
- stdout corruption: Changed diagnostic output to stderr
- Security: Replaced unmaintained json5 with serde_json5 (RUSTSEC-2025-0120)

### Enhanced

- Kotlin parser: More granular relationship tracking
- C# resolution: Better namespace handling
- Project resolver: Improved glob matching for multi-extension support
- All parser audit reports regenerated with current timestamps

### Documentation

- Updated README.md with Java in multi-language feature list
- Updated language support tables across docs/ and contributing/ (7 files updated)
- Added Java to implementation status table with Maven integration details
- Synchronized language lists across architecture, getting-started, and reference docs

## [0.7.0] - 2025-11-08

### Added

- Kotlin generic type flow with parameter inference and substitution
- Kotlin extension function resolution with receiver type tracking
- Cow-based type substitution for zero-copy simple types and owned complex types
- Trait method find_variable_types_with_substitution for opt-in owned type inference
- Regex word-boundary type parameter replacement to prevent partial matches
- Expression type registration in behavior layer for cross-component access
- Kotlin resolution context with expression type injection
- Test suite for generic inference (simple, nested, multi-param, complex substitution)
- Test suite for extension function resolution with receiver tracking
- Example demonstrating generic + extension resolution
- Debug test for tracking function and method call collection

### Fixed

- Function call deduplication now includes line and column to track each call site separately

### Changed

- Indexer prefers complex type substitution when available, falls back to zero-copy
- Function call deduplication key changed from (caller, callee, kind) to (caller, callee, kind, line, column)

## [0.6.9] - 2025-11-05

### Added

- TypeScript JSX component usage tracking with find_uses extraction
- Symbol name to ID mapping during extraction phase for TypeScript
- Test suite for JSX component relationship tracking (test_jsx_uses.rs)
- Indexed paths cache in Settings for O(1) ancestor checks
- Path deduplication in Settings to skip children when parent exists and replace children when adding parent
- Path deduplication in SimpleIndexer to remove descendant paths when adding ancestor

### Fixed

- Sync operation now respects `--progress` flag when indexing new directories
- Sync no longer shows "Index already up to date" after successfully indexing new directories
- Sync failures now route through error handling system with proper exit codes and recovery suggestions
- Metadata load failures during sync now show recovery steps instead of silent fallback
- Debug output (DEBUG: prefix) now only appears when debug mode is enabled

### Changed

- Sync state tracking changed from boolean to `Option<bool>` to distinguish metadata unavailable (None), no changes (Some(false)), and changes applied (Some(true))
- Single-file paths in `codanna index` are now skipped with clear message instead of attempting to add to settings
- File removal during sync now shows progress bar for multiple files
- Settings::add_indexed_path now deduplicates paths and manages parent-child relationships
- add_relationships_by_name now accepts optional from_id parameter to skip lookups when symbol ID is known
- resolve_relationships skips lookups when from_id exists in TypeScript parser
- Index command now reuses cached results and prints skip messages for already-indexed paths

### Documentation

- Added profiles feature documentation with examples
- Updated README with profiles configuration details
- Updated cli-reference.md with idempotent indexing behavior and skip messages

## [0.6.8] - 2025-11-03

### Added

- Kotlin language support with symbol extraction for classes, objects, functions, properties, and interfaces
- Context save/restore pattern in Kotlin parser for handle_class_declaration, handle_object_declaration, and handle_function_declaration
- Test suite for Kotlin nested scope handling (test_nested_scopes.rs with 3 tests)
- Pinned tree-sitter-kotlin dependency to commit 57fb4560 for reproducible builds
- Kotlin to supported languages list in README.md
- Kotlin implementation status in language-support.md

### Fixed

- Nested scope context loss in Kotlin parser where methods after nested classes would lose parent class context
- Clippy len_zero warning in test_interfaces_and_enums.rs
- Clippy uninlined_format_args warning in test_kotlin_semantic_search.rs

## [0.6.7] - 2025-11-01

### Fixed

- MCP commands now support `symbol_id:N` syntax with JSON output
- Added symbol_id parameter handling to find_callers JSON data collection
- Added symbol_id parameter handling to get_calls JSON data collection
- Added symbol_id parameter handling to analyze_impact JSON data collection
- Updated error messages to show correct parameter (symbol_id vs name) when symbol not found
- Fixed empty impact result to handle symbol_id in identifier string

Closes #63

## [0.6.6] - 2025-10-31

### Added

**Documentation**
- Created language-architecture.md with design principles and resolution patterns
- Created language-patterns.md with implementation patterns from TypeScript/Rust
- Created development README.md as documentation index
- Updated language-support.md with accurate resolution implementation status

**Grammar Version Tracking**
- Added grammar-versions.lock to track tree-sitter grammar commits and ABI versions
- Added update-grammar-lock.sh to generate/update lockfile automatically
- Added check-grammar-updates.sh to detect remote grammar updates
- Lockfile tracks commit hash, timestamp, ABI version, and repo URL for each grammar

**GDScript Enhancement**
- Added relationship tracking for GDScript (#62)

**MCP Enhancement**
- Added guidance messages to all MCP tool responses (find_symbol, get_calls, find_callers, analyze_impact, search_symbols, semantic_search_docs, semantic_search_with_context)

### Changed

- Renamed grammar-node-types.json to node-types.json across all languages
- Updated setup.sh to copy node-types.json and update lockfile
- Updated abi15_grammar_audit.rs to use new node-types.json filename
- Moved `generate_mcp_guidance()` function to top of module for clarity

### Fixed

- Resolved clippy warning in method_call test data (changed vec![] to array)
- Prevented CI model downloads by marking gdscript semantic search test as ignored

### Removed

- Removed unused `from_persistence()` method from MCP server
- Removed `IndexPersistence` import from MCP module
- Removed outdated parsers_api.md (superseded by new docs)

## [0.6.5] - 2025-10-29

### Added

**GDScript Language Support**
- Added GDScript parser with tree-sitter integration for Godot game engine projects
- Implemented StatefulBehavior architecture for cross-file symbol tracking
- Added relative path resolution for GDScript imports (`./file.gd`, `../dir/file.gd`)
- Implemented `res://` protocol handling for GDScript module paths
- Added class hierarchy, export variables, and signal extraction
- Created example files and audit reports for GDScript grammar
- Added test suite with 850+ lines covering parser, behavior, imports, and resolution

**Retrieve Command Enhancement**
- Added `symbol_id` parameter support to `retrieve symbol` command
- Enabled direct symbol lookup by ID without name ambiguity

### Fixed

**Index Command Workflow**
- Fixed force flag to trigger complete re-index regardless of path source
- Added automatic path persistence when CLI paths provided to `index` command
- Prevented redundant auto-sync when force flag is present
- Added indexed_paths cleanup in `remove_paths()` to maintain tracking state
- Extracted `add_paths_to_settings()` helper for shared logic between `index` and `add-dir`

**Test Infrastructure**
- Fixed Windows file URL handling in marketplace resolution tests
- Resolved path normalization issues for cross-platform compatibility

**Configuration**
- Updated settings file references to remove non-existent commands
- Enabled GDScript in default language configuration

### Technical Details

- Total additions: 6,870 lines across 58 files
- GDScript implementation: 2,000+ lines of parser and behavior code
- Test coverage: 850+ lines of language-specific tests
- Co-authored-by: nguyenchiencong (GDScript foundation)

## [0.6.4] - 2025-10-29

### Profile System

Share workspace configurations (gitignore, hooks, documentation) across projects with version control.

**Commands:**
- `codanna profile sync` - Register providers and install team profiles
- `codanna profile install <profile>` - Install individual profile from provider
- `codanna profile remove <profile>` - Uninstall with directory cleanup
- `codanna profile status/list/verify` - Inspection and validation
- `codanna profile provider add/list/remove` - Provider registry management

**Features:**
- Three-tier configuration: global registry, team config, local lockfile
- Atomic transactional installation with pre-flight validation and rollback
- Provider registry supports GitHub, Git URL, and local directory sources
- File ownership tracking with conflict resolution via sidecars
- SHA-256 integrity verification
- Team sync from .codanna/profiles.json with extraKnownProviders

### Multi-Directory Indexing

Index multiple directories with automatic sync mechanism.

**Commands:**
- `codanna add-dir <path>` - Add directory to indexed paths
- `codanna remove-dir <path>` - Remove directory from indexed paths
- `codanna list-dirs` - Display configured indexed directories
- `codanna index [paths...]` - Accept multiple paths, use config when none provided

**Features:**
- Automatic sync on every command compares settings.toml with index metadata
- settings.toml is source of truth, index metadata is derived state
- New directories in config automatically indexed
- Removed directories automatically cleaned (symbols, embeddings, metadata)
- ConfigFileWatcher monitors settings.toml for changes in HTTP/HTTPS modes
- FileWatcher tracks both config file and source file changes

**Fixed:**
- Batch management in remove_file now self-contained (calls start_batch before operations)

### Documentation

- CLI reference
- Configuration documentation simplified

## [0.6.3] - 2025-10-24

### Changed
- Simplified CLAUDE.md with focused code intelligence workflow
- Removed multi-hop agent instructions in favor of direct workflow
- Streamlined query optimization and exploration patterns

### Fixed
- Symbol location display now includes line ranges in semantic search results
- Symbol context formatting shows symbol_id in location output

## [0.6.2] - 2025-10-23

### Added
- Binary release workflow with dual variants
  - Tag-triggered automated releases
  - 8 pre-built binaries (4 platforms × 2 variants)
  - Full variant includes MCP server support (--all-features)
  - Slim variant is CLI only
  - SHA256/SHA512 checksums for verification
  - Dist manifest with download URLs for universal installer
  - Preparation for https://setup.codanna.sh installer
- C# benchmark command for performance testing
- C# documentation examples (file-scoped namespaces, comprehensive.cs)

### Fixed
- C# import extraction fallback for using directives
- Stats display showing accurate symbol counts and timing
- Windows test compatibility (platform-agnostic path assertions)

## [0.6.1] - 2025-10-21

### Added
- Symbol ID parameter support for unambiguous queries
  - `symbol_id` parameter for retrieve commands (calls, callers, describe)
  - `symbol_id` parameter for MCP tools (get_calls, find_callers, analyze_impact)
  - CLI help text with symbol_id examples
  - Token-efficient workflow: search returns `[symbol_id:123]`, use `symbol_id:123` for precise follow-up
  - Eliminates disambiguation prompts, reduces token usage
- Import binding system for external dependency detection
  - Tracks import statements and their bindings
  - Foundation for external dependency resolution
- Documentation updates
  - Symbol_id workflows in User Guide, CLI Reference, and Search Guide
  - Advanced section with unambiguous query patterns
  - Plugin documentation with Node.js wrapper examples
  - Slash command updates with `<relationship_symbol_name|symbol_id:ID>` pattern

### Changed
- Plugin scripts updated to display and accept symbol_id
  - Formatters show `[symbol_id:123]` in headers and relationships
  - Context provider accepts symbol_id for all relationship queries
  - Applied to Claude Code plugin, codanna-cc, and codanna-base
- Dependency updates
  - clap 4.5.41 → 4.5.50
  - memmap2 0.9.7 → 0.9.9
  - indicatif 0.18.0 → 0.18.1
  - rmcp 0.7.0 → 0.8.2

## [0.6.0] - 2025-10-18

### Added
- **Plugin Management System**: Install, remove, and manage plugins
  - Transactional installs with automatic rollback on failure
  - Smart update detection skips I/O when no changes needed
  - Marketplace resolution for external plugin sources
- **Documentation Hub**: Centralized navigation at `docs/README.md`
  - Organized sections: Getting Started, User Guide, Integrations, Architecture, Advanced, Contributing, Plugins, Reference
  - Navigation footers across all documentation pages

### Changed
- Symbol display now includes file paths with line numbers for precise navigation
- Enhanced relationship formatting for better readability
- Improved plugins documentation with marketplace and MCP setup details

### Fixed
- TypeScript call tracking from object property functions
- Documentation cross-references updated for new structure

## [0.5.26] - 2025-10-09

### Added
- Configurable Tantivy heap size via `tantivy_heap_mb` setting (default 50MB)
- Configurable retry attempts via `max_retry_attempts` setting (default 3)
- Universal defaults work across all platforms without cfg checks

### Changed
- Tantivy heap size now user-configurable instead of hardcoded
- Retry logic moved to helper function with configurable attempts
- DocumentIndex constructor accepts Settings parameter

### Fixed
- Error detection uses ErrorKind instead of locale-dependent strings
- Transient permission errors handled with exponential backoff (100ms, 200ms, 400ms)
- Tests updated to use Settings parameter

## [0.5.25] - 2025-10-08

### Fixed
- C++ parser: Member function call detection for method invocations
  - Extract method names from field_expression nodes (obj->method, obj.method)
  - Extract method names from qualified_identifier in function context (Class::method)
  - Function context tracking now handles qualified method implementations
  - Register call_expression, field_expression, qualified_identifier in audit system
- MCP analyze_impact: Handle all symbols with same name instead of first match only
  - Changed from find_symbol (single) to find_symbols_by_name (all matches)
  - Aggregate impact across all symbols with same name
  - Show locations and direct caller counts for each symbol variant

## [0.5.24] - 2025-10-07

### Fixed
- C++ parser: Extract class methods from declarations and implementations
  - Method declarations inside classes now extracted as SymbolKind::Method
  - Out-of-class implementations (Class::method) identified as methods
  - Qualified_identifier pattern (Class::method) detection in function_definition
  - Class_specifier enters class scope and processes children recursively
  - Field_declaration extracts methods from function_declarator nodes
  - Tested with Qt QWindow: 144 methods extracted (was 0 before)

## [0.5.23] - 2025-10-07

### Changed
- Bump rmcp from 0.7.0 to 0.8.0

## [0.5.22] - 2025-10-07

### Added
- C++ parser: Doxygen doc comment extraction (/** */ and ///)
- C++ parser: Recursive call tracking with function context
- C++ parser: Scope context tracking via ParserContext

### Fixed
- MCP get_index_info now displays all symbol kinds dynamically
- C++ Audit system uses proper tree-sitter node names to generate the report

## [0.5.21] - 2025-10-03

### Added
- Recursion depth guards across all language parsers
  - `check_recursion_depth()` prevents stack overflow on deeply nested AST structures
  - All parsers (TypeScript, Python, Rust, Go, PHP, C++, C#) now track depth in `extract_symbols_from_node()`
  - Safely handles pathological code with excessive nesting (tested on Qt keyboard at depth 3521)

### Changed
- **PERFORMANCE**: Optimized resolution pipeline for large codebases
  - Indexed method calls as HashMap for O(1) lookup instead of linear search
  - Added symbol lookup cache to eliminate duplicate Tantivy queries
  - Qt qtbase (8,508 files, 413K symbols): 7m38s total, relationship resolution processes 4.68M relationships with 4,778 resolved, 4.39M skipped
  - Skipped relationships: external symbols not in index (Qt framework dependencies, system libraries)
- Parser method signatures updated to accept depth parameter
- Audit reports and grammar analysis regenerated for all languages

## [0.5.20] - 2025-10-02

### Added
- C# language support with full parser implementation (PR#39)
  - Symbol extraction for classes, interfaces, structs, enums, methods, properties, fields
  - Relationship tracking for inheritance, interface implementation, and method calls
  - XML documentation comment extraction
  - File extensions: `.cs`, `.csx`, `.cshtml`
- Fuzzy search on non-tokenized name field for whole-word typo tolerance
  - Handles missing character typos in full symbol names (e.g., "ArchivService" finds "ArchiveService")
  - Dual fuzzy strategy: ngram tokens for partial matches + whole words for full name typos

### Changed
- **BREAKING**: Tantivy schema `name` field changed from TEXT to STRING
  - Enables exact matching without tokenization for fuzzy search
  - Requires full reindex: `codanna index --force`
- **PERFORMANCE**: Batch commits every 100 files instead of per-file commits
  - 10-50x faster indexing (varies by platform and file count)
  - macOS: ~10x improvement on typical projects
  - Windows: 25-50x improvement (1-2 files/s → 46 files/s on 4,453 file project)
  - Reduces disk I/O, segment creation, and cache rebuilds
- Automatic reverse relationship creation for bidirectional graph navigation
  - Implements ↔ ImplementedBy, Extends ↔ ExtendedBy, Calls ↔ CalledBy, Uses ↔ UsedBy

### Fixed
- File ID counter race condition during batch operations
  - Pending counter prevents stale committed values from causing duplicate IDs
- Windows file locking issues with proper retry logic and error logging
  - Symbol cache and persistence layer handle OS error 1224 and permission denied

## [0.5.19] - 2025-10-01

### Added
- Full symbol boundary tracking for precise editor navigation
  - `create_symbol()` accepts `full_node` parameter for complete range extraction
  - Tantivy schema extended with `end_line` and `end_column` fields
  - MCP tools now return precise symbol ranges (start_line, start_column, end_line, end_column)

### Changed
- C parser: Functions, structs, unions, enums, fields, and macros now use full boundaries
- Rust parser: Functions, structs, enums, traits, and modules now use full boundaries
- README: Added documentation for precise symbol boundary support

## [0.5.18] - 2025-09-30

### Added
- JSX component usage tracking in TypeScript parser
  - New `component_usages` field tracks function → component relationships
  - `extract_jsx_uses_recursive()` traverses AST to find JSX elements
  - `track_jsx_component_usage()` filters components by uppercase naming convention
  - Supports `jsx_element` and `jsx_self_closing_element` nodes
  - Generator functions (`generator_function_declaration`) included in function context
- Test fixtures for JSX usage patterns
  - Profile.tsx: React component with JSX
  - test_documented_jsx.tsx: JSX with documentation
  - test_jsx_same_file.tsx: JSX defined and used in same file
  - test_jsx_usage.tsx: Multiple components using shared JSX

### Changed
- Audit reports regenerated to reflect JSX and generator function support
- All language parser audit reports updated with latest node counts

## [0.5.17] - 2025-09-29

### Changed
- Refactored relationship compatibility logic from indexer to language behaviors
  - Moved `is_compatible_relationship` from SimpleIndexer to ResolutionScope trait
  - Each language now controls its own relationship validation rules
  - Cleaner separation between orchestration and language-specific logic

### Fixed
- UTF-8 character boundary parsing error when encountering Unicode characters
  - Added `safe_substring_window()` utility for UTF-8-safe string slicing
  - TypeScript parser now handles box-drawing characters and emojis correctly
  - Prevents panic when checking for export modifiers before symbols
  - Fixes Issue #38

## [0.5.16] - 2025-09-28

### Added
- TypeScript path alias resolution with full cross-module support
  - Aliases like `@/*` resolved to actual paths (`./src/*`)
  - Symbols added by module_path for cross-module resolution
  - Import paths enhanced at storage time for correct resolution
- Default export visibility tracking for TypeScript
  - `export default` symbols now marked as Public
  - Enables proper cross-module access to default exports
- React component relationship support
  - Constants and Variables now callable (React functional components)
  - Proper relationship tracking for component hierarchies

### Changed
- **BREAKING**: External stub symbols no longer created for unresolved imports
  - Cleaner index without placeholder symbols
  - Requires full project reindex: `codanna index --force`
- TypeScript behavior enhanced with module_path resolution
- Relationship validation extended for JavaScript/TypeScript patterns

### Fixed
- TypeScript imports using path aliases not resolving across modules
- Default exported symbols incorrectly marked as Private
- React components (Constants) not creating proper call relationships
- Cross-module visibility checks for exported symbols

### Migration Required
To benefit from improved TypeScript resolution:
```bash
codanna index --force
```

## [0.5.15] - 2025-09-27

### Added
- Cross-module resolution: Full qualified path resolution for all languages
  - Symbols now resolvable by both simple name and full module path
  - Example: `crate::init::init_global_dirs`, `app.utils.helper.process_data`
- Python parser: Methods now use qualified names (e.g., `Calculator.__init__`)
- Resolution tests for Rust and Python cross-module calls
- Architectural documentation: Universal vs language-specific concepts

### Changed
- **BREAKING**: Python method naming convention - requires reindexing Python codebases
- Resolution context: Module paths added during symbol population

### Fixed
- Cross-module function calls not being resolved (e.g., `crate::module::function`)
- Python parser tests updated for new qualified naming convention

## [0.5.14] - 2025-09-25

### Added
- Global model cache system at `~/.codanna/models` for shared FastEmbed models across projects
- Project registry tracking all indexed projects with unique IDs
- `codanna init` command to initialize project structure and create model symlinks
- Test isolation with separate directories (`~/.codanna-test`) for development

### Changed
- **BREAKING**: Existing `.fastembed_cache` directories must be deleted before running `init --force`
- Model storage moved from per-project directories to global cache via symlinks
- Settings validation now checks for proper initialization on startup


### Migration Required
To upgrade existing projects:
```bash
rm -rf .fastembed_cache
codanna init --force
```

## [0.5.13] - 2025-09-13

### Fixed
- Python parser: Module-level function calls and class instantiations now tracked (fixes #32)
  - Module symbol created for each Python file to represent module scope
  - Module-level calls tracked with `<module>` as caller, mapped to actual module path for queries
  - `normalize_caller_name()` maps synthetic names to searchable module paths
  - `configure_symbol()` renames module symbols for searchability
  - Module type accepted as valid caller in relationship validation
  - External symbol resolution handles unresolved import targets
  - Method call resolution normalizes caller names for consistent matching

### Added
- Python parser: Module-level execution tracking for better code analysis
- Tests: Module-level class instantiation detection verification

## [0.5.12] - 2025-09-12

### Fixed
- MCP server: Fixed tool discovery issue after rmcp 0.6.4 upgrade (fixes #31)
  - Tools without parameters now generate proper `{"type": "object"}` schema
- Parser safety: Fixed UTF-8 string truncation panic when encountering emojis or multi-byte characters (fixes #29)
  - Added `safe_truncate_str` and `truncate_for_display` utilities that respect UTF-8 boundaries
  - Applied fix to Python and PHP parsers where manual truncation was used
  - Zero-cost implementation returning string slices without allocation

### Improved
- MCP server instructions: Updated workflow guidance to emphasize semantic search first approach for better code exploration

## [0.5.11] - 2025-09-11

### Added
- React example app under `examples/typescript/react` demonstrating call tracking for React hooks and component methods.

### Fixed
- TypeScript parser/indexer: Function call relationships correctly tracked in React projects (fixes #23)
  - React hooks (`useState`, `useEffect`) and component methods properly detected
  - Call relationships preserved during full project indexing
  - External module symbols correctly resolved with unique IDs

## [0.5.10] - 2025-09-11

### Added
- Parse command: output AST nodes in JSONL format for debugging
- Parse command flags: --max-depth, --all-nodes, --output
- Tree-sitter CLI detection in development scripts

### Fixed
- TypeScript parser: improved nested node extraction in arrow functions and JSDoc blocks (123/182 coverage)
- Test parallel execution race conditions with unique temp files
- CLI startup performance for non-index commands (parse, config, benchmark)

### Changed
- Parser audit reports now include timestamps
- Parse command integration tests moved to proper test structure

## [0.5.9] - 2025-09-07

### Enhanced
- **codanna-navigator agent**: Improved code research reports with quantified findings, investigation paths, and actionable insights

### Added
- C/C++ language support with tree-sitter parsing
- Dynamic NodeTracker system for zero-maintenance parser auditing across all languages
- TypeScript tsconfig.json path resolution infrastructure with persistence (.codanna/index/resolvers/)
- Project-agnostic resolution foundation (ProjectResolutionProvider trait, not yet integrated)
- Python parser extensions: assignment, decorated_definition, type_alias extraction
- Parser API documentation for consistent resolution patterns across languages

### Fixed
- Semantic search: SymbolId persistence between embeddings and symbol index (addresses #23)
- CI: clippy --all-targets --all-features compliance across all parsers

### Changed
- Test infrastructure: enable subfolder organization, removed 20k LOC obsolete tests, added ABI-15 audit (supports #20)
- Memory optimization: symbol-cache candidate lookup with relationship deduplication

### Breaking Changes
- Existing codebases need reindexing with --force or clean new index

## [0.5.8] - 2025-09-01

### Security
- Fixed critical slab vulnerability (RUSTSEC-2025-0047) by updating to v0.4.11
- Replaced unmaintained atty (0.2.14) with is-terminal (0.4.16)
- Resolved RUSTSEC-2024-0375 (atty unmaintained warning)
- Resolved RUSTSEC-2021-0145 (atty potential unaligned read)

### Documentation (internal)
- Added security maintenance documentation
- Created paste dependency analysis and monitoring strategy
- Updated security sprint tracking and procedures

### Changed
- Terminal detection now uses is-terminal crate instead of atty

## [0.5.7] - 2025-09-01

### Fixed
- rmcp 0.6.1 compatibility for `cargo install codanna --locked`
- Symbol counts showing as 0 in `get_index_info`

## [0.5.6] - 2025-08-22

### Fixed
- Clippy warnings in Go resolution (unnecessary unwrap, unused parentheses)
- Documentation build errors with escaped bracket syntax in Go parser
- CI timeouts by ignoring hanging regression tests pending investigation

## [0.5.5] - 2025-08-22

### Added
- Go language support with complete parser implementation
- Go-specific symbol extraction: structs, interfaces, methods, functions, constants, variables
- Go generics support (Go 1.18+) with type parameter parsing
- Go package-level visibility handling (exported vs unexported symbols)
- Go import statement parsing and relationship tracking
- Performance benchmark: 74,545 symbols/sec (7.4x above 10k/s target)

### Fixed
- Retrieve commands relationship data parity with MCP tools
- All 6 retrieve functions now use proper SymbolContext with complete relationship data
- retrieve_describe aggregates relationships from all symbols with same name
- JSON output field population for all retrieve commands

### Changed
- Language registry: Go parser integrated with self-registration architecture
- README: Updated supported languages list to include Go (5 production languages)
- Dependencies: Added tree-sitter-go for Go language parsing

## [0.5.4] - 2025-08-22

### Added
- ResolutionScope::resolve_relationship with default + language-specific overrides
- Support for Defines, Calls, Implements, and qualified name resolution (e.g. Config::new, self::method)
- TDD integration tests for Rust, Python, TypeScript, PHP with real parser validation
- Structured, extensible abstractions for relationship resolution

### Fixed
- Replace ordering hack in SimpleIndexer with ResolutionContext delegation
- Update retrieve describe to aggregate relationships across symbols with same name
- Clean ~40 lines of hack code with professional architecture patterns

### Changed
- Architecture: SimpleIndexer = orchestration only; ResolutionContext = owns logic; per-language behaviors encapsulated
- Maintains <10ms resolution via memory-mapped symbol cache

## [0.5.3] - 2025-08-22

### Added
- Function call tracking for all language parsers via PR #17
- Automatic detection and storage of function calls during indexing
- Call relationships now tracked alongside existing symbol relationships

### Fixed
- MCP schema validation: Changed non-standard `uint` format to `uint32`
- Python parser: Exclude method calls from function call tracking (only track function calls)
- PHP parser: Exclude method calls from function call tracking (only track function calls)
- Test deduplication for function call relationships from multiple analysis passes

### Changed
- CI workflow: Switched to PR-triggered CI with concurrency control for better resource management

## [0.5.2] - 2025-08-21

### Added
- Language filtering for semantic search in mixed-language codebases
- `lang` parameter for `semantic_search_docs` and `semantic_search_with_context` MCP tools
- Language mappings persistence in `.codanna/index/semantic/languages.json`
- `similarity_score_analysis.sh` script demonstrating score consistency
- File paths with line numbers in JSON output for all retrieve commands
- Unified output schema with zero-cost abstractions (OutputManager)
- Dual format support for all retrieve commands (positional and key:value)

New slash commands:
- /find: Smart semantic search with natural language query optimization
- /deps: Dependency analysis with coupling metrics and refactoring insights

### Fixed
- TypeScript JSDoc extraction for exported functions
- TypeScript parser now correctly finds JSDoc comments above `export function` declarations

### Changed
- Semantic search filters embeddings by language before computing similarity
- Search performance improved in mixed-language projects (up to 75% noise reduction)
- All retrieve commands migrated to OutputManager infrastructure
- Deprecated `impact` command in favor of `analyze_impact` MCP tool

## [0.5.1] - 2025-08-17

### Added
- Comprehensive signature extraction across all language parsers
- Parent context tracking for nested symbols
- PHP Resolution API with namespace resolution and PSR-4 support
- Python Resolution API with LEGB scoping and MRO
- TypeScript type tracking and call graph analysis
- TypeScript re-export and barrel file support

### Fixed
- All scope tests and language behavior doctests
- TypeScript import parsing foundation

## [0.5.0] - Unreleased
_Note: v0.5.0 was an internal milestone, not a public release. Changes were included in v0.5.1._

### Added
- Language registry architecture for modular parser system
- PHP language support with full parser implementation
- TypeScript support with type annotations and interfaces
- Language-agnostic module resolution system

### Changed
- Parser directory reorganization into language-specific subdirectories
- Core systems migrated to registry-based language detection
- ParserFactory integrated with language registry

### Fixed
- Rust symbol extraction for enums, types, and constants
- Inherent methods trait signature handling

## [0.4.0] - 2025-08-13

### Added
- Language registry system for self-registering parsers
- Comprehensive SimpleIndexer refactoring
- Language-specific behavior traits

### Changed
- Major refactor of parsing architecture to support modular languages
- Migration from hard-coded language support to registry pattern

## [0.3.0] - 2025-08-11

### Added
- Unix interface with positional arguments
- JSON output support for all commands
- MCP notifications support
- Optimized CI/CD workflow for rapid development

### Changed
- Improved quick-check workflow for faster feedback

### Performance
- Significant CI pipeline optimization

[0.11.1]: https://github.com/bartolli/codanna/compare/v0.11.0...v0.11.1
[0.11.0]: https://github.com/bartolli/codanna/compare/v0.10.1...v0.11.0
[0.10.1]: https://github.com/bartolli/codanna/compare/v0.10.0...v0.10.1
[0.10.0]: https://github.com/bartolli/codanna/compare/v0.9.23...v0.10.0
[0.9.23]: https://github.com/bartolli/codanna/compare/v0.9.22...v0.9.23
[0.9.22]: https://github.com/bartolli/codanna/compare/v0.9.21...v0.9.22
[0.9.21]: https://github.com/bartolli/codanna/compare/v0.9.20...v0.9.21
[0.9.20]: https://github.com/bartolli/codanna/compare/v0.9.19...v0.9.20
[0.9.19]: https://github.com/bartolli/codanna/compare/v0.9.18...v0.9.19
[0.9.18]: https://github.com/bartolli/codanna/compare/v0.9.17...v0.9.18
[0.9.17]: https://github.com/bartolli/codanna/compare/v0.9.16...v0.9.17
[0.9.16]: https://github.com/bartolli/codanna/compare/v0.9.15...v0.9.16
[0.9.15]: https://github.com/bartolli/codanna/compare/v0.9.14...v0.9.15
[0.9.14]: https://github.com/bartolli/codanna/compare/v0.9.13...v0.9.14
[0.9.13]: https://github.com/bartolli/codanna/compare/v0.9.12...v0.9.13
[0.9.12]: https://github.com/bartolli/codanna/compare/v0.9.11...v0.9.12
[0.9.11]: https://github.com/bartolli/codanna/compare/v0.9.10...v0.9.11
[0.9.10]: https://github.com/bartolli/codanna/compare/v0.9.0...v0.9.10
[0.9.0]: https://github.com/bartolli/codanna/compare/v0.8.9...v0.9.0
[0.8.9]: https://github.com/bartolli/codanna/compare/v0.8.8...v0.8.9
[0.8.8]: https://github.com/bartolli/codanna/compare/v0.8.7...v0.8.8
[0.8.7]: https://github.com/bartolli/codanna/compare/v0.8.6...v0.8.7
[0.8.6]: https://github.com/bartolli/codanna/compare/v0.8.5...v0.8.6
[0.8.5]: https://github.com/bartolli/codanna/compare/v0.8.4...v0.8.5
[0.8.4]: https://github.com/bartolli/codanna/compare/v0.8.3...v0.8.4
[0.8.3]: https://github.com/bartolli/codanna/compare/v0.8.2...v0.8.3
[0.8.2]: https://github.com/bartolli/codanna/compare/v0.8.1...v0.8.2
[0.8.1]: https://github.com/bartolli/codanna/compare/v0.8.0...v0.8.1
[0.8.0]: https://github.com/bartolli/codanna/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/bartolli/codanna/compare/v0.6.9...v0.7.0
[0.6.9]: https://github.com/bartolli/codanna/compare/v0.6.8...v0.6.9
[0.6.8]: https://github.com/bartolli/codanna/compare/v0.6.7...v0.6.8
[0.6.7]: https://github.com/bartolli/codanna/compare/v0.6.6...v0.6.7
[0.6.6]: https://github.com/bartolli/codanna/compare/v0.6.5...v0.6.6
[0.6.5]: https://github.com/bartolli/codanna/compare/v0.6.4...v0.6.5
[0.6.4]: https://github.com/bartolli/codanna/compare/v0.6.3...v0.6.4
[0.6.3]: https://github.com/bartolli/codanna/compare/v0.6.2...v0.6.3
[0.6.2]: https://github.com/bartolli/codanna/compare/v0.6.1...v0.6.2
[0.6.1]: https://github.com/bartolli/codanna/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/bartolli/codanna/compare/v0.5.26...v0.6.0
[0.5.26]: https://github.com/bartolli/codanna/compare/v0.5.25...v0.5.26
[0.5.25]: https://github.com/bartolli/codanna/compare/v0.5.24...v0.5.25
[0.5.24]: https://github.com/bartolli/codanna/compare/v0.5.23...v0.5.24
[0.5.23]: https://github.com/bartolli/codanna/compare/v0.5.22...v0.5.23
[0.5.22]: https://github.com/bartolli/codanna/compare/v0.5.21...v0.5.22
[0.5.21]: https://github.com/bartolli/codanna/compare/v0.5.20...v0.5.21
[0.5.20]: https://github.com/bartolli/codanna/compare/v0.5.19...v0.5.20
[0.5.19]: https://github.com/bartolli/codanna/compare/v0.5.18...v0.5.19
[0.5.18]: https://github.com/bartolli/codanna/compare/v0.5.17...v0.5.18
[0.5.17]: https://github.com/bartolli/codanna/compare/v0.5.16...v0.5.17
[0.5.16]: https://github.com/bartolli/codanna/compare/v0.5.15...v0.5.16
[0.5.15]: https://github.com/bartolli/codanna/compare/v0.5.14...v0.5.15
[0.5.14]: https://github.com/bartolli/codanna/compare/v0.5.13...v0.5.14
[0.5.13]: https://github.com/bartolli/codanna/compare/v0.5.12...v0.5.13
[0.5.12]: https://github.com/bartolli/codanna/compare/v0.5.11...v0.5.12
[0.5.11]: https://github.com/bartolli/codanna/compare/v0.5.9...v0.5.11
[0.5.9]: https://github.com/bartolli/codanna/compare/v0.5.8...v0.5.9
[0.5.8]: https://github.com/bartolli/codanna/compare/v0.5.7...v0.5.8
[0.5.7]: https://github.com/bartolli/codanna/compare/v0.5.6...v0.5.7
[0.5.6]: https://github.com/bartolli/codanna/compare/v0.5.5...v0.5.6
[0.5.5]: https://github.com/bartolli/codanna/compare/v0.5.4...v0.5.5
[0.5.4]: https://github.com/bartolli/codanna/compare/v0.5.3...v0.5.4
[0.5.3]: https://github.com/bartolli/codanna/compare/v0.5.2...v0.5.3
[0.5.2]: https://github.com/bartolli/codanna/compare/v0.5.1...v0.5.2
[0.5.1]: https://github.com/bartolli/codanna/compare/v0.4.0...v0.5.1
[0.4.0]: https://github.com/bartolli/codanna/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/bartolli/codanna/compare/v0.2.0...v0.3.0
