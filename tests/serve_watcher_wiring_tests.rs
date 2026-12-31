//! Mechanical drift guard for the three hand-maintained serve-builder call
//! sites that must wire `FileWatchConfig::startup_catch_up` and
//! `FileWatchConfig::refresh_on_overflow` into `UnifiedWatcherBuilder`.
//!
//! §CDNA.7 anti-pattern row 1 ("update every touch point in the same
//! change") applies here exactly as it does to a new MCP tool or a new
//! language registration: the compiler has no way to notice a missing
//! `.startup_catch_up(...)`/`.refresh_on_overflow(...)` call on one of the
//! three unified-watcher builder chains (`src/cli/commands/serve.rs`,
//! `src/mcp/http_server.rs`, `src/mcp/https_server.rs`) -- each site
//! independently constructs its own `UnifiedWatcher::builder()` chain, so an
//! omission compiles cleanly and only shows up as one serve mode silently
//! never arming the startup catch-up reindex or the overflow-triggered
//! catch-up. This mirrors `tests/binstall_metadata_tests.rs`'s guard over
//! the four hand-maintained binstall `pkg-url`/`bin-dir` literals.

use std::fs;
use std::path::Path;

/// The wiring calls every serve builder site must contain, verbatim.
const REQUIRED_CALLS: [&str; 2] = [
    ".startup_catch_up(config.file_watch.startup_catch_up)",
    ".refresh_on_overflow(config.file_watch.refresh_on_overflow)",
];

/// Source files that build a `UnifiedWatcher` and must wire in both
/// config keys. `--proxy` mode is deliberately excluded: it holds no index
/// (`IndexFacade` is `None`) and starts no watcher, so there is no fourth
/// site.
const WATCHER_BUILDER_SITES: [&str; 3] = [
    "src/cli/commands/serve.rs",
    "src/mcp/http_server.rs",
    "src/mcp/https_server.rs",
];

/// Substrings every serve site must contain, matched loosely because the
/// exact call arguments differ per site (e.g. HTTP wires the hot-reload
/// watcher with `.with_broadcaster(index_watcher_broadcaster)` while stdio
/// uses `.with_broadcaster(broadcaster.clone())`, and each site constructs
/// its own `CancellationToken` binding). Unlike `REQUIRED_CALLS`, these are
/// checked with `contains` rather than an exact literal match.
///
/// The third entry guards a second hand-maintained touch point: every site
/// must call `spawn_startup_gc(...)` once after its first successful
/// facade load (independent of whether the watcher below ends up starting),
/// or that serve mode silently never reclaims stale generations left behind
/// by a prior run at process start.
const REQUIRED_SUBSTRINGS: [&str; 3] = [
    ".with_broadcaster(",
    ".cancellation_token(",
    "spawn_startup_gc(\n        facade.index_layout().clone(),\n        facade.settings().indexing.previous_generation_retention(),\n    )",
];

#[test]
fn all_serve_builder_sites_wire_startup_catch_up_and_refresh_on_overflow() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));

    let missing: Vec<(&str, &str)> = WATCHER_BUILDER_SITES
        .iter()
        .flat_map(|relative_path| {
            let path = manifest_dir.join(relative_path);
            let contents = fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("must be able to read {relative_path}: {e}"));
            REQUIRED_CALLS
                .iter()
                .filter(move |call| !contents.contains(*call))
                .map(move |call| (*relative_path, *call))
        })
        .collect();

    assert!(
        missing.is_empty(),
        "§CDNA.7: every hand-maintained UnifiedWatcher builder call site must \
         wire both `{}` and `{}` in the same change as the config key/builder \
         method it depends on, or that serve mode silently never arms the \
         startup catch-up reindex / overflow-triggered catch-up with no \
         compile-time signal. Missing (file, call): {missing:?}. The complete \
         set of touch points is: {WATCHER_BUILDER_SITES:?}.",
        REQUIRED_CALLS[0],
        REQUIRED_CALLS[1]
    );
}

#[test]
fn all_serve_builder_sites_wire_broadcaster_cancellation_token_and_startup_gc() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));

    let missing: Vec<(&str, &str)> = WATCHER_BUILDER_SITES
        .iter()
        .flat_map(|relative_path| {
            let path = manifest_dir.join(relative_path);
            let contents = fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("must be able to read {relative_path}: {e}"));
            REQUIRED_SUBSTRINGS
                .iter()
                .filter(move |substring| !contents.contains(*substring))
                .map(move |substring| (*relative_path, *substring))
        })
        .collect();

    assert!(
        missing.is_empty(),
        "§CDNA.7: every hand-maintained serve site must wire \
         `{}`, `{}`, and `{}` (checked as substrings since call arguments \
         differ per site), or that serve mode silently never broadcasts \
         hot-reload notifications / never cancels its unified watcher on \
         shutdown / never runs its once-per-startup GC pass, with no \
         compile-time signal. Missing (file, substring): {missing:?}. \
         The complete set of touch points is: {WATCHER_BUILDER_SITES:?}.",
        REQUIRED_SUBSTRINGS[0],
        REQUIRED_SUBSTRINGS[1],
        REQUIRED_SUBSTRINGS[2]
    );
}

/// A server whose file watcher runs without hot-reload keeps writing into a
/// generation that GC may already have deleted.
#[test]
fn test_all_serve_sites_start_hot_reload_with_the_file_watcher() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));

    for relative_path in WATCHER_BUILDER_SITES {
        let contents = fs::read_to_string(manifest_dir.join(relative_path))
            .unwrap_or_else(|e| panic!("must be able to read {relative_path}: {e}"));
        let (before, _) = contents
            .split_once("HotReloadWatcher::new(")
            .unwrap_or_else(|| panic!("{relative_path} must start a HotReloadWatcher"));
        let condition = before
            .lines()
            .rev()
            .find(|line| line.trim_start().starts_with("if "))
            .unwrap_or_default();

        assert_eq!(
            condition.trim(),
            "if watch || config.file_watch.enabled {",
            "{relative_path} must gate hot-reload like the file watcher"
        );
    }
}
