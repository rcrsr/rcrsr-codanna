//! Index generation primitives.
//!
//! Layout contract: generations live under `gen/<id>/` inside the index
//! root, each identified by a [`GenerationId`]. A `current` file at the
//! index root points at the generation directory currently considered
//! active; readers and writers resolve it via [`IndexLayout`] rather than
//! assuming a fixed path. [`markers`] records generation lifecycle state
//! (building/complete) on disk, [`layout`] classifies a generation's
//! [`GenerationState`] and enumerates/validates generation directories, and
//! [`mod@gc`] reclaims generations that are no longer useful.
//!
//! Callers: `IndexPersistence` (`open_build`/`publish`, migration, load),
//! `IndexFacade::new` (recovery), the hot-reload watcher (`current` poll),
//! the unified watcher (replay cut point), and `codanna index
//! --status/--gc/--rollback`.

pub mod gc;
pub mod id;
pub mod layout;
pub mod markers;

pub use gc::{GcSummary, RetentionPolicy, gc, gc_logged, spawn_startup_gc};
pub use id::GenerationId;
pub(crate) use layout::lock_exclusive;
pub use layout::{
    GenerationDiskUsage, GenerationState, IndexLayout, ResolvedGeneration, classify,
    clone_generation, free_space_preflight, generation_disk_usage, generation_size,
    generation_touched_at, list_generations, migrate_flat_layout, resolve_current,
    resolve_current_with_recovery, validate_generation,
};
pub use markers::{Building, Complete, CompleteFileEntry};
