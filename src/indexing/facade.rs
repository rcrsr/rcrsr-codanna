//! IndexFacade - Bridge component wrapping DocumentIndex + Pipeline + SemanticSearch
//!
//! Provides a unified API that matches SimpleIndexer's interface while using Pipeline
//! for indexing and DocumentIndex for queries. This enables gradual migration from
//! SimpleIndexer to the parallel Pipeline architecture.
//!
//! ## Architecture
//!
//! ```text
//! IndexFacade
//!   ├── DocumentIndex (Arc) - All query operations
//!   ├── Pipeline - All mutation/indexing operations
//!   ├── SimpleSemanticSearch (Option<Arc<Mutex>>) - Semantic search
//!   ├── SymbolCache (Option<Arc>) - O(1) symbol lookups
//!   └── indexed_paths (HashSet) - Directory tracking
//! ```
//!
//! ## Usage
//!
//! ```ignore
//! let facade = IndexFacade::new(settings)?;
//! facade.index_directory(&path)?;  // Uses Pipeline
//! let symbols = facade.find_symbols_by_name("main")?;  // Uses DocumentIndex
//! ```

use crate::config::Settings;
use crate::indexing::pipeline::{Pipeline, PipelineConfig};
use crate::semantic::remote::run_async;
use crate::semantic::{
    EmbeddingBackend, EmbeddingPool, RemoteEmbedder, SemanticSearchError, SimpleSemanticSearch,
};
use crate::storage::generation::layout::unix_millis_now;
#[cfg(test)]
use crate::storage::generation::resolve_current;
use crate::storage::generation::{
    Complete, migrate_flat_layout, resolve_current_with_recovery, validate_generation,
};
use crate::storage::{
    BuildFacade, BuildMode, DocumentIndex, EMISSION_SEMANTICS_VERSION, GenerationId, IndexLayout,
    IndexPersistence,
};
use crate::storage::{IndexMetadata, SearchResult};
use crate::symbol::context::{ContextIncludes, SymbolContext, SymbolRelationships};
use crate::{FileId, IndexError, RelationKind, Relationship, Symbol, SymbolId, SymbolKind};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Result type for facade operations
pub type FacadeResult<T> = Result<T, IndexError>;

/// Statistics for indexing operations
#[derive(Debug, Clone, Default)]
pub struct IndexingStats {
    pub files_indexed: usize,
    pub symbols_found: usize,
    pub relationships_resolved: usize,
    /// Files removed by deleted-file cleanup.
    pub files_removed: usize,
    /// Symbols removed by deleted-file cleanup (modified-file cleanup
    /// excluded — those symbols re-add in the same run).
    pub symbols_removed: usize,
}

/// Which persisted semantic-search state [`IndexFacade::attach_persisted_state`]
/// should restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SemanticRestore {
    /// Load the full pre-computed embeddings via [`IndexFacade::load_semantic_search`].
    Embeddings,
    /// Only load the lightweight metadata snapshot (lite/no-semantic mode)
    /// via [`IndexFacade::load_semantic_metadata_snapshot`], without loading embeddings.
    MetadataSnapshotOnly,
}

/// Output verbosity for `index --dry-run`.
///
/// A dedicated enum instead of two more bool parameters on
/// `index_directory_with_options`: `list_all` and `json` are not independent
/// (`--json` wins over `--list-all`), so a bool pair would admit an
/// unrepresentable/ambiguous combination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DryRunOutput {
    /// Default: human-readable summary, truncated at 5 paths.
    #[default]
    Summary,
    /// `--list-all`: every path, one per line, no truncation.
    ListAll,
    /// `--json`: a JSON array of path strings to stdout, nothing else.
    Json,
}

/// Statistics for sync operations
#[derive(Debug, Clone, Default)]
pub struct SyncStats {
    pub added_dirs: usize,
    pub removed_dirs: usize,
    pub files_indexed: usize,
    pub symbols_found: usize,
    pub files_modified: usize,
    pub files_added: usize,
}

impl SyncStats {
    pub fn has_changes(&self) -> bool {
        self.added_dirs > 0
            || self.removed_dirs > 0
            || self.files_modified > 0
            || self.files_added > 0
    }
}

/// IndexFacade - Unified interface for code intelligence operations
///
/// This facade wraps DocumentIndex (for queries) and Pipeline (for indexing),
/// providing an API compatible with SimpleIndexer for gradual migration.
pub struct IndexFacade {
    /// Document storage (Tantivy-based) - used for all queries
    document_index: Arc<DocumentIndex>,

    /// Parallel indexing pipeline - used for mutations
    pipeline: Pipeline,

    /// Optional semantic search for doc comment embeddings
    semantic_search: Option<Arc<Mutex<SimpleSemanticSearch>>>,

    /// Optional embedding pool for parallel embedding generation
    embedding_pool: Option<Arc<EmbeddingBackend>>,

    /// Configuration
    settings: Arc<Settings>,

    /// Tracked indexed directories (canonicalized paths)
    indexed_paths: HashSet<PathBuf>,

    /// Filesystem layout for the index generations this facade's root owns.
    layout: IndexLayout,

    /// The generation this facade currently reads/writes.
    generation: GenerationId,

    /// Set to true when load_semantic_search fails with DimensionMismatch so
    /// hot-reload and other callers do not retry on every reload cycle.
    semantic_incompatible: bool,

    /// Persisted semantic metadata for status/reporting when semantic search
    /// is not loaded into memory (for example, lite facade loads).
    semantic_metadata_snapshot: Option<crate::semantic::SemanticMetadata>,

    /// Serializes full-reindex runs through [`reindex_locked`]. Only one
    /// `reindex_locked` invocation may hold this facade's Phase 2 off-lock
    /// walk at a time; a losing caller is rejected (see
    /// [`IndexError::ReindexInProgress`]) rather than queued.
    ///
    /// Invariant: any code that replaces an `IndexFacade` held in a shared
    /// `Arc<RwLock<IndexFacade>>` (e.g. hot-reload swapping in a freshly
    /// loaded facade) MUST carry this gate across into the replacement via
    /// [`IndexFacade::adopt_reindex_gate`] before assigning it, or an
    /// in-flight `reindex_locked` permit held against the outgoing facade
    /// silently stops gating callers that read the handle after the swap.
    reindex_gate: Arc<tokio::sync::Semaphore>,

    /// The generation `current` was rolled back from at startup, when
    /// [`IndexFacade::new`]'s load path had to recover from a damaged or
    /// missing/torn `current` pointer. `None` on a clean load. Populated
    /// only by the startup load path in [`Self::new`] -- mid-run
    /// hot-reloads/`swap_in` leave this field unchanged.
    recovered_from: Option<GenerationId>,
}

/// Pure decision logic for [`IndexFacade::wants_semantic_search`], kept
/// free of `IndexFacade` so it can be unit tested without constructing one.
///
/// Semantic search should be enabled when either the operation needs it
/// and config allows it, or the source build already has it (carry
/// forward) -- and only when the target doesn't already have it and isn't
/// marked incompatible.
fn semantic_enable_decision(
    config_enabled: bool,
    needs: bool,
    source_has: bool,
    target_has: bool,
    target_incompatible: bool,
) -> bool {
    ((needs && config_enabled) || source_has) && !target_has && !target_incompatible
}

impl IndexFacade {
    /// Derive the [`IndexLayout`] root from `settings`: `workspace_root`
    /// joined with `index_path` when a workspace root is configured, else
    /// `index_path` as-is. Shared by [`Self::new`] and
    /// [`Self::from_components`]'s callers so this derivation lives in
    /// exactly one place.
    fn resolve_layout(settings: &Settings) -> IndexLayout {
        let index_base = if let Some(ref workspace_root) = settings.workspace_root {
            workspace_root.join(&settings.index_path)
        } else {
            settings.index_path.clone()
        };
        IndexLayout::new(index_base)
    }

    /// Build the pipeline for generation `id`, pointing its semantic store
    /// at `layout.semantic_dir(id)` rather than at a path derived from
    /// `settings.index_path`.
    fn pipeline_for(settings: &Arc<Settings>, layout: &IndexLayout, id: &GenerationId) -> Pipeline {
        Pipeline::with_semantic_dir(
            settings.clone(),
            PipelineConfig::from_settings(settings),
            layout.semantic_dir(id),
        )
    }

    /// Create a new IndexFacade with the given settings.
    ///
    /// Resolves the index layout from `settings`, migrates a legacy flat
    /// (pre-generations) layout if one is found, then either opens the
    /// resolved `current` generation or -- when the root is brand new and no
    /// generation resolves -- bootstraps a fresh empty one.
    pub fn new(settings: Arc<Settings>) -> FacadeResult<Self> {
        let layout = Self::resolve_layout(&settings);
        migrate_flat_layout(&layout)?;

        match resolve_current_with_recovery(&layout)? {
            Some(resolved) => {
                let mut facade = Self::open(settings, layout, resolved.id)?;
                facade.recovered_from = resolved.recovered_from;
                Ok(facade)
            }
            None => Self::bootstrap_empty_generation(settings, layout),
        }
    }

    /// Open an existing generation `id` under `layout`.
    ///
    /// Opens `DocumentIndex` at `layout.tantivy_dir(&id)`. The caller is
    /// responsible for having already resolved `id` (e.g. via
    /// [`crate::storage::generation::resolve_current`]) -- this does not
    /// itself validate that `id` is `current`, damaged, or in progress.
    pub fn open(
        settings: Arc<Settings>,
        layout: IndexLayout,
        id: GenerationId,
    ) -> FacadeResult<Self> {
        let tantivy_path = layout.tantivy_dir(&id);
        let document_index = Arc::new(DocumentIndex::new(&tantivy_path, &settings)?);
        let pipeline = Self::pipeline_for(&settings, &layout, &id);

        Ok(Self {
            document_index,
            pipeline,
            semantic_search: None,
            embedding_pool: None,
            settings,
            indexed_paths: HashSet::new(),
            layout,
            generation: id,
            semantic_incompatible: false,
            semantic_metadata_snapshot: None,
            reindex_gate: Arc::new(tokio::sync::Semaphore::new(1)),
            recovered_from: None,
        })
    }

    /// Bootstrap a brand-new, empty generation under `layout` when
    /// [`Self::new`] finds nothing to open (a fresh index root).
    ///
    /// Allocates a fresh [`GenerationId`], opens `DocumentIndex` at its
    /// `tantivy/` path (which creates the on-disk Tantivy skeleton),
    /// writes an empty `index.meta` and `COMPLETE` manifest for it, then
    /// publishes it via [`IndexLayout::write_current`].
    ///
    /// Runs under [`IndexLayout::lock_current`], so it cannot overwrite a
    /// generation published while it waited: if `current` names a valid one
    /// by then, that generation is opened instead. No `BUILDING` marker is
    /// written, since every other `current` writer and GC wait on the same
    /// locks.
    fn bootstrap_empty_generation(
        settings: Arc<Settings>,
        layout: IndexLayout,
    ) -> FacadeResult<Self> {
        let lock = layout.lock_current()?;
        // Not `resolve_current`: recovery takes this lock itself.
        if let Some(id) = layout.read_current()?
            && validate_generation(&layout, &id).is_ok()
        {
            return Self::open(settings, layout, id);
        }

        let id = GenerationId::generate();
        let gen_dir = layout.gen_dir(&id);

        let tantivy_path = layout.tantivy_dir(&id);
        let document_index = Arc::new(DocumentIndex::new(&tantivy_path, &settings)?);

        let mut meta = IndexMetadata::new();
        meta.emission_version = Some(EMISSION_SEMANTICS_VERSION);
        meta.save(&gen_dir)?;

        let now = unix_millis_now();
        let complete = Complete {
            id: id.clone(),
            parent: None,
            started_at: now,
            completed_at: now,
            builder_version: env!("CARGO_PKG_VERSION").to_string(),
            symbol_count: 0,
            file_count: 0,
            files: Vec::new(),
        };
        complete.write(&layout)?;

        layout.write_current(&id)?;
        drop(lock);

        let pipeline = Self::pipeline_for(&settings, &layout, &id);

        Ok(Self {
            document_index,
            pipeline,
            semantic_search: None,
            embedding_pool: None,
            settings,
            indexed_paths: HashSet::new(),
            layout,
            generation: id,
            semantic_incompatible: false,
            semantic_metadata_snapshot: None,
            reindex_gate: Arc::new(tokio::sync::Semaphore::new(1)),
            recovered_from: None,
        })
    }

    /// Create facade from existing components (for server integration).
    pub fn from_components(
        document_index: Arc<DocumentIndex>,
        pipeline: Pipeline,
        semantic_search: Option<Arc<Mutex<SimpleSemanticSearch>>>,
        settings: Arc<Settings>,
        layout: IndexLayout,
        generation: GenerationId,
    ) -> Self {
        Self {
            document_index,
            pipeline,
            semantic_search,
            embedding_pool: None,
            settings,
            indexed_paths: HashSet::new(),
            layout,
            generation,
            semantic_incompatible: false,
            semantic_metadata_snapshot: None,
            reindex_gate: Arc::new(tokio::sync::Semaphore::new(1)),
            recovered_from: None,
        }
    }

    /// Get a reference to the underlying DocumentIndex.
    pub fn document_index(&self) -> &Arc<DocumentIndex> {
        &self.document_index
    }

    /// Get a reference to the Pipeline.
    pub fn pipeline(&self) -> &Pipeline {
        &self.pipeline
    }

    /// Get a reference to the settings.
    pub fn settings(&self) -> &Arc<Settings> {
        &self.settings
    }

    /// The directory holding this facade's current generation on disk:
    /// `root/gen/<id>/`.
    pub fn generation_dir(&self) -> PathBuf {
        self.layout.gen_dir(&self.generation)
    }

    /// The semantic-search directory for this facade's current generation:
    /// `root/gen/<id>/semantic`.
    pub fn semantic_dir(&self) -> PathBuf {
        self.layout.semantic_dir(&self.generation)
    }

    /// The generation this facade currently reads/writes.
    pub fn generation_id(&self) -> &GenerationId {
        &self.generation
    }

    /// The generation `current` was rolled back from at startup, when
    /// this facade's load path had to recover from a damaged or
    /// missing/torn `current` pointer. `None` on a clean load, and only
    /// ever populated by the startup path in [`Self::new`] -- a later
    /// hot-reload/`swap_in` does not update this field.
    pub fn recovered_from(&self) -> Option<&GenerationId> {
        self.recovered_from.as_ref()
    }

    /// The filesystem layout for the index generations this facade's root
    /// owns. Used by [`reindex_locked`]'s staged-rebuild branch to derive an
    /// [`IndexPersistence`](crate::storage::IndexPersistence) rooted at the
    /// same place this facade lives, rather than re-deriving the root from
    /// `settings` a second way.
    pub(crate) fn index_layout(&self) -> &IndexLayout {
        &self.layout
    }

    /// Clone the handle to this facade's reindex gate, used by
    /// [`reindex_locked`] to serialize full-reindex runs.
    pub(crate) fn reindex_gate(&self) -> Arc<tokio::sync::Semaphore> {
        Arc::clone(&self.reindex_gate)
    }

    /// Adopt an existing reindex gate, replacing this facade's own.
    ///
    /// Used when a facade wholesale-replaces another facade instance behind
    /// a shared `Arc<RwLock<IndexFacade>>` (e.g. hot-reload), so a permit
    /// held by an in-flight [`reindex_locked`] call against the outgoing
    /// facade continues to gate callers that read the handle after the
    /// swap. Callers MUST read the outgoing facade's gate and call this on
    /// the incoming facade strictly before assigning it into the shared
    /// lock; see the invariant documented on [`IndexFacade::reindex_gate`]
    /// (the field).
    pub(crate) fn adopt_reindex_gate(&mut self, gate: Arc<tokio::sync::Semaphore>) {
        self.reindex_gate = gate;
    }

    /// Swap `new` into a shared `Arc<RwLock<IndexFacade>>`, carrying over the
    /// outgoing facade's reindex gate and re-attaching semantic search if the
    /// incoming facade didn't already load it.
    ///
    /// Callers that replace a facade behind a shared lock (hot-reload,
    /// force-reindex publish) go through this so the gate-adoption-before-
    /// assignment ordering documented on [`Self::reindex_gate`] (the field)
    /// and the post-swap semantic re-attach are done exactly once, in one
    /// place.
    pub(crate) async fn swap_in(
        shared: &Arc<tokio::sync::RwLock<IndexFacade>>,
        new: IndexFacade,
        broadcaster: Option<&crate::mcp::notifications::NotificationBroadcaster>,
    ) {
        let mut guard = shared.write().await;
        Self::swap_in_locked(&mut guard, new, broadcaster);
    }

    /// Swap `new` into an already write-locked facade slot.
    ///
    /// Carries the outgoing facade's reindex gate into the replacement
    /// BEFORE assigning it, so a permit held by an in-flight
    /// `reindex_locked` call is still respected by callers that read the
    /// gate handle after this swap (see the invariant documented on
    /// `IndexFacade::reindex_gate`). Then re-attaches semantic search and
    /// broadcasts `IndexReloaded`. For callers that must hold the write
    /// lock across other work; [`Self::swap_in`] acquires the lock itself.
    pub(crate) fn swap_in_locked(
        guard: &mut tokio::sync::RwLockWriteGuard<'_, IndexFacade>,
        mut new: IndexFacade,
        broadcaster: Option<&crate::mcp::notifications::NotificationBroadcaster>,
    ) {
        new.adopt_reindex_gate(guard.reindex_gate());
        **guard = new;

        // Ensure semantic search stays attached after hot reloads. The
        // incoming facade already carries its own indexed_paths, so no
        // metadata is passed here for a second restore.
        let restored_semantic = guard.attach_persisted_state(SemanticRestore::Embeddings, None);

        let symbol_count = guard.symbol_count();
        let has_semantic = guard.has_semantic_search();
        if restored_semantic {
            let count = guard.semantic_search_embedding_count();
            crate::debug_event!("hot-reload", "restored semantic", "{count} embeddings");
        }
        crate::log_event!("hot-reload", "reloaded", "{symbol_count} symbols");
        crate::debug_event!("hot-reload", "semantic search", "{has_semantic}");

        // Send notification that index was reloaded
        if let Some(broadcaster) = broadcaster {
            broadcaster.send(crate::mcp::notifications::FileChangeEvent::IndexReloaded);
            crate::debug_event!("hot-reload", "broadcast", "IndexReloaded");
        }
    }

    /// Re-attach persisted semantic-search state after opening or reloading
    /// a facade's generation, and optionally restore `indexed_paths` from
    /// `metadata`.
    ///
    /// A semantic-load failure is logged and swallowed rather than
    /// propagated: the text index must stay valid even when semantic search
    /// cannot be restored. Callers pass `metadata: None` when the incoming
    /// facade already carries its own `indexed_paths` (e.g. [`Self::swap_in`]),
    /// to avoid a redundant restore.
    ///
    /// Returns whether embeddings were newly attached in this call, for
    /// callers that log an embedding count.
    pub(crate) fn attach_persisted_state(
        &mut self,
        mode: SemanticRestore,
        metadata: Option<&IndexMetadata>,
    ) -> bool {
        let mut attached = false;

        match mode {
            SemanticRestore::Embeddings => {
                if !self.has_semantic_search() && !self.is_semantic_incompatible() {
                    let semantic_dir = self.semantic_dir();
                    match self.load_semantic_search(&semantic_dir) {
                        Ok(true) => {
                            attached = true;
                            tracing::debug!(
                                target: "semantic",
                                "loaded semantic search embeddings"
                            );
                        }
                        Ok(false) => {
                            tracing::debug!(
                                target: "semantic",
                                "no semantic data found (optional)"
                            );
                        }
                        Err(IndexError::SemanticSearch(
                            SemanticSearchError::DimensionMismatch { ref suggestion, .. },
                        )) => {
                            tracing::error!(
                                target: "semantic",
                                "semantic search disabled — index incompatible: {suggestion}"
                            );
                        }
                        Err(e) => {
                            tracing::warn!(
                                target: "semantic",
                                "failed to load semantic search: {e}"
                            );
                        }
                    }
                }
            }
            SemanticRestore::MetadataSnapshotOnly => {
                let semantic_dir = self.semantic_dir();
                if semantic_dir.join("metadata.json").exists() {
                    match self.load_semantic_metadata_snapshot(&semantic_dir) {
                        Ok(true) => {
                            tracing::debug!(
                                target: "semantic",
                                "loaded semantic metadata snapshot"
                            );
                        }
                        Ok(false) => {}
                        Err(e) => {
                            tracing::warn!(
                                target: "semantic",
                                "failed to load semantic metadata snapshot: {e}"
                            );
                        }
                    }
                }
            }
        }

        if let Some(meta) = metadata
            && let Some(ref stored_paths) = meta.indexed_paths
        {
            self.set_indexed_paths(stored_paths.clone());
            tracing::debug!(
                target: "semantic",
                "restored {} indexed paths from metadata",
                stored_paths.len()
            );
        }

        attached
    }

    // =========================================================================
    // Semantic Search Management
    // =========================================================================

    /// Enable semantic search with the configured model.
    pub fn enable_semantic_search(&mut self) -> FacadeResult<()> {
        let semantic_path = self.semantic_dir();
        std::fs::create_dir_all(&semantic_path)?;

        let backend = build_embedding_backend(&self.settings.semantic_search)?;
        let backend = Arc::new(backend);

        // In remote mode, skip local fastembed init; use new_empty so the
        // SemanticSearch instance carries the correct dimension from the backend.
        let is_remote = self.settings.semantic_search.remote_url.is_some()
            || std::env::var("CODANNA_EMBED_URL").is_ok();
        let semantic = if is_remote {
            SimpleSemanticSearch::new_empty(
                backend.dimensions(),
                &resolve_remote_model_name(&self.settings.semantic_search),
            )
        } else {
            let model = &self.settings.semantic_search.model;
            SimpleSemanticSearch::from_model_name(
                model,
                self.settings.semantic_search.embedding_threads,
            )?
        };

        self.semantic_search = Some(Arc::new(Mutex::new(semantic)));
        self.semantic_metadata_snapshot = self.get_semantic_metadata();
        self.embedding_pool = Some(backend);

        Ok(())
    }

    /// Check if semantic search is enabled.
    pub fn has_semantic_search(&self) -> bool {
        self.semantic_search.is_some()
    }

    /// Returns true if a previous load_semantic_search call failed with
    /// DimensionMismatch, meaning retrying would always fail until re-indexed.
    pub fn is_semantic_incompatible(&self) -> bool {
        self.semantic_incompatible
    }

    /// Decide whether semantic search should be enabled on this facade.
    ///
    /// `needs` is true when the current operation requires semantic search
    /// (e.g. a semantic MCP tool was invoked); `carry_forward_from_source`
    /// is true when a source build already has semantic search enabled and
    /// that state should be preserved on this (target) build.
    pub fn wants_semantic_search(&self, needs: bool, carry_forward_from_source: bool) -> bool {
        semantic_enable_decision(
            self.settings().semantic_search.enabled,
            needs,
            carry_forward_from_source,
            self.has_semantic_search(),
            self.is_semantic_incompatible(),
        )
    }

    /// Save semantic search data to disk.
    pub fn save_semantic_search(&self, path: &Path) -> FacadeResult<()> {
        if let Some(ref semantic) = self.semantic_search {
            let mut sem = semantic.lock().map_err(|_| IndexError::lock_error())?;
            sem.save(path)?;
        }
        Ok(())
    }

    /// Load semantic search data from disk.
    ///
    /// This only loads pre-computed embeddings for querying.
    /// Embedding pool for generating new embeddings is initialized lazily.
    pub fn load_semantic_search(&mut self, path: &Path) -> FacadeResult<bool> {
        if path.join("metadata.json").exists() {
            let is_remote = self.settings.semantic_search.remote_url.is_some()
                || std::env::var("CODANNA_EMBED_URL").is_ok();
            let load_result = if is_remote {
                SimpleSemanticSearch::load_remote(path)
            } else {
                SimpleSemanticSearch::load(path, self.settings.semantic_search.embedding_threads)
            };
            match load_result {
                Ok(semantic) => {
                    // Restore the embedding backend so query-time remote embedding
                    // works immediately without waiting for a lazy reindex call.
                    if self.embedding_pool.is_none() {
                        match build_embedding_backend(&self.settings.semantic_search) {
                            Ok(b) => self.embedding_pool = Some(Arc::new(b)),
                            Err(e) => tracing::warn!("Failed to restore embedding backend: {e}"),
                        }
                    }

                    // Verify dimension and backend kind compatibility.
                    if let Some(ref pool) = self.embedding_pool {
                        let backend_dim = pool.dimensions();
                        let index_dim = semantic.dimensions();

                        if backend_dim != index_dim {
                            self.semantic_incompatible = true;
                            return Err(IndexError::SemanticSearch(
                                SemanticSearchError::DimensionMismatch {
                                    expected: backend_dim,
                                    actual: index_dim,
                                    suggestion: format!(
                                        "Index was built with {index_dim}-dimensional embeddings \
                                         but current backend produces {backend_dim}d. \
                                         Re-index with: codanna index <path> --force"
                                    ),
                                },
                            ));
                        }

                        // Warn when backend kind changed but dimensions happen to match.
                        // Embedding spaces differ between models so similarity scores may
                        // be meaningless. Only a --force re-index can fully fix this.
                        let index_is_remote = semantic.is_remote_index();
                        let backend_is_remote =
                            matches!(pool.as_ref(), EmbeddingBackend::Remote(_));
                        if index_is_remote != backend_is_remote {
                            tracing::warn!(
                                target: "semantic",
                                "Backend kind changed (index={}, current={}). \
                                 Embedding spaces may differ — similarity scores could be inaccurate. \
                                 Re-index with --force to fix.",
                                if index_is_remote { "remote" } else { "local" },
                                if backend_is_remote { "remote" } else { "local" },
                            );
                        }
                    }

                    self.semantic_search = Some(Arc::new(Mutex::new(semantic)));
                    self.semantic_metadata_snapshot = self.get_semantic_metadata();
                    return Ok(true);
                }
                Err(SemanticSearchError::DimensionMismatch {
                    expected,
                    actual,
                    ref suggestion,
                }) => {
                    // Dimension mismatch: index is structurally incompatible with the
                    // current backend. Mark this facade so callers do not retry on every
                    // cycle. The error propagates upward; callers that need the process
                    // to survive (startup, hot-reload) swallow it and continue text-only.
                    // Callers that want to fail fast can treat this Err as fatal.
                    self.semantic_incompatible = true;
                    tracing::error!(
                        target: "semantic",
                        "Semantic index dimension mismatch (expected={expected}, actual={actual}): {suggestion}"
                    );
                    return Err(IndexError::SemanticSearch(
                        SemanticSearchError::DimensionMismatch {
                            expected,
                            actual,
                            suggestion: suggestion.to_string(),
                        },
                    ));
                }
                Err(e) => {
                    // Other errors (missing file, corrupt data) — warn and continue
                    // without semantic search rather than blocking startup.
                    tracing::warn!("Failed to load semantic search, continuing without it: {e}");
                }
            }
        }
        Ok(false)
    }

    /// Load persisted semantic metadata without initializing the semantic backend.
    pub fn load_semantic_metadata_snapshot(&mut self, path: &Path) -> FacadeResult<bool> {
        if !path.join("metadata.json").exists() {
            self.semantic_metadata_snapshot = None;
            return Ok(false);
        }

        let metadata = crate::semantic::SemanticMetadata::load(path)?;
        self.semantic_metadata_snapshot = Some(metadata);
        Ok(true)
    }

    /// Ensure embedding backend is initialized for generating new embeddings.
    ///
    /// Called lazily by methods that need to compute embeddings (reindexing, watcher).
    pub fn ensure_embedding_pool(&mut self) -> FacadeResult<()> {
        if self.embedding_pool.is_some() {
            return Ok(());
        }

        let backend = build_embedding_backend(&self.settings.semantic_search)?;
        self.embedding_pool = Some(Arc::new(backend));
        tracing::debug!("Initialized embedding backend for incremental updates");
        Ok(())
    }

    /// Get semantic search embedding count.
    pub fn semantic_search_embedding_count(&self) -> usize {
        self.semantic_search
            .as_ref()
            .map(|s| s.lock().map(|sem| sem.embedding_count()).unwrap_or(0))
            .or_else(|| {
                self.semantic_metadata_snapshot
                    .as_ref()
                    .map(|m| m.embedding_count)
            })
            .unwrap_or(0)
    }

    /// Get semantic search metadata.
    pub fn get_semantic_metadata(&self) -> Option<crate::semantic::SemanticMetadata> {
        self.semantic_search
            .as_ref()
            .and_then(|s| s.lock().ok().and_then(|sem| sem.metadata().cloned()))
            .or_else(|| self.semantic_metadata_snapshot.clone())
    }

    // =========================================================================
    // Symbol Query Methods (delegate to DocumentIndex)
    // =========================================================================

    /// Find a symbol by name.
    pub fn find_symbol(&self, name: &str) -> Option<SymbolId> {
        self.document_index
            .find_symbols_by_name(name, None)
            .ok()
            .and_then(|symbols| symbols.first().map(|s| s.id))
    }

    /// Find all symbols by name with optional language filter.
    pub fn find_symbols_by_name(&self, name: &str, language_filter: Option<&str>) -> Vec<Symbol> {
        self.document_index
            .find_symbols_by_name(name, language_filter)
            .unwrap_or_default()
    }

    /// Get a symbol by ID.
    pub fn get_symbol(&self, id: SymbolId) -> Option<Symbol> {
        self.document_index.find_symbol_by_id(id).ok().flatten()
    }

    /// Symbol counts by kind and by language in one pass. Both index-info
    /// renderings consume this single assembly; the two maps partition the
    /// same symbol set (languageless legacy rows appear only in kinds).
    pub fn symbol_stats(
        &self,
    ) -> (
        std::collections::BTreeMap<String, usize>,
        std::collections::BTreeMap<String, usize>,
    ) {
        let mut kinds = std::collections::BTreeMap::new();
        let mut languages = std::collections::BTreeMap::new();
        for symbol in self.get_all_symbols() {
            *kinds.entry(format!("{:?}", symbol.kind)).or_insert(0usize) += 1;
            if let Some(lang) = symbol.language_id.as_ref() {
                *languages.entry(lang.as_str().to_string()).or_insert(0usize) += 1;
            }
        }
        (kinds, languages)
    }

    /// Get all symbols, sized by the exact symbol count.
    ///
    /// Returns empty vec on error for SimpleIndexer API compatibility.
    pub fn get_all_symbols(&self) -> Vec<Symbol> {
        let total = match self.document_index.count_symbols() {
            Ok(0) => return Vec::new(),
            Ok(n) => n,
            Err(e) => {
                tracing::warn!(target: "facade", "get_all_symbols count error: {e}");
                return Vec::new();
            }
        };
        self.document_index
            .get_all_symbols(total)
            .unwrap_or_else(|e| {
                tracing::warn!(target: "facade", "get_all_symbols error: {e}");
                Vec::new()
            })
    }

    /// Visit every symbol row once (bulk read; ordering unspecified).
    pub fn for_each_symbol<E: From<crate::storage::StorageError>>(
        &self,
        visit: impl FnMut(Symbol) -> Result<(), E>,
    ) -> Result<(), E> {
        self.document_index.for_each_symbol(visit)
    }

    /// Visit every relationship row once as `(from, to, relationship)`
    /// (bulk read; ordering unspecified).
    pub fn for_each_relationship<E: From<crate::storage::StorageError>>(
        &self,
        visit: impl FnMut(SymbolId, SymbolId, crate::relationship::Relationship) -> Result<(), E>,
    ) -> Result<(), E> {
        self.document_index.for_each_relationship(visit)
    }

    /// Get symbols by file ID.
    ///
    /// Returns empty vec on error for SimpleIndexer API compatibility.
    pub fn get_symbols_by_file(&self, file_id: FileId) -> Vec<Symbol> {
        self.document_index
            .find_symbols_by_file(file_id)
            .unwrap_or_default()
    }

    // =========================================================================
    // Relationship Query Methods (delegate to DocumentIndex)
    // =========================================================================

    /// Get functions called by a symbol.
    pub fn get_called_functions(&self, symbol_id: SymbolId) -> Vec<Symbol> {
        let relationships = self
            .document_index
            .get_relationships_from(symbol_id, RelationKind::Calls)
            .unwrap_or_default();

        let mut symbols = Vec::new();
        for (_, to_id, _) in relationships {
            if let Some(symbol) = self.get_symbol(to_id) {
                symbols.push(symbol);
            }
        }
        symbols
    }

    /// Get functions called by a symbol with metadata.
    pub fn get_called_functions_with_metadata(
        &self,
        symbol_id: SymbolId,
    ) -> Vec<(Symbol, Option<crate::relationship::RelationshipMetadata>)> {
        let relationships = self
            .document_index
            .get_relationships_from(symbol_id, RelationKind::Calls)
            .unwrap_or_default();

        let mut results = Vec::new();
        for (_, to_id, rel) in relationships {
            if let Some(symbol) = self.get_symbol(to_id) {
                results.push((symbol, rel.metadata));
            }
        }
        results
    }

    /// Get functions that call a symbol.
    pub fn get_calling_functions(&self, symbol_id: SymbolId) -> Vec<Symbol> {
        let relationships = self
            .document_index
            .get_relationships_to(symbol_id, RelationKind::Calls)
            .unwrap_or_default();

        let mut symbols = Vec::new();
        for (from_id, _, _) in relationships {
            if let Some(symbol) = self.get_symbol(from_id) {
                symbols.push(symbol);
            }
        }
        symbols
    }

    /// Get functions that call a symbol with metadata.
    pub fn get_calling_functions_with_metadata(
        &self,
        symbol_id: SymbolId,
    ) -> Vec<(Symbol, Option<crate::relationship::RelationshipMetadata>)> {
        let relationships = self
            .document_index
            .get_relationships_to(symbol_id, RelationKind::Calls)
            .unwrap_or_default();

        let mut results = Vec::new();
        for (from_id, _, rel) in relationships {
            if let Some(symbol) = self.get_symbol(from_id) {
                results.push((symbol, rel.metadata));
            }
        }
        results
    }

    /// Get implementations of a trait/interface.
    pub fn get_implementations(&self, trait_id: SymbolId) -> Vec<Symbol> {
        let relationships = self
            .document_index
            .get_relationships_to(trait_id, RelationKind::Implements)
            .unwrap_or_default();

        let mut symbols = Vec::new();
        for (from_id, _, _) in relationships {
            if let Some(symbol) = self.get_symbol(from_id) {
                symbols.push(symbol);
            }
        }
        symbols
    }

    /// Get traits implemented by a type.
    pub fn get_implemented_traits(&self, type_id: SymbolId) -> Vec<Symbol> {
        let relationships = self
            .document_index
            .get_relationships_from(type_id, RelationKind::Implements)
            .unwrap_or_default();

        let mut symbols = Vec::new();
        for (_, to_id, _) in relationships {
            if let Some(symbol) = self.get_symbol(to_id) {
                symbols.push(symbol);
            }
        }
        symbols
    }

    /// Get classes/types extended by a class.
    pub fn get_extends(&self, class_id: SymbolId) -> Vec<Symbol> {
        let relationships = self
            .document_index
            .get_relationships_from(class_id, RelationKind::Extends)
            .unwrap_or_default();

        let mut symbols = Vec::new();
        for (_, to_id, _) in relationships {
            if let Some(symbol) = self.get_symbol(to_id) {
                symbols.push(symbol);
            }
        }
        symbols
    }

    /// Get classes that extend a base class.
    pub fn get_extended_by(&self, base_class_id: SymbolId) -> Vec<Symbol> {
        let relationships = self
            .document_index
            .get_relationships_to(base_class_id, RelationKind::Extends)
            .unwrap_or_default();

        let mut symbols = Vec::new();
        for (from_id, _, _) in relationships {
            if let Some(symbol) = self.get_symbol(from_id) {
                symbols.push(symbol);
            }
        }
        symbols
    }

    /// Get types/symbols used by a symbol.
    pub fn get_uses(&self, symbol_id: SymbolId) -> Vec<Symbol> {
        let relationships = self
            .document_index
            .get_relationships_from(symbol_id, RelationKind::Uses)
            .unwrap_or_default();

        let mut symbols = Vec::new();
        for (_, to_id, _) in relationships {
            if let Some(symbol) = self.get_symbol(to_id) {
                symbols.push(symbol);
            }
        }
        symbols
    }

    /// Get symbols that use a type.
    pub fn get_used_by(&self, type_id: SymbolId) -> Vec<Symbol> {
        let relationships = self
            .document_index
            .get_relationships_to(type_id, RelationKind::Uses)
            .unwrap_or_default();

        let mut symbols = Vec::new();
        for (from_id, _, _) in relationships {
            if let Some(symbol) = self.get_symbol(from_id) {
                symbols.push(symbol);
            }
        }
        symbols
    }

    /// Get relationships for a symbol (by symbol ID).
    pub fn get_relationships_for_symbol(
        &self,
        symbol_id: SymbolId,
    ) -> FacadeResult<Vec<(SymbolId, SymbolId, Relationship)>> {
        let mut all_rels = Vec::new();

        // Get outgoing relationships
        for kind in &[
            RelationKind::Calls,
            RelationKind::Uses,
            RelationKind::Implements,
            RelationKind::Extends,
            RelationKind::Defines,
        ] {
            if let Ok(rels) = self.document_index.get_relationships_from(symbol_id, *kind) {
                all_rels.extend(rels);
            }
        }

        // Get incoming relationships
        for kind in &[
            RelationKind::Calls,
            RelationKind::Uses,
            RelationKind::Implements,
            RelationKind::Extends,
        ] {
            if let Ok(rels) = self.document_index.get_relationships_to(symbol_id, *kind) {
                all_rels.extend(rels);
            }
        }

        Ok(all_rels)
    }

    // =========================================================================
    // Complex Query Methods (facade-level orchestration)
    // =========================================================================

    /// Get symbol context with configurable relationship inclusion.
    pub fn get_symbol_context(
        &self,
        symbol_id: SymbolId,
        include: ContextIncludes,
    ) -> Option<SymbolContext> {
        let symbol = self.get_symbol(symbol_id)?;
        let file_path = self
            .document_index
            .get_file_path(symbol.file_id)
            .ok()
            .flatten()
            .map(|p| self.document_index.to_portable_file_path(&p).unwrap_or(p))
            .unwrap_or_else(|| symbol.file_path.to_string());

        let mut relationships = SymbolRelationships::default();

        if include.contains(ContextIncludes::IMPLEMENTATIONS) {
            let impls = self.get_implementations(symbol_id);
            if !impls.is_empty() {
                relationships.implemented_by = Some(impls);
            }
            // Also get what this type implements
            let implemented = self.get_implemented_traits(symbol_id);
            if !implemented.is_empty() {
                relationships.implements = Some(implemented);
            }
        }

        if include.contains(ContextIncludes::DEFINITIONS)
            && let Ok(rels) = self
                .document_index
                .get_relationships_from(symbol_id, RelationKind::Defines)
        {
            let defines: Vec<Symbol> = rels
                .iter()
                .filter_map(|(_, to_id, _)| self.get_symbol(*to_id))
                .collect();
            if !defines.is_empty() {
                relationships.defines = Some(defines);
            }
        }

        if include.contains(ContextIncludes::CALLS) {
            let calls = self.get_called_functions_with_metadata(symbol_id);
            if !calls.is_empty() {
                relationships.calls = Some(calls);
            }
        }

        if include.contains(ContextIncludes::CALLERS) {
            let callers = self.get_calling_functions_with_metadata(symbol_id);
            if !callers.is_empty() {
                relationships.called_by = Some(callers);
            }
        }

        if include.contains(ContextIncludes::EXTENDS) {
            let extends = self.get_extends(symbol_id);
            if !extends.is_empty() {
                relationships.extends = Some(extends);
            }
            let extended_by = self.get_extended_by(symbol_id);
            if !extended_by.is_empty() {
                relationships.extended_by = Some(extended_by);
            }
        }

        if include.contains(ContextIncludes::USES) {
            let uses = self.get_uses(symbol_id);
            if !uses.is_empty() {
                relationships.uses = Some(uses);
            }
            let used_by = self.get_used_by(symbol_id);
            if !used_by.is_empty() {
                relationships.used_by = Some(used_by);
            }
        }

        Some(SymbolContext {
            symbol,
            file_path,
            relationships,
        })
    }

    /// Get dependencies (what a symbol depends on).
    pub fn get_dependencies(&self, symbol_id: SymbolId) -> HashMap<RelationKind, Vec<Symbol>> {
        let mut deps: HashMap<RelationKind, Vec<Symbol>> = HashMap::new();

        for kind in &[
            RelationKind::Calls,
            RelationKind::Uses,
            RelationKind::Implements,
            RelationKind::Defines,
        ] {
            let rels = self
                .document_index
                .get_relationships_from(symbol_id, *kind)
                .unwrap_or_default();
            let symbols: Vec<Symbol> = rels
                .iter()
                .filter_map(|(_, to_id, _)| self.get_symbol(*to_id))
                .collect();
            if !symbols.is_empty() {
                deps.insert(*kind, symbols);
            }
        }

        deps
    }

    /// Get dependents (what depends on a symbol).
    pub fn get_dependents(&self, symbol_id: SymbolId) -> HashMap<RelationKind, Vec<Symbol>> {
        let mut deps: HashMap<RelationKind, Vec<Symbol>> = HashMap::new();

        for kind in &[
            RelationKind::Calls,
            RelationKind::Uses,
            RelationKind::Implements,
        ] {
            let rels = self
                .document_index
                .get_relationships_to(symbol_id, *kind)
                .unwrap_or_default();
            let symbols: Vec<Symbol> = rels
                .iter()
                .filter_map(|(from_id, _, _)| self.get_symbol(*from_id))
                .collect();
            if !symbols.is_empty() {
                deps.insert(*kind, symbols);
            }
        }

        deps
    }

    /// Get impact radius (BFS traversal of dependents).
    pub fn get_impact_radius(
        &self,
        symbol_id: SymbolId,
        max_depth: Option<usize>,
    ) -> Vec<SymbolId> {
        let max_depth = max_depth.unwrap_or(2);
        let mut visited = HashSet::new();
        let mut queue = std::collections::VecDeque::new();

        queue.push_back((symbol_id, 0usize));
        visited.insert(symbol_id);

        while let Some((current_id, depth)) = queue.pop_front() {
            if depth >= max_depth {
                continue;
            }

            // Get dependents via Calls, Uses, Implements, Extends
            for kind in &[
                RelationKind::Calls,
                RelationKind::Uses,
                RelationKind::Implements,
                RelationKind::Extends,
            ] {
                if let Ok(rels) = self.document_index.get_relationships_to(current_id, *kind) {
                    for (from_id, _, _) in rels {
                        if visited.insert(from_id) {
                            queue.push_back((from_id, depth + 1));
                        }
                    }
                }
            }
        }

        // Remove the initial symbol from results
        visited.remove(&symbol_id);
        visited.into_iter().collect()
    }

    // =========================================================================
    // Search Methods
    // =========================================================================

    /// Full-text search for symbols.
    pub fn search(
        &self,
        query: &str,
        limit: usize,
        kind_filter: Option<SymbolKind>,
        module_filter: Option<&str>,
        language_filter: Option<&str>,
    ) -> FacadeResult<Vec<SearchResult>> {
        self.document_index
            .search(query, limit, kind_filter, module_filter, language_filter)
            .map_err(Into::into)
    }

    /// Semantic search using doc comment embeddings.
    pub fn semantic_search_docs(
        &self,
        query: &str,
        limit: usize,
    ) -> FacadeResult<Vec<(Symbol, f32)>> {
        self.semantic_search_docs_with_language(query, limit, None)
    }

    /// Semantic search with language filter.
    pub fn semantic_search_docs_with_language(
        &self,
        query: &str,
        limit: usize,
        language_filter: Option<&str>,
    ) -> FacadeResult<Vec<(Symbol, f32)>> {
        let semantic = self
            .semantic_search
            .as_ref()
            .ok_or(IndexError::SemanticSearchNotEnabled)?;

        let sem = semantic.lock().map_err(|_| IndexError::lock_error())?;

        // When the semantic search has no local model (built with remote embeddings),
        // generate the query vector via the embedding backend regardless of whether
        // the backend is currently remote or local — the pool just needs to produce
        // a vector of the right dimension.
        let results = if sem.has_local_model() {
            sem.search_with_language(query, limit, language_filter)?
        } else {
            let pool = self.embedding_pool.as_ref().ok_or_else(|| {
                IndexError::General(
                    "Remote-mode index requires an embedding backend for queries. \
                     Set CODANNA_EMBED_URL or re-index with a local model."
                        .to_string(),
                )
            })?;
            let query_vec = pool.embed_one(query)?;
            sem.search_with_embedding_and_language(&query_vec, limit, language_filter)?
        };

        let mut symbols = Vec::new();
        for (symbol_id, score) in results {
            if let Some(symbol) = self.get_symbol(symbol_id) {
                symbols.push((symbol, score));
            }
        }

        Ok(symbols)
    }

    /// Semantic search with score threshold.
    pub fn semantic_search_docs_with_threshold(
        &self,
        query: &str,
        limit: usize,
        threshold: f32,
    ) -> FacadeResult<Vec<(Symbol, f32)>> {
        self.semantic_search_docs_with_threshold_and_language(query, limit, threshold, None)
    }

    /// Semantic search with threshold and language filter.
    pub fn semantic_search_docs_with_threshold_and_language(
        &self,
        query: &str,
        limit: usize,
        threshold: f32,
        language_filter: Option<&str>,
    ) -> FacadeResult<Vec<(Symbol, f32)>> {
        let results = self.semantic_search_docs_with_language(query, limit, language_filter)?;

        Ok(results
            .into_iter()
            .filter(|(_, score)| *score >= threshold)
            .collect())
    }

    // =========================================================================
    // File Operations
    // =========================================================================

    /// Get file ID for a path.
    pub fn get_file_id_for_path(&self, path: &str) -> Option<FileId> {
        self.document_index
            .get_file_info(path)
            .ok()
            .flatten()
            .map(|(id, _, _)| id)
    }

    /// Get file path for a FileId, in the emitted contract shape.
    ///
    /// Returns None on error for SimpleIndexer API compatibility.
    pub fn get_file_path(&self, file_id: FileId) -> Option<String> {
        self.document_index
            .get_file_path(file_id)
            .ok()
            .flatten()
            .map(|p| self.document_index.to_portable_file_path(&p).unwrap_or(p))
    }

    /// Get the stored content hash for a file path.
    ///
    /// Delegates to `DocumentIndex::get_file_info`. Returns None on error or
    /// if the path has no indexed file-info entry, for SimpleIndexer API
    /// compatibility.
    pub fn get_file_hash_for_path(&self, path: &str) -> Option<String> {
        self.document_index
            .get_file_info(path)
            .ok()
            .flatten()
            .map(|(_, hash, _)| hash)
    }

    /// Get all indexed file paths.
    pub fn get_all_indexed_paths(&self) -> Vec<PathBuf> {
        self.document_index
            .get_all_indexed_paths()
            .unwrap_or_default()
    }

    // =========================================================================
    // Statistics Methods
    // =========================================================================

    /// Get the number of indexed symbols.
    pub fn symbol_count(&self) -> usize {
        self.document_index.count_symbols().unwrap_or(0)
    }

    /// Get the number of indexed files.
    pub fn file_count(&self) -> u32 {
        self.document_index.count_files().unwrap_or(0) as u32
    }

    /// Get the number of relationships.
    pub fn relationship_count(&self) -> usize {
        self.document_index.count_relationships().unwrap_or(0)
    }

    /// Get total Tantivy document count.
    pub fn document_count(&self) -> FacadeResult<u64> {
        self.document_index.document_count().map_err(Into::into)
    }

    // =========================================================================
    // Directory Tracking
    // =========================================================================

    /// Add a directory to tracked indexed paths.
    pub fn add_indexed_path(&mut self, dir_path: &Path) {
        if let Ok(canonical) = dir_path.canonicalize() {
            // Skip if already covered by an existing parent directory
            let already_covered = self
                .indexed_paths
                .iter()
                .any(|p| canonical.starts_with(p) && canonical != *p);
            if already_covered {
                return;
            }

            // Remove any child paths that would be covered by this directory
            self.indexed_paths
                .retain(|p| !p.starts_with(&canonical) || *p == canonical);
            self.indexed_paths.insert(canonical);
        } else {
            self.indexed_paths.insert(dir_path.to_path_buf());
        }
    }

    /// Get tracked indexed paths.
    pub fn get_indexed_paths(&self) -> &HashSet<PathBuf> {
        &self.indexed_paths
    }

    /// Update indexed paths from a vector.
    pub fn set_indexed_paths(&mut self, paths: Vec<PathBuf>) {
        self.indexed_paths = paths.into_iter().collect();
    }

    // =========================================================================
    // Mutation Methods (delegate to Pipeline)
    // =========================================================================

    /// File records key off path text: an uncanonical root or file path
    /// (`./src`, `x/../x`) addresses a key space disjoint from the
    /// registered indexed_paths walks, re-indexing every file as new and
    /// doubling the index. Normalize every externally-supplied path once,
    /// here; nonexistent paths pass through raw so callers keep their
    /// error reporting.
    fn canonical_or_raw(path: &std::path::Path) -> std::path::PathBuf {
        path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
    }

    /// Canonical form of a set of indexed-path roots, for comparing
    /// `settings.toml`'s raw `indexed_paths` against the canonical paths
    /// stored in `index.meta`. Raw `PathBuf` equality reads `"."` and the
    /// absolute workspace path as different roots, so every start saw a
    /// "new" root and re-indexed it. Nonexistent paths pass through raw.
    pub fn canonical_path_set<'a>(
        paths: impl IntoIterator<Item = &'a PathBuf>,
    ) -> HashSet<PathBuf> {
        paths
            .into_iter()
            .map(|p| Self::canonical_or_raw(p))
            .collect()
    }

    /// Whether `sync_with_config` would act on these canonical root sets:
    /// it indexes added roots only when they are existing directories and
    /// always drops removed roots. Callers gate on this so an idle guard
    /// means a no-op sync (a configured-but-missing root never triggers one).
    pub fn indexed_paths_need_sync(stored: &HashSet<PathBuf>, config: &HashSet<PathBuf>) -> bool {
        config.difference(stored).any(|p| p.is_dir()) || stored.difference(config).next().is_some()
    }

    /// Files the index walk would discover under `scope`.
    ///
    /// Decided by the same walker `index_directory` uses, rooted at the
    /// OWNING registered indexed path -- so .gitignore/.codannaignore
    /// chains, the dot-file skip, and enabled-extension filters apply
    /// exactly as the batch walk applies them, including to scopes
    /// inside ignored directories. Empty when no registered root
    /// contains `scope`.
    ///
    /// Fork divergence from upstream: upstream's `FileWalker::walk`
    /// returns a bare iterator, so this method returns `Vec<PathBuf>`
    /// unconditionally. This fork's `FileWalker::walk` is fallible
    /// (§RS.3.4), so a walk failure here must be surfaced rather than
    /// silently degraded to an empty result -- an empty result reads
    /// identically to "nothing under scope" and would let a caller like
    /// the watcher register zero watches without any signal that
    /// anything went wrong.
    pub fn discoverable_files(&self, scope: &std::path::Path) -> crate::IndexResult<Vec<PathBuf>> {
        let scope = Self::canonical_or_raw(scope);
        let Some(root) = self
            .settings
            .indexed_paths_cache
            .iter()
            .filter(|r| scope.starts_with(r))
            .max_by_key(|r| r.as_os_str().len())
        else {
            return Ok(Vec::new());
        };
        Ok(
            crate::indexing::walker::FileWalker::new(Arc::clone(&self.settings))
                .walk(root)?
                .filter(|p| p.starts_with(&scope))
                .collect(),
        )
    }

    /// Directories the index walk would traverse under `scope`, with the
    /// same root-anchored ignore chains as [`Self::discoverable_files`].
    /// Feeds watch registration for created directories.
    ///
    /// See [`Self::discoverable_files`] for why this returns
    /// `IndexResult<Vec<PathBuf>>` rather than upstream's bare
    /// `Vec<PathBuf>`.
    pub fn discoverable_dirs(&self, scope: &std::path::Path) -> crate::IndexResult<Vec<PathBuf>> {
        let scope = Self::canonical_or_raw(scope);
        let Some(root) = self
            .settings
            .indexed_paths_cache
            .iter()
            .filter(|r| scope.starts_with(r))
            .max_by_key(|r| r.as_os_str().len())
        else {
            return Ok(Vec::new());
        };
        Ok(
            crate::indexing::walker::FileWalker::new(Arc::clone(&self.settings))
                .walk_dirs(root)?
                .filter(|p| p.starts_with(&scope))
                .collect(),
        )
    }

    /// The owning registered indexed root for `scope`, if any -- the same
    /// resolution [`Self::discoverable_files`]/[`Self::discoverable_dirs`]
    /// use, factored out so a caller (e.g. the watcher) can look this up
    /// under a short lock and then run the actual walk afterward, off the
    /// lock. `settings.indexed_paths_cache` lookup and `canonicalize()` are
    /// both cheap (no directory traversal), unlike the walk itself.
    ///
    /// Returns the canonicalized `scope` alongside the matched root.
    pub fn discoverable_scope_root(
        &self,
        scope: &std::path::Path,
    ) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
        let scope = Self::canonical_or_raw(scope);
        let root = self
            .settings
            .indexed_paths_cache
            .iter()
            .filter(|r| scope.starts_with(r))
            .max_by_key(|r| r.as_os_str().len())?
            .clone();
        Some((scope, root))
    }

    /// Both the directories and files [`Self::discoverable_dirs`] and
    /// [`Self::discoverable_files`] would each report under `scopes`, from a
    /// single filesystem walk (see
    /// [`crate::indexing::walker::FileWalker::walk_dirs_and_files`]).
    /// Takes `settings`/`root`/`scopes` directly (rather than `&self`) so the
    /// walk itself can run outside any facade lock -- see
    /// [`Self::discoverable_scope_root`] for computing the arguments under a
    /// short lock beforehand.
    ///
    /// `scopes` lets one root walk serve a coalesced burst of
    /// created-directory scopes (the watcher's created-directory debounce):
    /// rather than one full-root walk per created directory, the caller
    /// collects every settled scope for a root over the debounce window and
    /// filters this single walk's results against all of them at once.
    pub fn discoverable_entries_for(
        settings: &Arc<Settings>,
        root: &std::path::Path,
        scopes: &[PathBuf],
    ) -> crate::IndexResult<(Vec<PathBuf>, Vec<PathBuf>)> {
        if scopes.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }

        let (dirs, files) = crate::indexing::walker::FileWalker::new(Arc::clone(settings))
            .walk_dirs_and_files(root)?;

        // Fast path: a single scope (the common case) needs no `any()` over
        // a one-element slice for every discovered path.
        if let [scope] = scopes {
            return Ok((
                dirs.into_iter().filter(|p| p.starts_with(scope)).collect(),
                files.into_iter().filter(|p| p.starts_with(scope)).collect(),
            ));
        }

        Ok((
            dirs.into_iter()
                .filter(|p| scopes.iter().any(|s| p.starts_with(s)))
                .collect(),
            files
                .into_iter()
                .filter(|p| scopes.iter().any(|s| p.starts_with(s)))
                .collect(),
        ))
    }

    /// Index a single file, returning `Cached` when its content hash is unchanged.
    pub fn index_file(
        &mut self,
        path: impl AsRef<std::path::Path>,
    ) -> crate::IndexResult<crate::IndexingResult> {
        let path = &Self::canonical_or_raw(path.as_ref());
        if self.has_semantic_search()
            && let Err(e) = self.ensure_embedding_pool()
        {
            tracing::warn!("Failed to initialize embedding pool: {e}");
        }
        let stats = self.pipeline.index_file_single(
            path,
            Arc::clone(&self.document_index),
            self.semantic_search.clone(),
            self.embedding_pool.clone(),
        )?;

        if stats.cached {
            Ok(crate::IndexingResult::Cached(stats.file_id))
        } else {
            Ok(crate::IndexingResult::Indexed(stats.file_id))
        }
    }

    /// Index a single file with optional force re-indexing.
    ///
    /// When `force` is true, removes the file first to ensure a fresh re-index.
    pub fn index_file_with_force(
        &mut self,
        path: impl AsRef<std::path::Path>,
        force: bool,
    ) -> crate::IndexResult<crate::IndexingResult> {
        let path = path.as_ref();

        if force {
            // Remove first to force re-index. Not-indexed files return Ok,
            // so any error here is a real cleanup failure and must not be
            // masked: swallowing it desyncs the semantic store from Tantivy.
            self.remove_file(path)?;
        }

        self.index_file(path)
    }

    /// Whether the index walk's symlink rules admit `path`, an absolute
    /// path reported by the watcher rather than found by a walk.
    ///
    /// # Errors
    ///
    /// Returns an error when the symlink containment root cannot be resolved.
    pub(crate) fn admits_watched_path(&self, path: &Path) -> crate::IndexResult<bool> {
        let walk_root = self
            .settings
            .indexed_paths_cache
            .iter()
            .map(PathBuf::as_path)
            .filter(|root| path.starts_with(root))
            .max_by_key(|root| root.as_os_str().len())
            // A file indexed by name outside every registered root.
            .or_else(|| {
                self.settings
                    .workspace_root
                    .as_deref()
                    .filter(|root| path.starts_with(root))
            })
            .or_else(|| path.parent())
            .unwrap_or(path);
        crate::indexing::walk_config::admits_links(&self.settings, walk_root, path)
    }

    /// Remove the rows stored under exactly `stored_path`, without
    /// canonicalizing it: once a path has become a symlink, resolving it
    /// names the target instead of the file that was indexed.
    pub(crate) fn remove_indexed_file(&mut self, stored_path: &Path) -> crate::IndexResult<()> {
        self.cleanup_stage()
            .cleanup_files(&[stored_path.to_path_buf()])?;
        Ok(())
    }

    /// Remove a file from the index.
    ///
    /// Uses the Pipeline's cleanup stage to remove symbols and embeddings.
    pub fn remove_file(&mut self, path: impl AsRef<std::path::Path>) -> crate::IndexResult<()> {
        let path = &Self::canonical_or_raw(path.as_ref());
        self.cleanup_stage()
            .cleanup_files(std::slice::from_ref(path))?;
        Ok(())
    }

    /// Cleanup stage over this facade's index, with the semantic store
    /// attached when semantic search is active.
    fn cleanup_stage(&self) -> crate::indexing::pipeline::stages::CleanupStage {
        use crate::indexing::pipeline::stages::CleanupStage;
        let semantic_path = self.semantic_dir();
        let stage = CleanupStage::new(Arc::clone(&self.document_index), &semantic_path);
        match self.semantic_search {
            Some(ref sem) => stage.with_semantic(Arc::clone(sem)),
            None => stage,
        }
    }

    /// Index a directory using the parallel pipeline.
    ///
    /// This is the primary indexing entry point using Pipeline.
    pub fn index_directory(&mut self, path: &Path, force: bool) -> FacadeResult<IndexingStats> {
        let path = &Self::canonical_or_raw(path);
        if self.has_semantic_search()
            && let Err(e) = self.ensure_embedding_pool()
        {
            tracing::warn!("Failed to initialize embedding pool: {e}");
        }
        let stats = self.pipeline.index_incremental(
            path,
            Arc::clone(&self.document_index),
            self.semantic_search.clone(),
            self.embedding_pool.clone(),
            force,
        )?;

        // Update tracked paths
        self.add_indexed_path(path);

        Ok(IndexingStats {
            files_indexed: stats.new_files
                + stats.modified_files
                + stats.renamed_files
                + stats.invalidated_caller_files,
            symbols_found: stats.index_stats.symbols_found,
            relationships_resolved: stats.phase2_stats.defines_resolved
                + stats.phase2_stats.calls_resolved
                + stats.phase2_stats.other_resolved,
            files_removed: stats.deleted_files,
            symbols_removed: stats.deleted_symbols,
        })
    }

    /// `index_directory` with resolution deferred into `pending`.
    ///
    /// For per-root loops that must keep warn-and-continue semantics
    /// (serve batch sync, watcher config handler, MCP reindex): call
    /// this per root, then `resolve_deferred` once so cross-root
    /// imports bind regardless of loop order. `relationships_resolved`
    /// in the returned stats is 0 by construction.
    pub fn index_directory_deferred(
        &mut self,
        path: &Path,
        force: bool,
        pending: &mut crate::indexing::pipeline::PendingResolution,
    ) -> FacadeResult<IndexingStats> {
        let path = &Self::canonical_or_raw(path);
        if self.has_semantic_search()
            && let Err(e) = self.ensure_embedding_pool()
        {
            tracing::warn!("Failed to initialize embedding pool: {e}");
        }
        let stats = self.pipeline.index_incremental_deferred(
            path,
            Arc::clone(&self.document_index),
            self.semantic_search.clone(),
            self.embedding_pool.clone(),
            force,
            false,
            0,
            pending,
        )?;

        // Update tracked paths
        self.add_indexed_path(path);

        Ok(IndexingStats {
            files_indexed: stats.new_files
                + stats.modified_files
                + stats.renamed_files
                + stats.invalidated_caller_files,
            symbols_found: stats.index_stats.symbols_found,
            relationships_resolved: 0,
            files_removed: stats.deleted_files,
            symbols_removed: stats.deleted_symbols,
        })
    }

    /// Resolve everything accumulated by `index_directory_deferred` calls.
    ///
    /// Borrows `pending`: after an `Err` for which
    /// `IndexError::is_writer_unavailable` holds, nothing was written and
    /// the same value may be passed again.
    pub fn resolve_deferred(
        &mut self,
        pending: &crate::indexing::pipeline::PendingResolution,
    ) -> FacadeResult<()> {
        self.pipeline.resolve_pending(
            pending,
            Arc::clone(&self.document_index),
            self.semantic_search.clone(),
            false,
        )?;
        Ok(())
    }

    /// Index a directory with advanced options.
    ///
    /// Provides options for progress reporting, dry-run mode, force re-indexing,
    /// and limiting the number of files.
    pub fn index_directory_with_options(
        &mut self,
        dir: impl AsRef<Path>,
        progress: bool,
        dry_run: bool,
        force: bool,
        max_files: Option<usize>,
        dry_run_output: DryRunOutput,
    ) -> crate::IndexResult<crate::indexing::progress::IndexStats> {
        let dirs = [dir.as_ref().to_path_buf()];
        let mut stats = self.index_directories_with_options(
            &dirs,
            progress,
            dry_run,
            force,
            max_files,
            dry_run_output,
        )?;
        Ok(stats.pop().unwrap_or_default())
    }

    /// Index multiple directories as one run: Phase 1 walks each root in
    /// order, resolution runs once after the last root so cross-root
    /// imports bind regardless of registration order. Returns per-root
    /// stats aligned with `dirs`.
    pub fn index_directories_with_options(
        &mut self,
        dirs: &[PathBuf],
        progress: bool,
        dry_run: bool,
        force: bool,
        max_files: Option<usize>,
        dry_run_output: DryRunOutput,
    ) -> crate::IndexResult<Vec<crate::indexing::progress::IndexStats>> {
        use crate::indexing::FileWalker;
        use crate::indexing::pipeline::PendingResolution;
        use crate::indexing::progress::IndexStats;

        let mut pending = PendingResolution::default();
        let mut all_stats = Vec::with_capacity(dirs.len());
        // Accumulated across every `dir` so a multi-root `--dry-run --json`
        // invocation emits one parseable top-level array instead of N
        // concatenated arrays (one per directory).
        let mut json_dry_run_paths: Vec<String> = Vec::new();

        for dir in dirs {
            let dir = &Self::canonical_or_raw(dir);
            let walker = FileWalker::new(Arc::clone(&self.settings));
            let files: Vec<_> = walker.walk(dir)?.collect();

            // Apply max_files limit if specified
            let files = if let Some(max) = max_files {
                files.into_iter().take(max).collect()
            } else {
                files
            };

            let total_files = files.len();

            // Handle dry-run mode
            if dry_run {
                match dry_run_output {
                    DryRunOutput::Json => {
                        // Accumulate rather than print per-directory: a
                        // consumer piping `--json` across multiple roots
                        // expects one parseable top-level array, not N
                        // concatenated arrays.
                        json_dry_run_paths.extend(files.iter().map(|p| p.display().to_string()));
                    }
                    DryRunOutput::ListAll => {
                        println!("Would index {total_files} files:");
                        for file_path in &files {
                            println!(
                                "  {}",
                                crate::parsing::paths::render_absolute_path(file_path).display()
                            );
                        }
                    }
                    DryRunOutput::Summary => {
                        println!("Would index {total_files} files:");
                        for (i, file_path) in files.iter().enumerate() {
                            if i < 5 {
                                println!(
                                    "  {}",
                                    crate::parsing::paths::render_absolute_path(file_path)
                                        .display()
                                );
                            } else if i == 5 && total_files > 5 {
                                println!("  ... and {} more files", total_files - 5);
                                break;
                            }
                        }
                    }
                }

                let mut stats = IndexStats::new();
                stats.files_indexed = total_files;
                all_stats.push(stats);
                continue;
            }

            // Auto-force mode for empty indexes (clean index behaves like --force)
            let force = force || self.document_count()? == 0;

            if self.has_semantic_search()
                && let Err(e) = self.ensure_embedding_pool()
            {
                tracing::warn!("Failed to initialize embedding pool: {e}");
            }

            // Phase 1 only; resolution is deferred until every root walked
            let pipeline_stats = self.pipeline.index_incremental_deferred(
                dir,
                Arc::clone(&self.document_index),
                self.semantic_search.clone(),
                self.embedding_pool.clone(),
                force,
                progress && total_files > 0,
                total_files,
                &mut pending,
            )?;

            // Update tracked paths
            self.add_indexed_path(dir);

            // Convert to IndexStats format using pipeline's actual timing
            let mut stats = IndexStats::default();
            stats.files_indexed = pipeline_stats.new_files
                + pipeline_stats.modified_files
                + pipeline_stats.renamed_files
                + pipeline_stats.invalidated_caller_files;
            stats.symbols_found = pipeline_stats.index_stats.symbols_found;
            stats.files_removed = pipeline_stats.deleted_files;
            stats.symbols_removed = pipeline_stats.deleted_symbols;
            stats.elapsed = pipeline_stats.elapsed;
            all_stats.push(stats);
        }

        if dry_run && dry_run_output == DryRunOutput::Json {
            // Never substitute an empty array on failure: printing "no
            // files" when the walk found some is the class of silent lie
            // this flag exists to eliminate.
            let json = serde_json::to_string(&json_dry_run_paths).map_err(|e| {
                IndexError::General(format!(
                    "failed to serialize dry-run file list as JSON: {e}"
                ))
            })?;
            println!("{json}");
        }

        if !dry_run {
            self.pipeline.resolve_pending(
                &pending,
                Arc::clone(&self.document_index),
                self.semantic_search.clone(),
                progress,
            )?;
        }

        Ok(all_stats)
    }

    /// Sync with configuration (compare stored vs config paths).
    ///
    /// Returns (added_dirs, removed_dirs, files_indexed, symbols_found).
    pub fn sync_with_config(
        &mut self,
        stored_paths: Option<Vec<PathBuf>>,
        config_paths: &[PathBuf],
        progress: bool,
    ) -> FacadeResult<SyncStats> {
        let stored = stored_paths.unwrap_or_default();
        let stored_set = Self::canonical_path_set(&stored);
        let config_set = Self::canonical_path_set(config_paths);

        // Determine what to add and remove
        let to_add: Vec<&PathBuf> = config_set.difference(&stored_set).collect();
        let to_remove: Vec<&PathBuf> = stored_set.difference(&config_set).collect();

        let mut stats = SyncStats::default();

        if self.has_semantic_search()
            && !to_add.is_empty()
            && let Err(e) = self.ensure_embedding_pool()
        {
            tracing::warn!("Failed to initialize embedding pool: {e}");
        }

        // Index new directories with progress if enabled. Discovery diffs
        // each root against the index: a root missing from the stored paths
        // may already be indexed (serve's settings reload does not persist
        // them), and the force lane would add its files a second time.
        // Resolution is deferred until every new root has walked so
        // cross-root imports bind regardless of add order.
        let mut pending = crate::indexing::pipeline::PendingResolution::default();
        let mut skipped: Vec<PathBuf> = Vec::new();
        for path in &to_add {
            // A bad config entry must not abort the whole sync.
            if !path.is_dir() {
                tracing::warn!(
                    "skipping configured path (missing or not a directory): {}",
                    path.display()
                );
                skipped.push((*path).clone());
                continue;
            }

            // Visual separator and directory label (stderr syncs with progress bars)
            eprintln!();
            eprintln!(
                "Indexing directory: {}",
                crate::parsing::paths::render_absolute_path(path).display()
            );

            // Count files first for an accurate progress bar. Uses
            // `walk_quiet` because the pipeline below walks the same
            // directory via `DiscoverStage`, and both walks call
            // `warn_if_skipped_symlink_dir` per entry; `walk` here would
            // log a symlinked-directory skip twice per run.
            let file_count = if progress {
                use crate::indexing::FileWalker;
                let walker = FileWalker::new(Arc::clone(&self.settings));
                walker.walk_quiet(path)?.count()
            } else {
                0
            };

            let result = self.pipeline.index_incremental_deferred(
                path,
                Arc::clone(&self.document_index),
                self.semantic_search.clone(),
                self.embedding_pool.clone(),
                false,
                progress,
                file_count,
                &mut pending,
            )?;
            stats.files_indexed += result.new_files
                + result.modified_files
                + result.renamed_files
                + result.invalidated_caller_files;
            stats.symbols_found += result.index_stats.symbols_found;
        }
        self.pipeline.resolve_pending(
            &pending,
            Arc::clone(&self.document_index),
            self.semantic_search.clone(),
            progress,
        )?;
        stats.added_dirs = to_add.len() - skipped.len();

        // Purge the removed roots' content. A failure propagates before the
        // tracked set or `removed_dirs` change, so the next start retries.
        // Fail closed when a configured root cannot be resolved right now
        // (e.g. a symlink whose target is briefly unavailable): its stored
        // canonical form would look removed, so purging could wipe a root
        // the config still lists. Defer removals until every root resolves.
        let unresolved = config_paths.iter().any(|p| p.canonicalize().is_err());
        let deferred: Vec<PathBuf> = if unresolved && !to_remove.is_empty() {
            tracing::warn!(
                "deferring removal of {} indexed root(s): a configured path is currently unresolvable",
                to_remove.len()
            );
            to_remove.iter().map(|p| (*p).clone()).collect()
        } else {
            if !to_remove.is_empty() {
                let cleaned = self.remove_directory_files(&to_remove, &config_set)?;
                tracing::info!(
                    "removed {cleaned} indexed files from {} dropped root(s)",
                    to_remove.len()
                );
            }
            stats.removed_dirs = to_remove.len();
            Vec::new()
        };

        // Update tracked paths. Assigned canonical rather than via
        // `add_indexed_path`, which collapses child roots under parents and
        // would leave stored != config, re-triggering sync on every start.
        // Skipped roots stay untracked so they warn and retry next start.
        let mut config_set = config_set;
        for path in &skipped {
            config_set.remove(path);
        }
        config_set.extend(deferred);
        self.indexed_paths = config_set;

        Ok(stats)
    }

    /// Purge the indexed content (symbols, relationships, embeddings) of
    /// dropped roots in one batched cleanup; returns the files cleaned.
    ///
    /// A stored file is purged when it lies under a removed root and under
    /// no `survivors` root, so a removed root nested in a surviving one
    /// purges nothing it shares. Stored paths are workspace-relative when
    /// `workspace_root` is set, so each is resolved against it (lexically)
    /// before comparing; it must not canonicalize per file, or a root
    /// deleted from disk would never be purged. The stored form is what
    /// cleanup keys on, so that is what gets passed on.
    ///
    /// `get_all_indexed_paths` caps at 100k files; an index at the cap
    /// returns an error rather than a partial purge.
    fn remove_directory_files(
        &self,
        removed: &[&PathBuf],
        survivors: &HashSet<PathBuf>,
    ) -> FacadeResult<usize> {
        let workspace_root = self.settings.workspace_root.as_deref();
        let all_paths = self.document_index.get_all_indexed_paths()?;
        // A capped read may omit rows; purging a subset and then dropping
        // the root would leave the rest as permanent stale results.
        if all_paths.len() >= crate::storage::tantivy::MAX_INDEXED_PATHS {
            return Err(IndexError::General(format!(
                "cannot purge removed roots: index holds at least {} files, more than a single purge can enumerate; run `codanna index --force` to rebuild",
                all_paths.len()
            )));
        }
        let files: Vec<PathBuf> = all_paths
            .into_iter()
            .filter(|stored| {
                let abs = match workspace_root {
                    Some(root) if stored.is_relative() => root.join(stored),
                    _ => stored.clone(),
                };
                removed.iter().any(|r| abs.starts_with(r))
                    && !survivors.iter().any(|s| abs.starts_with(s))
            })
            .collect();
        if files.is_empty() {
            return Ok(0);
        }
        self.cleanup_stage().cleanup_files(&files)?;
        Ok(files.len())
    }

    /// Captures cloneable handles under the caller's lock so the heavy walk
    /// can run with no facade lock held; mirrors the lock-acquire-then-swap
    /// pattern used by `watcher::hot_reload` to keep the write lock window
    /// short.
    pub fn snapshot_reindex_handles(&mut self) -> FacadeResult<ReindexHandles> {
        if self.has_semantic_search() {
            self.ensure_embedding_pool()?;
        }

        Ok(ReindexHandles {
            pipeline: self.pipeline.clone(),
            document_index: Arc::clone(&self.document_index),
            semantic_search: self.semantic_search.clone(),
            embedding_pool: self.embedding_pool.clone(),
            semantic_dir: self.semantic_dir(),
        })
    }
}

// =========================================================================
// Off-lock reindex seam
// =========================================================================

/// Move-only bundle of cloned handles needed to run a reindex walk without
/// holding the `IndexFacade` lock.
///
/// Captured via [`IndexFacade::snapshot_reindex_handles`] and consumed once
/// by [`ReindexHandles::run`].
pub struct ReindexHandles {
    pipeline: Pipeline,
    document_index: Arc<DocumentIndex>,
    semantic_search: Option<Arc<Mutex<SimpleSemanticSearch>>>,
    embedding_pool: Option<Arc<EmbeddingBackend>>,
    /// Generation-aware semantic-embeddings directory, resolved via
    /// [`IndexFacade::semantic_dir`] at snapshot time so cleanup targets the
    /// same store `enable_semantic_search` wrote to.
    semantic_dir: PathBuf,
}

/// Outcome of an off-lock reindex walk.
#[derive(Debug, Clone)]
pub struct ReindexOutcome {
    pub reindexed: usize,
    pub symbol_count: usize,
    pub indexed_dirs: Vec<PathBuf>,
    /// Files that failed to read, parse, or index (directory walks), plus
    /// explicit files whose reindex failed.
    pub files_failed: usize,
    /// Directory walks that failed outright.
    pub paths_failed: usize,
}

impl ReindexHandles {
    /// Runs the reindex walk without holding the facade lock, consuming the
    /// handles captured by [`IndexFacade::snapshot_reindex_handles`].
    ///
    /// Preserves the branch behavior previously implemented in the MCP
    /// server's request handler:
    /// - An explicit file path is indexed via `Pipeline::index_file_single`.
    ///   When `force` is true, the file's existing symbols/embeddings are
    ///   removed first so a re-parse always runs even if its content hash
    ///   is unchanged (mirrors `IndexFacade::index_file_with_force`).
    /// - An explicit directory path is indexed via `Pipeline::index_incremental`
    ///   with the caller-supplied `force` flag.
    /// - When `paths` is `None`, every directory in the settings' resolved
    ///   indexed roots (`Settings::resolved_indexed_paths`, anchored at the
    ///   workspace rather than the process cwd) is indexed with the caller-supplied
    ///   `force` flag. For the `paths: None` case this is redundant with any
    ///   clear the caller already ran under lock (force mode does a full
    ///   walk of an already-empty index either way), but passing it through
    ///   keeps this call site honoring `force` rather than reading as if it
    ///   were silently dropped.
    ///
    /// Per-path failures are logged with `tracing::warn!` and skipped rather
    /// than aborting the whole walk. Successfully indexed directories are
    /// collected into `ReindexOutcome::indexed_dirs` for the caller to record
    /// via `IndexFacade::add_indexed_path`.
    pub fn run(self, paths: Option<Vec<String>>, force: bool) -> FacadeResult<ReindexOutcome> {
        // Marks the point where phase 2's `spawn_blocking` closure has
        // actually started running on its worker thread (not merely been
        // scheduled) -- test observers wait on this instead of the
        // earlier "quiet window elapsed" arm-only log line so a SIGTERM
        // sent right after this fires is guaranteed to land while the
        // catch-up task is genuinely in flight and abortable.
        crate::log_event!("watcher", "catch-up reindex", "phase 2 walk started");

        let ReindexHandles {
            pipeline,
            document_index,
            semantic_search,
            embedding_pool,
            semantic_dir,
        } = self;

        // Test-only mid-walk barrier: parks this thread here, before the
        // walk touches any file, when a test has armed it for this run's
        // index root via `arm_mid_walk_barrier_for_test`. No effect (and no
        // runtime cost beyond the `cfg`-gated check) otherwise.
        #[cfg(test)]
        wait_at_mid_walk_barrier_for_test(&semantic_dir);

        // A malformed `ignore_patterns` entry is a deterministic misconfig,
        // not a transient per-path failure: it fails identically on every
        // path in the loop below. Validate once, up front, and propagate a
        // hard error rather than letting the per-path catch-and-warn below
        // reduce it to `tracing::warn!` while still reporting "reindexed 0
        // files" as if nothing were wrong.
        crate::indexing::walk_config::validate_ignore_patterns(pipeline.settings())?;
        // Same reasoning for an unresolvable symlink containment root; a
        // seeded build would otherwise publish with every root walk failed.
        crate::indexing::walk_config::validate_containment_root(pipeline.settings())?;

        let mut indexed_dirs = Vec::new();
        let mut files_failed = 0usize;
        let mut paths_failed = 0usize;

        let reindexed = if let Some(paths) = paths {
            let mut total_reindexed = 0;
            for path in &paths {
                let path = Path::new(path);
                if path.is_file() {
                    if force {
                        // `index_file_single` no-ops (unchanged-hash skip)
                        // when the file's content hash matches what's
                        // already indexed, which would silently drop
                        // `force` for an explicit file path. Remove the
                        // file's existing symbols/embeddings first so the
                        // subsequent call always re-parses, mirroring
                        // `IndexFacade::index_file_with_force`.
                        use crate::indexing::pipeline::stages::CleanupStage;
                        let cleanup_stage = if let Some(ref sem) = semantic_search {
                            CleanupStage::new(Arc::clone(&document_index), &semantic_dir)
                                .with_semantic(Arc::clone(sem))
                        } else {
                            CleanupStage::new(Arc::clone(&document_index), &semantic_dir)
                        };
                        if let Err(e) = cleanup_stage.cleanup_files(&[path.to_path_buf()]) {
                            tracing::warn!(
                                "Failed to clear {} before force reindex: {e}",
                                path.display()
                            );
                        }
                    }
                    match pipeline.index_file_single(
                        path,
                        Arc::clone(&document_index),
                        semantic_search.clone(),
                        embedding_pool.clone(),
                    ) {
                        Ok(_stats) => {
                            // Mirrors the original `run_reindex` handler
                            // (server.rs), which counted any successfully
                            // processed explicit file path as reindexed
                            // regardless of cache status. This over-counts
                            // an unchanged file (`index_file` can return
                            // `IndexingResult::Cached`); kept so the explicit
                            // lane reports the same as before.
                            total_reindexed += 1;
                        }
                        Err(e) => {
                            files_failed += 1;
                            tracing::warn!("Failed to reindex {}: {e}", path.display());
                        }
                    }
                } else if path.is_dir() {
                    match pipeline.index_incremental(
                        path,
                        Arc::clone(&document_index),
                        semantic_search.clone(),
                        embedding_pool.clone(),
                        force,
                    ) {
                        Ok(stats) => {
                            total_reindexed += stats.new_files + stats.modified_files;
                            files_failed += stats.index_stats.files_failed;
                            indexed_dirs.push(path.to_path_buf());
                        }
                        Err(e) => {
                            paths_failed += 1;
                            tracing::warn!("Failed to reindex {}: {e}", path.display());
                        }
                    }
                }
            }
            total_reindexed
        } else {
            let indexed_paths = pipeline.settings().resolved_indexed_paths().to_vec();
            let mut total_reindexed = 0;
            for path in &indexed_paths {
                if path.is_dir() {
                    // Test-only: simulate this root's walk failing without
                    // touching the pipeline. Compiled out of production builds.
                    #[cfg(test)]
                    if take_fail_root_walk_for_test(path) {
                        paths_failed += 1;
                        tracing::warn!(
                            "Failed to reindex {}: test-injected root walk failure",
                            path.display()
                        );
                        continue;
                    }
                    match pipeline.index_incremental(
                        path,
                        Arc::clone(&document_index),
                        semantic_search.clone(),
                        embedding_pool.clone(),
                        force,
                    ) {
                        Ok(stats) => {
                            total_reindexed += stats.new_files + stats.modified_files;
                            files_failed += stats.index_stats.files_failed;
                            indexed_dirs.push(path.clone());
                        }
                        Err(e) => {
                            paths_failed += 1;
                            tracing::warn!("Failed to reindex {}: {e}", path.display());
                        }
                    }
                } else {
                    tracing::warn!(
                        "Skipping stale indexed path '{}': no longer exists as a directory \
                         on disk. Run 'codanna remove-dir {}' to remove it from \
                         settings.toml's indexing.indexed_paths tracking",
                        path.display(),
                        path.display()
                    );
                }
            }
            total_reindexed
        };

        let symbol_count = document_index.count_symbols().unwrap_or(0);

        // Test-only failure injection: fires after the walk above has fully
        // completed but before `run` returns `Ok`, so tests can force
        // `reindex_locked`'s phase 3 publish/swap to never be reached
        // without needing to fabricate a real walk failure. No effect
        // (and no runtime cost beyond the `cfg`-gated check) unless a test
        // has armed it for this index root via `arm_fail_after_walk_for_test`.
        #[cfg(test)]
        if take_fail_after_walk_for_test(&semantic_dir) {
            return Err(IndexError::General(
                "test-injected failure after reindex walk completed".to_string(),
            ));
        }

        Ok(ReindexOutcome {
            reindexed,
            symbol_count,
            indexed_dirs,
            files_failed,
            paths_failed,
        })
    }
}

/// Test-only failure injection for [`ReindexHandles::run`]: the index root
/// whose next walk must fail. Process-global rather than thread-local
/// because `run` executes on whatever `spawn_blocking` worker thread the
/// runtime picks, never the test's own thread. Keyed by index root (every
/// test owns a distinct temp root) so a concurrent, unrelated test's walk
/// can neither consume the injection nor fail on it.
#[cfg(test)]
static FAIL_AFTER_WALK_ROOT: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// Arms [`ReindexHandles::run`]'s post-walk failure injection for the next
/// walk over a generation under `index_root`. One-shot: consumed by the
/// first matching walk. Test-only.
#[cfg(test)]
pub(crate) fn arm_fail_after_walk_for_test(index_root: &Path) {
    let mut armed = FAIL_AFTER_WALK_ROOT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *armed = Some(index_root.to_path_buf());
}

/// Consumes the armed injection if `semantic_dir` (a generation directory
/// under the armed index root) belongs to it.
#[cfg(test)]
fn take_fail_after_walk_for_test(semantic_dir: &Path) -> bool {
    let mut armed = FAIL_AFTER_WALK_ROOT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if armed
        .as_ref()
        .is_some_and(|root| semantic_dir.starts_with(root))
    {
        *armed = None;
        true
    } else {
        false
    }
}

/// Test-only failure injection for [`ReindexHandles::run`]: the indexed root
/// whose next `paths: None` walk must report a root failure
/// (`paths_failed += 1`) without walking it. Process-global for the same
/// reason as `FAIL_AFTER_WALK_ROOT`; keyed by root path so an unrelated
/// test's walk can neither consume it nor fail on it.
#[cfg(test)]
static FAIL_ROOT_WALK_FOR_TEST: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// Arms the root-walk failure injection for the next walk of `root`.
/// One-shot: consumed by the first matching walk. Test-only.
#[cfg(test)]
pub(crate) fn arm_fail_root_walk_for_test(root: &Path) {
    let mut armed = FAIL_ROOT_WALK_FOR_TEST
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *armed = Some(root.to_path_buf());
}

/// Consumes the armed injection if `path` is the armed root. Both sides are
/// canonicalized so symlinked temp dirs still match.
#[cfg(test)]
fn take_fail_root_walk_for_test(path: &Path) -> bool {
    let mut armed = FAIL_ROOT_WALK_FOR_TEST
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let matches = armed.as_ref().is_some_and(|root| {
        root.canonicalize().unwrap_or_else(|_| root.clone())
            == path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
    });
    if matches {
        *armed = None;
    }
    matches
}

/// Test-only mid-walk barrier for [`ReindexHandles::run`]: the index root
/// whose next walk must park before touching any file, until released via
/// [`release_mid_walk_barrier_for_test`]. Lets a test observe on-disk state
/// (e.g. a generation's `BUILDING` marker) while phase 2's walk is
/// genuinely still in flight on its `spawn_blocking` worker thread, rather
/// than racing a real walk's completion. Process-global for the same reason
/// as `FAIL_AFTER_WALK_ROOT`: `run` executes on whatever `spawn_blocking`
/// worker thread the runtime picks, never the test's own thread.
#[cfg(test)]
static MID_WALK_BARRIER_ROOT: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// `true` once [`release_mid_walk_barrier_for_test`] has been called for the
/// currently armed barrier; a parked walk thread waits on this via
/// `MID_WALK_BARRIER_CONDVAR`.
#[cfg(test)]
static MID_WALK_BARRIER_RELEASED: std::sync::Mutex<bool> = std::sync::Mutex::new(false);

#[cfg(test)]
static MID_WALK_BARRIER_CONDVAR: std::sync::Condvar = std::sync::Condvar::new();

/// Arms the mid-walk barrier for the next walk over a generation under
/// `index_root`. Test-only.
#[cfg(test)]
pub(crate) fn arm_mid_walk_barrier_for_test(index_root: &Path) {
    let mut armed = MID_WALK_BARRIER_ROOT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *armed = Some(index_root.to_path_buf());
    let mut released = MID_WALK_BARRIER_RELEASED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *released = false;
}

/// Releases a walk thread parked at the mid-walk barrier, letting it
/// proceed. Also disarms the barrier so it does not leak into a later,
/// unrelated test's walk. Test-only.
#[cfg(test)]
pub(crate) fn release_mid_walk_barrier_for_test() {
    {
        let mut armed = MID_WALK_BARRIER_ROOT
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *armed = None;
    }
    let mut released = MID_WALK_BARRIER_RELEASED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *released = true;
    MID_WALK_BARRIER_CONDVAR.notify_all();
}

/// Parks the calling (walk) thread if the barrier is armed for the index
/// root that `semantic_dir` (a generation directory under that root)
/// belongs to; otherwise returns immediately. Test-only.
#[cfg(test)]
fn wait_at_mid_walk_barrier_for_test(semantic_dir: &Path) {
    let armed_for_this_root = {
        let armed = MID_WALK_BARRIER_ROOT
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        armed
            .as_ref()
            .is_some_and(|root| semantic_dir.starts_with(root))
    };
    if !armed_for_this_root {
        return;
    }
    let guard = MID_WALK_BARRIER_RELEASED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let _guard = MID_WALK_BARRIER_CONDVAR
        .wait_while(guard, |released| !*released)
        .unwrap_or_else(|poisoned| poisoned.into_inner());
}

/// Runs the full 3-phase reindex orchestration (brief write lock ->
/// off-lock walk -> brief write lock) against a shared, lock-guarded
/// facade.
///
/// This is the single seam through which both the MCP server's reindex
/// request handler and the file-watcher's catch-up path drive a reindex, so
/// the phase ordering (snapshot handles under lock, run the heavy walk with
/// no lock held, then record indexed directories under lock again) is
/// guaranteed regardless of caller.
///
/// - Phase 1 branches on `paths`:
///   - `paths: None` (a full reindex): under the brief write lock, opens a
///     new generation via [`IndexPersistence::open_build`] -- a
///     [`BuildMode::Fresh`] generation when `force` is `true`, otherwise a
///     [`BuildMode::CloneCurrent`] generation hardlinked from the live
///     generation (cheap, since the live facade is quiescent under the
///     write lock at clone time) -- then snapshots reindex handles from
///     that *build* facade rather than the live one. The live facade is
///     never mutated in this branch.
///   - `paths: Some(..)` (a scoped reindex): unchanged from before --
///     snapshots reindex handles directly from the live facade under the
///     write lock.
/// - Phase 2: with the write guard already dropped, runs the heavy reindex
///   walk off-lock via [`ReindexHandles::run`] on a blocking thread, against
///   whichever handles phase 1 snapshotted.
/// - Phase 3 branches the same way phase 1 did:
///   - Full reindex: records indexed directories on the build facade, then
///     [`IndexPersistence::publish_into_facade`]s it and
///     [`IndexFacade::swap_in`]s the resulting warm facade into `facade`,
///     broadcasting `IndexReloaded` via `broadcaster` if given. The build
///     generation's `BUILDING` guard (held inside the build facade for the
///     whole of phases 1-3) is only released once the publish's
///     compare-and-swap lands; an error anywhere before that point leaves
///     the build facade to drop normally, releasing the guard and leaving
///     an orphan generation for a later `gc()` pass to reclaim.
///   - Scoped reindex: unchanged -- a brief write lock on the live facade to
///     record newly indexed directories via [`IndexFacade::add_indexed_path`].
///
/// `cancellation`, when provided, is checked once, as the first statement
/// inside phase 3's publish `spawn_blocking` closure, strictly before
/// [`IndexPersistence::publish_into_facade`] runs. If cancelled, `build` (the
/// generation's `BUILDING` guard) drops without publishing -- a clean orphan
/// -- and this function returns [`IndexError::ReindexCancelled`] instead of
/// swapping a new facade in. This is the shutdown seam: the watcher's
/// catch-up path passes its own shutdown token so an abort mid-walk cannot
/// publish a new served generation after the awaiting continuation
/// (`IndexFacade::swap_in`) has stopped being polled. Every other call site
/// passes `None`.
///
/// An unseeded build (`BuildFacade::parent()` is `None`: a force reindex, the
/// stale-root fallback, or a `CloneCurrent` build that fell back to fresh
/// because no generation was current) starts empty, so a root whose walk
/// failed (`paths_failed > 0`) would leave a missing or partial generation
/// that publishing would serve. Phase 3 refuses instead: it discards the
/// build's generation directory, never touches `current`, and returns
/// [`IndexError::ReindexWalkFailed`]. A seeded `CloneCurrent` build still
/// carries the parent's rows for the failed root, so it publishes; per-file
/// failures (`files_failed`) alone never block a publish.
///
/// `phase2_started`, when provided, is signaled the instant phase 1's write
/// guard has been dropped and before the off-lock walk begins; this exists
/// for test synchronization and is `None` in production call sites.
///
/// Callers MUST validate that every entry in `paths` is contained within the
/// workspace root before calling; this seam does not re-check path
/// containment itself (the MCP handler validates before calling; the
/// watcher's catch-up path always passes `paths: None`).
///
/// A per-facade [`tokio::sync::Semaphore`] (see
/// [`IndexFacade::reindex_gate`]) serializes full reindex runs: only one
/// `reindex_locked` invocation may be in flight against a given facade at a
/// time. The permit is acquired strictly before phase 1's write lock and
/// held across all three phases, including the off-lock phase 2 walk and the
/// phase 3 publish/swap, so a concurrent caller (e.g. an MCP
/// `reindex(force: true)` racing the watcher's overflow catch-up reindex)
/// cannot observe a partially published generation. A caller that loses the
/// race is rejected immediately with [`IndexError::ReindexInProgress`]
/// rather than queued, since a queued duplicate force-reindex would be
/// wasted work that pins the caller open for the duration of someone else's
/// multi-minute run.
/// Whether the live facade's generation carries a previously-indexed root
/// (recorded via [`IndexFacade::get_indexed_paths`], itself restored from
/// [`IndexMetadata::indexed_paths`] at load time) that the live
/// `Settings::resolved_indexed_paths` no longer accounts for -- either the root
/// was removed from config, or its directory no longer exists on disk.
///
/// Used by [`reindex_locked`] to decide whether an incremental catch-up must
/// fall back to [`BuildMode::Fresh`] instead of [`BuildMode::CloneCurrent`]:
/// `CloneCurrent` carries every row from the parent generation forward
/// unconditionally, so a root dropped from config would otherwise never be
/// reconciled by the incremental walk (which only visits configured roots).
fn generation_roots_are_stale(indexer: &IndexFacade) -> bool {
    let current_paths = indexer.pipeline().settings().resolved_indexed_paths();
    indexer.get_indexed_paths().iter().any(|recorded_root| {
        !recorded_root.is_dir()
            || !current_paths
                .iter()
                .any(|p| p.canonicalize().is_ok_and(|c| c == *recorded_root))
    })
}

pub(crate) async fn reindex_locked(
    facade: &Arc<tokio::sync::RwLock<IndexFacade>>,
    paths: Option<Vec<String>>,
    force: bool,
    broadcaster: Option<&crate::mcp::notifications::NotificationBroadcaster>,
    cancellation: Option<tokio_util::sync::CancellationToken>,
    phase2_started: Option<tokio::sync::oneshot::Sender<()>>,
) -> FacadeResult<ReindexOutcome> {
    // Take a brief read lock purely to clone the gate handle, then drop it
    // before acquiring the write lock below (mirrors the brief-read-lock
    // pattern in src/mcp/server.rs around the workspace-root containment
    // check) so there is no deadlock between this read and phase 1's write.
    let gate = {
        let indexer = facade.read().await;
        indexer.reindex_gate()
    };
    let _reindex_permit = gate.try_acquire_owned().map_err(|_| {
        tracing::warn!("Rejecting reindex request: another full reindex is already in progress");
        IndexError::ReindexInProgress
    })?;

    // `paths_is_none` is captured as a plain `bool` rather than moving
    // `paths` itself into the `move` closure below, since `paths` is still
    // needed by phase 2's `handles.run(paths, force)` call.
    let paths_is_none = paths.is_none();

    // Refuse-before-cost: when there are no explicit paths, check whether
    // there is anything to rebuild from BEFORE paying for
    // `snapshot_reindex_handles()` -> `ensure_embedding_pool()` (can load a
    // ~150MB fastembed model) and, for the non-force/incremental catch-up
    // path, before `open_build(BuildMode::CloneCurrent)`'s generation clone
    // (Tantivy and semantic files hardlinked, `index.meta` copied because it
    // is written in place) plus a full semantic mmap reload -- all
    // of it done under the exclusive write guard taken below. This brief
    // read lock reads `indexer.pipeline().settings().resolved_indexed_paths()`
    // -- the exact collection `ReindexHandles::run` walks below when `paths`
    // is `None` -- rather than the facade's own `indexed_paths` field, which
    // is a different collection (always empty on a freshly constructed
    // facade, and discarded wholesale when phase 1 opens a fresh build
    // generation for a full force reindex; see the two-collections trap
    // documented on `discoverable_dirs_honors_ignore_patterns` above). The
    // predicate mirrors what `ReindexHandles::run`'s `paths: None` branch
    // actually does with this list: it clones it and only rebuilds entries
    // that pass `path.is_dir()`, so a registered directory that was later
    // renamed, deleted, or replaced by a broken symlink -- and thus stays in
    // the list forever, since neither `add_indexed_path` nor
    // `remove_indexed_path` prune against disk -- must not count as "has a
    // rebuild source". Checking `!indexed_paths.is_empty()` alone would let
    // such stale entries pass, open an empty build generation, and phase 2
    // silently rebuild nothing.
    //
    // Hoisting this ahead of the write guard widens the check-then-act
    // window (the read lock is released before phase 1 takes the write
    // lock), but does not reopen the bug: there is no in-process
    // writer to the settings' indexed roots while a server is running
    // (`Settings` are `Arc`-immutable; the watcher's created-directory handler
    // only copies the resolved cache), so the only way this answer changes
    // between check and act is a directory appearing or vanishing on disk. A
    // directory vanishing from disk between
    // this check and the clear is a pre-existing race that no ordering here
    // can close.
    if paths_is_none {
        let (has_rebuild_source, indexed_paths, symbol_count) = {
            let indexer = facade.read().await;
            let indexed_paths = indexer
                .pipeline()
                .settings()
                .resolved_indexed_paths()
                .to_vec();
            let has_rebuild_source = indexed_paths.iter().any(|p| p.is_dir());
            (has_rebuild_source, indexed_paths, indexer.symbol_count())
        };
        if !has_rebuild_source {
            let ghost_paths: Vec<&std::path::PathBuf> =
                indexed_paths.iter().filter(|p| !p.is_dir()).collect();
            for path in &ghost_paths {
                tracing::warn!(
                    "Skipping stale indexed path '{}': no longer exists as a directory \
                     on disk. Run 'codanna remove-dir {}' to remove it from \
                     settings.toml's indexing.indexed_paths tracking",
                    path.display(),
                    path.display()
                );
            }
            if force {
                tracing::error!(
                    "Refusing force reindex: no explicit paths and no configured \
                     indexing.indexed_paths that still exist on disk as a directory \
                     to rebuild from"
                );
                return Err(IndexError::ReindexHasNothingToRebuild);
            }
            // Incremental catch-up (force: false): nothing to rebuild from,
            // so converge quietly rather than paying for a `CloneCurrent`
            // build (generation clone + a full semantic reload) that would
            // only republish an unchanged generation.
            tracing::debug!(
                "Skipping incremental catch-up: no explicit paths and no configured \
                 indexing.indexed_paths that still exist on disk as a directory \
                 to rebuild from"
            );
            return Ok(ReindexOutcome {
                reindexed: 0,
                symbol_count,
                indexed_dirs: Vec::new(),
                files_failed: 0,
                paths_failed: 0,
            });
        }
    }

    // Phase 1: brief write lock to snapshot cloneable handles for the
    // off-lock reindex walk. Branches on `paths_is_none`:
    //
    // - `paths: None` (staged): opens a new generation (build facade) and
    //   snapshots handles from *it*, leaving the live facade untouched. The
    //   build facade rides along as `Some(BuildFacade)` so phase 3 can
    //   publish it; its `Building` guard keeps the generation's ownership
    //   lock held for as long as the build facade stays in scope.
    // - `paths: Some(..)` (scoped, unchanged): snapshots handles directly
    //   from the live facade, exactly as before.
    //
    // Either way, the owned write guard is moved into `spawn_blocking`
    // since both `snapshot_reindex_handles` (`ensure_embedding_pool`) and
    // `open_build` (hardlink clone, disk-space preflight) can block.
    let owned_guard = Arc::clone(facade).write_owned().await;
    let (handles, build) = tokio::task::spawn_blocking(
        move || -> FacadeResult<(ReindexHandles, Option<BuildFacade>)> {
            let mut indexer = owned_guard;

            if paths_is_none {
                let persistence =
                    IndexPersistence::new(indexer.index_layout().root().to_path_buf());
                let mode = if force {
                    BuildMode::Fresh
                } else if generation_roots_are_stale(&indexer) {
                    // The parent generation's own indexed_paths (recorded at
                    // build time in `IndexMetadata::indexed_paths` and
                    // restored onto the live facade by
                    // `attach_persisted_state`) name a root that is no
                    // longer in the live `indexing.indexed_paths` config, or
                    // whose directory has vanished from disk.
                    // `CloneCurrent` starts from a full copy of the parent
                    // generation's rows (see `clone_generation` in
                    // `src/storage/generation/layout.rs`), and
                    // `ReindexHandles::run` only walks directories still in
                    // the live config, so that removed root's rows would
                    // never be reconciled by this incremental catch-up. Fall
                    // back to a fresh build instead -- mirroring
                    // `open_build`'s own `CloneCurrent`-over-no-index
                    // fallback to `Fresh` (see
                    // `open_build_clone_current_over_no_index_falls_back_to_fresh`
                    // in `src/storage/persistence.rs`) -- so the removed
                    // root's symbols don't linger indefinitely in the
                    // served index.
                    BuildMode::Fresh
                } else {
                    BuildMode::CloneCurrent
                };
                // Runs while the live write guard is still held, so the
                // live generation is quiescent for the duration of the
                // clone. Tantivy segments and semantic files are hardlinked;
                // `index.meta` is byte-copied because it is written in place
                // (see `clone_generation` in
                // `src/storage/generation/layout.rs`).
                let mut build = persistence
                    .open_build(Arc::clone(indexer.settings()), mode)
                    .inspect_err(|e| {
                        tracing::error!("Failed to open build generation for reindex: {e}");
                    })?;

                // `CloneCurrent` already loaded semantic search onto the
                // build facade if the parent generation had it; `Fresh`
                // starts with none. Create it here whenever settings ask
                // for it (or the live facade already carries it), like
                // `codanna index` does -- keying on the live facade alone
                // would publish an embedding-less generation from a lite
                // facade (`codanna mcp reindex`) and every later load,
                // including the serving process's hot-reload, would lose
                // semantic search.
                if build.wants_semantic_search(true, indexer.has_semantic_search()) {
                    build.enable_semantic_search().inspect_err(|e| {
                        tracing::error!(
                            "Failed to enable semantic search on build generation: {e}"
                        );
                    })?;
                }

                let handles = build.snapshot_reindex_handles().inspect_err(|e| {
                    tracing::error!("Failed to snapshot reindex handles for build generation: {e}");
                })?;

                Ok((handles, Some(build)))
            } else {
                let handles = indexer.snapshot_reindex_handles().inspect_err(|e| {
                    tracing::error!("Failed to snapshot reindex handles: {e}");
                })?;

                Ok((handles, None))
            }
            // `indexer` (the owned write guard) is dropped here, releasing the
            // lock before phase 2's off-lock walk begins.
        },
    )
    .await
    .map_err(map_reindex_join_error)??;

    // The write guard above is dropped at the end of the blocking closure,
    // strictly before this point. Signal test observers that phase 2 (the
    // off-lock walk) is about to begin.
    if let Some(tx) = phase2_started {
        let _ = tx.send(());
    }

    // Phase 2: run the heavy reindex walk with no facade lock held.
    //
    // `build` (holding the generation's `BUILDING` ownership guard) is
    // captured INTO this closure rather than left bound in this async fn's
    // own frame. If a caller aborts the task driving this `reindex_locked`
    // future (e.g. `HotReloadWatcher`'s catch-up task on shutdown), the
    // outer future is dropped at whatever `.await` point it is suspended
    // at -- including this one -- but `spawn_blocking`'s closure keeps
    // running to completion on its worker thread regardless of whether
    // anything still awaits its `JoinHandle` (this is `spawn_blocking`'s
    // documented behavior, unlike `spawn`). Keeping `build` bound out here
    // would drop it -- and release `BUILDING` -- the instant the outer
    // future is dropped, while the detached walk thread keeps writing into
    // that generation directory; a next-startup `gc()` could then delete a
    // generation still being written. Returning `build` back out of the
    // closure instead ties its lifetime to the walk actually finishing: the
    // guard is held until the blocking closure's return value (this tuple)
    // is produced and dropped, whether or not anyone is still around to
    // read it.
    //
    // The watchdog is observability only — see its doc comment. It holds
    // neither the facade lock nor the reindex permit, and its guard's Drop
    // impl aborts it on every exit from this scope (success, `?`
    // propagation below, or a panic unwinding through here), so it never
    // outlives phase 2 regardless of how phase 2 finishes.
    let (outcome_result, build): (FacadeResult<ReindexOutcome>, Option<BuildFacade>) = {
        let _watchdog = spawn_reindex_phase2_watchdog();
        tokio::task::spawn_blocking(move || {
            let outcome_result = handles.run(paths, force);
            (outcome_result, build)
        })
        .await
        .map_err(map_reindex_join_error)?
    };
    let outcome = outcome_result?;

    // Phase 3 branches the same way phase 1 did.
    match build {
        Some(mut build) => {
            // An unseeded build has no parent rows to fall back on, so a
            // failed root walk means the generation is missing that root's
            // symbols. Refuse to publish it; discard the build so no orphan
            // lingers. (The `outcome_result?` error above deliberately
            // orphans instead.)
            if build.parent().is_none() && outcome.paths_failed > 0 {
                let persistence = IndexPersistence::new(build.index_layout().root().to_path_buf());
                tokio::task::spawn_blocking(move || persistence.discard(build))
                    .await
                    .map_err(map_reindex_join_error)?;
                tracing::error!(
                    "Refusing to publish unseeded reindex build: {} root walk(s) failed \
                     ({} file(s) failed); the served generation is unchanged",
                    outcome.paths_failed,
                    outcome.files_failed
                );
                return Err(IndexError::ReindexWalkFailed {
                    paths_failed: outcome.paths_failed,
                    files_failed: outcome.files_failed,
                });
            }

            // Record newly indexed directories on the build facade (not the
            // live one -- the live facade is never touched in this branch).
            for dir in &outcome.indexed_dirs {
                build.add_indexed_path(dir);
            }

            let persistence = IndexPersistence::new(build.index_layout().root().to_path_buf());
            let cancel = cancellation.clone();
            // `publish_into_facade` performs blocking Tantivy/filesystem IO
            // (save, manifest write, CAS rename, trailing gc). The
            // cancellation check is the first statement in this closure --
            // strictly before that IO starts -- so an abort of the task
            // driving this future (which drops the outer future at whatever
            // `.await` it is suspended at, but leaves this `spawn_blocking`
            // closure running to completion regardless, per
            // `spawn_blocking`'s documented behavior) cannot land a
            // compare-and-swap that flips `current` to a new served
            // generation after the awaiting continuation (`swap_in` below)
            // has stopped being polled. When cancelled, `build` -- moved
            // into this closure -- simply drops here: the generation's
            // `BUILDING` guard is released, `current` is never touched, and
            // a later `gc()` reclaims the orphaned directory.
            //
            // Residual window: if cancellation lands *after* this check
            // passes but *during* `publish_into_facade`'s own IO, the CAS
            // still completes. This is accepted, not closed: the walk phase
            // is multi-second while the CAS itself is sub-millisecond, so
            // the harm is a complete, valid generation published during
            // shutdown -- never corruption. Closing this fully would require
            // threading the token into `publish_into_facade`
            // (`src/storage/persistence.rs`), which is out of scope here.
            let published = tokio::task::spawn_blocking(move || {
                if cancel.as_ref().is_some_and(|t| t.is_cancelled()) {
                    return Ok::<_, IndexError>(None);
                }
                persistence.publish_into_facade(build).map(Some)
            })
            .await
            .map_err(map_reindex_join_error)??;

            match published {
                Some((_, new_facade)) => {
                    // The reindex permit (`_reindex_permit`, still in scope)
                    // stays held through this swap, so no concurrent
                    // `reindex_locked` call can observe the facade
                    // mid-swap.
                    IndexFacade::swap_in(facade, new_facade, broadcaster).await;
                }
                None => return Err(IndexError::ReindexCancelled),
            }
        }
        None => {
            // Scoped reindex, unchanged: brief write lock on the live
            // facade to record newly indexed directories.
            let mut indexer = facade.write().await;
            for dir in &outcome.indexed_dirs {
                indexer.add_indexed_path(dir);
            }
        }
    }

    Ok(outcome)
}

/// Maps a `tokio::task::JoinError` from a `reindex_locked` blocking stage to
/// an `IndexError`, distinguishing cancellation (e.g. runtime shutdown) from
/// an actual panic inside the task.
fn map_reindex_join_error(e: tokio::task::JoinError) -> IndexError {
    IndexError::General(format!("reindex {}", crate::utils::describe_join_error(&e)))
}

// ── Phase 2 watchdog ────────────────────────────────────────────────────────
//
// Observability only: `reindex_locked`'s phase 2 walk runs on a
// `spawn_blocking` thread, which is uncancellable — a timeout around the
// `.await` would not stop that thread, only detach it while it keeps writing
// through the `document_index`/`pipeline` handles it snapshotted in phase 1.
// Releasing the reindex permit early would then let a second reindex acquire
// the gate and open/publish its own build generation concurrently with that
// still-running thread. So the permit stays held for as long as phase 2 runs — that is
// correct — and this watchdog exists solely to make an unusually long phase 2
// loudly visible in logs instead of silent.

/// How long phase 2 must run before the watchdog considers it possibly
/// wedged and starts logging.
///
/// A legitimate full reindex of a large repository can take several minutes,
/// so this must be comfortably clear of normal operation to avoid false
/// alarms; 10 minutes is chosen as well beyond any observed legitimate run.
const REINDEX_PHASE2_WATCHDOG_THRESHOLD: std::time::Duration = std::time::Duration::from_secs(600);

/// Aborts the wrapped watchdog task when dropped.
///
/// This is the sole cancellation mechanism: there is no `.abort()` called on
/// a success-only path, so every exit out of the scope holding this guard —
/// normal return, `?`-propagated error, or a panic unwinding through the
/// scope — stops the watchdog. A manual `.abort()` placed only after a
/// fallible `.await` would be skipped on the error path, leaking the
/// watchdog task; a drop guard cannot be skipped that way.
struct ReindexWatchdogGuard(tokio::task::JoinHandle<()>);

impl Drop for ReindexWatchdogGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The interval between firings widens by this factor after each firing
/// (10m -> 20m -> 40m -> ...), capped by [`watchdog_backoff_cap`].
const REINDEX_WATCHDOG_BACKOFF_MULTIPLIER: u32 = 2;

/// Caps the widening interval at 6x the base threshold. Expressed relative to
/// the base rather than as a minute literal so the unit tests can drive the
/// same logic with a millisecond base; at the sole production base of 10
/// minutes ([`REINDEX_PHASE2_WATCHDOG_THRESHOLD`]) this yields the required
/// 10m -> 20m -> 40m -> hourly-thereafter schedule.
fn watchdog_backoff_cap(base_threshold: std::time::Duration) -> std::time::Duration {
    base_threshold.saturating_mul(6)
}

/// Spawns a task that calls `on_fire` with the accumulated elapsed time once
/// `threshold` has passed, then keeps calling it on a widening interval:
/// `threshold`, `2 * threshold`, `4 * threshold`, ... capped at
/// [`watchdog_backoff_cap`] (6x `threshold`), where it then stays fixed
/// indefinitely. The task never stops on its own; only dropping the returned
/// guard cancels it.
///
/// Kept separate from `spawn_reindex_phase2_watchdog` so the timing/backoff
/// logic can be unit-tested with virtual time and a plain counter, without
/// needing tracing output capture or a real multi-minute reindex.
fn spawn_reindex_watchdog_with(
    threshold: std::time::Duration,
    on_fire: impl Fn(std::time::Duration) + Send + 'static,
) -> ReindexWatchdogGuard {
    let handle = tokio::spawn(async move {
        let cap = watchdog_backoff_cap(threshold);
        let mut interval = threshold;
        let mut elapsed = std::time::Duration::ZERO;
        loop {
            tokio::time::sleep(interval).await;
            elapsed += interval;
            on_fire(elapsed);
            interval = std::cmp::min(
                interval.saturating_mul(REINDEX_WATCHDOG_BACKOFF_MULTIPLIER),
                cap,
            );
        }
    });
    ReindexWatchdogGuard(handle)
}

/// Spawns the phase 2 watchdog: logs `tracing::error!` once phase 2 has run
/// past [`REINDEX_PHASE2_WATCHDOG_THRESHOLD`] (10 minutes), then keeps
/// re-logging on a widening interval — 10m, 20m, 40m, then capped at hourly
/// — so a multi-day wedge stays visible without re-paging on a flat 10-minute
/// cadence forever.
fn spawn_reindex_phase2_watchdog() -> ReindexWatchdogGuard {
    spawn_reindex_watchdog_with(REINDEX_PHASE2_WATCHDOG_THRESHOLD, |elapsed| {
        let minutes = elapsed.as_secs() / 60;
        tracing::error!(
            "[reindex] phase 2 walk has been running for {minutes} minute(s) and may be wedged; \
             all further reindex requests are being rejected with REINDEX_IN_PROGRESS while it runs. \
             A process restart is currently the only recovery if this persists."
        );
    })
}

// ── Embedding backend factory ──────────────────────────────────────────────

/// Resolve the effective remote model name, applying env-var-first precedence.
///
/// Both `build_embedding_backend` and `new_empty` call sites use this so that
/// the model name embedded in saved metadata always matches what the backend uses.
pub fn resolve_remote_model_name(cfg: &crate::config::SemanticSearchConfig) -> String {
    std::env::var("CODANNA_EMBED_MODEL")
        .ok()
        .or_else(|| cfg.remote_model.clone())
        .unwrap_or_else(|| "text-embedding-ada-002".to_string())
}

/// Format a human-readable semantic search status line for CLI output.
pub fn format_semantic_status(cfg: &crate::config::SemanticSearchConfig) -> String {
    let is_remote = std::env::var("CODANNA_EMBED_URL").is_ok() || cfg.remote_url.is_some();
    let threshold = cfg.threshold;

    if is_remote {
        let model = resolve_remote_model_name(cfg);
        format!("Semantic search enabled (backend: remote, model: {model}, threshold: {threshold})")
    } else {
        let model = &cfg.model;
        format!("Semantic search enabled (model: {model}, threshold: {threshold})")
    }
}

pub fn build_embedding_backend(
    cfg: &crate::config::SemanticSearchConfig,
) -> FacadeResult<EmbeddingBackend> {
    // Env vars override config file
    let remote_url = std::env::var("CODANNA_EMBED_URL")
        .ok()
        .or_else(|| cfg.remote_url.clone());

    if let Some(url) = remote_url {
        let model = resolve_remote_model_name(cfg);

        let dim: Option<usize> = match std::env::var("CODANNA_EMBED_DIM") {
            Ok(s) => {
                let parsed = s.parse::<usize>().map_err(|_| {
                    IndexError::General(format!(
                        "CODANNA_EMBED_DIM must be a positive integer, got: {s:?}"
                    ))
                })?;
                if parsed == 0 {
                    return Err(IndexError::General(
                        "CODANNA_EMBED_DIM must be greater than zero".to_string(),
                    ));
                }
                Some(parsed)
            }
            Err(_) => cfg.remote_dim,
        };

        // API key from env var only -- secrets must not live in config files.
        let api_key = std::env::var("CODANNA_EMBED_API_KEY").ok();

        tracing::info!(
            target: "semantic",
            "Using remote embedding backend: url={url} model={model} auth={}",
            if api_key.is_some() { "bearer" } else { "none" }
        );

        let url_owned = url.clone();
        let model_owned = model.clone();
        let embedder =
            run_async(
                async move { RemoteEmbedder::new(&url_owned, &model_owned, dim, api_key).await },
            )
            .map_err(|e| IndexError::General(format!("Remote embedder init failed: {e}")))?;

        return Ok(EmbeddingBackend::Remote(Arc::new(embedder)));
    }

    // Local fastembed pool
    let pool_size = cfg.embedding_threads;
    let embedding_model = crate::vector::parse_embedding_model(&cfg.model)
        .map_err(|e| IndexError::General(format!("Failed to parse embedding model: {e}")))?;
    let pool = EmbeddingPool::new(pool_size, embedding_model)
        .map_err(|e| IndexError::General(format!("Local embedding pool init failed: {e}")))?;

    Ok(EmbeddingBackend::Local(pool))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semantic_enable_decision_carries_forward_from_source_when_config_disabled() {
        assert!(semantic_enable_decision(false, false, true, false, false));
    }

    #[test]
    fn semantic_enable_decision_enables_when_needed_and_config_allows() {
        assert!(semantic_enable_decision(true, true, false, false, false));
    }

    #[test]
    fn semantic_enable_decision_stays_disabled_when_not_needed_and_no_carry_forward() {
        assert!(!semantic_enable_decision(true, false, false, false, false));
    }

    #[test]
    fn semantic_enable_decision_never_enables_when_target_already_has_it() {
        assert!(!semantic_enable_decision(true, true, true, true, false));
    }

    #[test]
    fn semantic_enable_decision_never_enables_when_target_is_incompatible() {
        assert!(!semantic_enable_decision(true, true, true, false, true));
    }

    // Regression: facade construction over a corrupt legacy flat tantivy dir
    // must not panic. Before generations, this hard-failed at
    // `DocumentIndex::new`. Generation-aware `new()` migrates the flat
    // layout first (moving the corrupt data into its own generation
    // directory), then `resolve_current` finds that migrated generation
    // fails validation and self-heals by bootstrapping a fresh, empty
    // generation instead of propagating the corruption as a hard error --
    // so construction now succeeds, on a brand-new empty generation, rather
    // than erroring.
    #[test]
    fn new_recovers_from_a_corrupt_flat_tantivy_dir() {
        let dir = tempfile::tempdir().unwrap();
        let tantivy_dir = dir.path().join("tantivy");
        std::fs::create_dir_all(&tantivy_dir).unwrap();
        std::fs::write(tantivy_dir.join("meta.json"), b"not valid json").unwrap();

        let settings = Settings {
            index_path: dir.path().to_path_buf(),
            workspace_root: None,
            ..Default::default()
        };

        let facade = IndexFacade::new(std::sync::Arc::new(settings))
            .expect("must self-heal onto a fresh empty generation rather than error");
        assert_eq!(facade.symbol_count(), 0);
    }

    // Regression: file records key off the walk root's textual form. An
    // uncanonical root used to address a key space disjoint from the
    // canonical indexed_paths walk, re-indexing every file as new and
    // doubling the index (witnessed live: 2x13370 symbols after
    // `rm -rf .codanna/index` + `codanna index .`).
    #[test]
    fn uncanonical_walk_root_does_not_double_index() {
        let dir = tempfile::tempdir().unwrap();
        let corpus = dir.path().join("proj").join("src");
        std::fs::create_dir_all(&corpus).unwrap();
        std::fs::write(
            corpus.join("a.rs"),
            "pub fn alpha() { beta(); }\npub fn beta() {}\n",
        )
        .unwrap();

        let settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();

        let root = dir.path().join("proj");
        let canonical = root.canonicalize().unwrap();
        facade.index_directory(&canonical, false).unwrap();
        let count = facade.document_count().unwrap();
        assert!(count > 0, "seed pass must index the corpus");

        let alias = root.join("..").join("proj");
        facade.index_directory(&alias, false).unwrap();
        assert_eq!(
            facade.document_count().unwrap(),
            count,
            "an uncanonical alias of an indexed root must not duplicate records"
        );
    }

    // Regression: every symbol-card surface requests
    // ContextIncludes::SYMBOL_CARD. The CLI JSON paths used to request a
    // subset, rendering extends/extended_by/uses null while the MCP text
    // handler showed the same store's edges.
    #[test]
    fn symbol_card_context_carries_extends_both_directions() {
        use crate::symbol::context::ContextIncludes;

        let dir = tempfile::tempdir().unwrap();
        let settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };

        let source = dir.path().join("classes.py");
        std::fs::write(
            &source,
            "class Base:\n    def m(self):\n        pass\n\n\nclass Derived(Base):\n    def m(self):\n        pass\n",
        )
        .unwrap();

        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        facade.index_file(&source).unwrap();

        let derived = facade
            .find_symbols_by_name("Derived", None)
            .pop()
            .expect("Derived indexed");
        let ctx = facade
            .get_symbol_context(derived.id, ContextIncludes::SYMBOL_CARD)
            .expect("context for Derived");
        let extends = ctx
            .relationships
            .extends
            .expect("extends fetched under SYMBOL_CARD");
        assert!(
            extends.iter().any(|s| s.name.as_ref() == "Base"),
            "Derived extends Base"
        );

        let base = facade
            .find_symbols_by_name("Base", None)
            .pop()
            .expect("Base indexed");
        let ctx = facade
            .get_symbol_context(base.id, ContextIncludes::SYMBOL_CARD)
            .expect("context for Base");
        let extended_by = ctx
            .relationships
            .extended_by
            .expect("extended_by fetched under SYMBOL_CARD");
        assert!(
            extended_by.iter().any(|s| s.name.as_ref() == "Derived"),
            "Base extended by Derived"
        );
    }

    // Regression: get_all_symbols sampled the first 10k symbol docs and
    // consumers (get_index_info kind counts) presented the sample as
    // totals.
    #[test]
    fn get_all_symbols_uncapped_beyond_10k() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        let facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();

        facade.document_index.start_batch().unwrap();
        for i in 1..=10500u32 {
            let kind = if i <= 100 {
                crate::SymbolKind::Struct
            } else {
                crate::SymbolKind::Function
            };
            let sym = crate::Symbol::new(
                crate::SymbolId::new(i).unwrap(),
                format!("sym_{i}").as_str(),
                kind,
                crate::FileId::new(1).unwrap(),
                crate::Range::new(i, 0, i, 10),
            );
            facade
                .document_index
                .add_document(&sym, "src/generated.rs")
                .unwrap();
        }
        facade.document_index.commit_batch().unwrap();

        let symbols = facade.get_all_symbols();
        assert_eq!(
            symbols.len(),
            10500,
            "expected all symbols, got a capped sample"
        );
        let structs = symbols
            .iter()
            .filter(|s| s.kind == crate::SymbolKind::Struct)
            .count();
        assert_eq!(structs, 100);
    }

    // Regression: a deletion-only incremental run must surface removal
    // counts across the facade stats boundary instead of reading as a
    // no-op ("Index up to date"). Modified-file cleanup must NOT count:
    // its symbols re-add in the same run.
    #[test]
    fn deletion_only_run_reports_removal_counts() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("fixture");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("alpha.py"), "def alpha():\n    pass\n").unwrap();
        std::fs::write(
            root.join("beta.py"),
            "def beta_one():\n    pass\n\n\ndef beta_two():\n    pass\n",
        )
        .unwrap();

        let settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();

        let seed = facade.index_directory(&root, false).unwrap();
        assert_eq!(seed.files_indexed, 2);
        assert_eq!(seed.files_removed, 0);

        std::fs::remove_file(root.join("beta.py")).unwrap();
        let stats = facade.index_directory(&root, false).unwrap();
        assert_eq!(stats.files_indexed, 0, "no files re-indexed");
        assert_eq!(stats.files_removed, 1, "deletion must surface");
        assert_eq!(
            stats.symbols_removed, 3,
            "beta.py carried <module> + two functions"
        );
    }

    // Regression: indexing with `workspace_root` set must not depend on the
    // process CWD. DiscoverStage normalizes discovered files to paths
    // relative to workspace_root (it has to, to compare them against the
    // index's stored rows), and READ used to open those as-is -- resolving
    // them against the CWD. Anywhere but the workspace root that read failed
    // for every file, and the run still returned Ok: `files_indexed` counted
    // the change set while `symbols_found` was 0, so an in-process embedder
    // got a silently empty index and no error. The CLI only escaped it by
    // always running from the workspace root.
    //
    // This test binary runs from the repo root, never the temp workspace, so
    // setting workspace_root is enough to reproduce it -- no chdir needed
    // (which would be unsound anyway, CWD being process-global while tests
    // run in parallel).
    #[test]
    fn indexing_with_workspace_root_set_does_not_depend_on_process_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/alpha.py"), "def alpha():\n    pass\n").unwrap();

        assert_ne!(
            std::env::current_dir().unwrap(),
            root,
            "precondition: CWD must differ from workspace_root or this proves nothing"
        );

        // The index lives outside the workspace so it cannot be confused for
        // indexable content, and so the assertions below speak only to reads.
        let outside = tempfile::tempdir().unwrap();
        let settings = Settings {
            index_path: outside.path().join("index"),
            workspace_root: Some(root.clone()),
            ..Default::default()
        };
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();

        let stats = facade.index_directory(&root, false).unwrap();
        assert_eq!(stats.files_indexed, 1, "the one source file is indexed");
        assert!(
            stats.symbols_found > 0,
            "reads must succeed: files_indexed without symbols_found is the \
             silent-empty-index signature this guards ({stats:?})"
        );
        assert!(
            facade
                .find_symbols_by_name("alpha", None)
                .iter()
                .any(|s| s.name.as_ref() == "alpha"),
            "the parsed symbol must be retrievable from the built index"
        );

        // Second pass: exercises the incremental lane. `disk_set` and
        // `indexed_set` now both contain the file, so
        // `DiscoverStage::is_modified` actually runs (the first pass only
        // ever hits the "new file" branch, which never calls it). Without
        // `workspace_root` also being honored there, this call fails
        // entirely -- `is_modified`'s CWD-relative reads error out of
        // `run_incremental` via `?`, turning one stale-mtime check into a
        // failure of the whole reindex.
        let stats2 = facade
            .index_directory(&root, false)
            .expect("second incremental pass must not fail on an unmodified file");
        assert_eq!(
            stats2.files_indexed, 0,
            "unmodified file must not be re-indexed"
        );
    }

    // Regression: force re-index of a not-yet-indexed file must still
    // succeed after remove_file errors stopped being swallowed.
    #[test]
    fn index_file_with_force_succeeds_on_unindexed_file() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };

        let source = dir.path().join("sample.rs");
        std::fs::write(&source, "fn main() {}\n").unwrap();

        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        let result = facade.index_file_with_force(&source, true);
        assert!(result.is_ok(), "force on unindexed file: {result:?}");
    }

    fn settings_with_broken_typescript(dir: &std::path::Path) -> Settings {
        let mut settings = Settings {
            index_path: dir.join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings
            .languages
            .get_mut("typescript")
            .expect("typescript registered by default")
            .parser_options
            .insert("function_wrappers".into(), serde_json::json!(42));
        settings
    }

    // Regression: a language whose parser cannot construct (malformed
    // parser_options) must fail the run, not report success with every
    // file of that language silently skipped.
    #[test]
    fn index_directory_fails_when_parser_construction_fails() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("src");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("app.ts"), "export function main() {}\n").unwrap();

        let settings = settings_with_broken_typescript(dir.path());
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();

        let result = facade.index_directory(&root, false);
        let err = result.expect_err("construction failure must fail the run");
        let msg = err.to_string();
        assert!(
            msg.contains("typescript") && msg.contains("function_wrappers"),
            "error must name the language and cause: {msg}"
        );
    }

    // A healthy language in the same run must not mask the broken one:
    // partial success still fails.
    #[test]
    fn index_directory_mixed_languages_still_fails_on_broken_language() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("src");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("lib.rs"), "pub fn alpha() {}\n").unwrap();
        std::fs::write(root.join("app.ts"), "export function main() {}\n").unwrap();

        let settings = settings_with_broken_typescript(dir.path());
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();

        let result = facade.index_directory(&root, false);
        assert!(
            result.is_err(),
            "run with a healthy language must still fail: {result:?}"
        );
    }

    // Regression: a failed re-index must not evict the file's old rows.
    // Cleanup used to commit before parse; a construction failure then
    // left the deletion standing (durable data loss until config fix).
    #[test]
    fn index_file_retains_old_rows_when_reindex_parse_fails() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("app.ts");
        std::fs::write(&source, "export function main() {}\n").unwrap();

        let seeded = {
            let settings = Settings {
                index_path: dir.path().join("index"),
                workspace_root: None,
                ..Default::default()
            };
            let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
            facade.index_file(&source).unwrap();
            facade.symbol_count()
        };
        assert!(seeded > 0, "seed must index symbols");

        std::fs::write(
            &source,
            "export function main() {}\nexport function extra() {}\n",
        )
        .unwrap();

        let settings = settings_with_broken_typescript(dir.path());
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        facade
            .index_file(&source)
            .expect_err("construction failure must surface");
        assert_eq!(
            facade.symbol_count(),
            seeded,
            "failed re-index must leave the old rows in place"
        );
    }

    // Same invariant on the directory incremental path: the modified
    // file's rows survive a run whose parser cannot construct.
    #[test]
    fn index_directory_retains_old_rows_when_reindex_construction_fails() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("src");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("lib.rs"), "pub fn alpha() {}\n").unwrap();
        std::fs::write(root.join("app.ts"), "export function main() {}\n").unwrap();

        let seeded = {
            let settings = Settings {
                index_path: dir.path().join("index"),
                workspace_root: None,
                ..Default::default()
            };
            let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
            facade.index_directory(&root, false).unwrap();
            facade.symbol_count()
        };
        assert!(seeded > 0, "seed must index symbols");

        std::fs::write(
            root.join("app.ts"),
            "export function main() {}\nexport function extra() {}\n",
        )
        .unwrap();
        // Discover's fast path skips same-second rewrites on stored mtime;
        // push mtime forward so the file registers as modified.
        std::fs::File::options()
            .write(true)
            .open(root.join("app.ts"))
            .unwrap()
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(2))
            .unwrap();

        let settings = settings_with_broken_typescript(dir.path());
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        facade
            .index_directory(&root, false)
            .expect_err("construction failure must fail the run");
        assert_eq!(
            facade.symbol_count(),
            seeded,
            "failed incremental run must leave the modified file's rows in place"
        );
    }

    // Lexical-this walk, end to end through the real js parser: the
    // story's minimized reproducer. The arrow shadows the method's name;
    // the persisted edge must target the ClassMember method, never the
    // arrow itself.
    #[test]
    fn js_arrow_this_shadow_resolves_to_method_not_self_loop() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("widget.js");
        std::fs::write(
            &source,
            "class Widget {\n  render() {\n    const render = () => this.render();\n    return render;\n  }\n}\n",
        )
        .unwrap();

        let settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        facade.index_file(&source).unwrap();

        let arrow = facade
            .find_symbols_by_name("render", None)
            .into_iter()
            .find(|s| s.kind == SymbolKind::Function)
            .expect("arrow symbol indexed");
        let callees = facade.get_called_functions(arrow.id);
        assert_eq!(
            callees.len(),
            1,
            "arrow must call exactly the lexical method: {callees:?}"
        );
        assert_eq!(callees[0].kind, SymbolKind::Method, "callee is the method");
        assert_ne!(callees[0].id, arrow.id, "never a self-loop");
    }

    // TypeScript twin of the lexical-this lock: modifiers and a return
    // type must not break the barrier-to-member range equality the walk
    // depends on.
    #[test]
    fn ts_arrow_this_shadow_resolves_to_method_not_self_loop() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("widget.ts");
        std::fs::write(
            &source,
            "class Widget {\n  private render(): number {\n    const render = () => this.render();\n    return render();\n  }\n}\n",
        )
        .unwrap();

        let settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        facade.index_file(&source).unwrap();

        let arrow = facade
            .find_symbols_by_name("render", None)
            .into_iter()
            .find(|s| s.kind == SymbolKind::Function)
            .expect("arrow symbol indexed");
        let callees = facade.get_called_functions(arrow.id);
        assert_eq!(
            callees.len(),
            1,
            "arrow must call exactly the lexical method: {callees:?}"
        );
        assert_eq!(callees[0].kind, SymbolKind::Method, "callee is the method");
        assert_ne!(callees[0].id, arrow.id, "never a self-loop");
    }

    // Python twin: a nested def without its own `self` parameter
    // captures the enclosing method's `self` lexically, so the innermost
    // this-barrier is the method. The nested def shadows the method's
    // name, so a scope-lookup resolution would self-loop.
    #[test]
    fn py_nested_def_self_call_resolves_to_method_not_self_loop() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("widget.py");
        std::fs::write(
            &source,
            "class Widget:\n    def render(self):\n        def render():\n            return self.render()\n        return render\n",
        )
        .unwrap();

        let settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        facade.index_file(&source).unwrap();

        let mut renders = facade.find_symbols_by_name("render", None);
        renders.sort_by_key(|s| s.range.start_line);
        assert_eq!(
            renders.len(),
            2,
            "method and nested def both indexed: {renders:?}"
        );
        let method_id = renders[0].id;
        let nested_id = renders[1].id;

        let callees = facade.get_called_functions(nested_id);
        assert_eq!(
            callees.len(),
            1,
            "nested def must call exactly the lexical method: {callees:?}"
        );
        assert_eq!(callees[0].id, method_id, "callee is the enclosing method");
        assert_ne!(callees[0].id, nested_id, "never a self-loop");
    }

    // A nested def binding its own `self` is its own barrier: the name is
    // rebound, the enclosing method does not own that `self`, and the call
    // fails closed rather than resolving to the shadowed member.
    #[test]
    fn py_nested_def_rebinding_self_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("widget.py");
        std::fs::write(
            &source,
            "class Widget:\n    def keep(self, x):\n        def keep(self):\n            return self.keep(x)\n        return keep\n",
        )
        .unwrap();

        let settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        facade.index_file(&source).unwrap();

        let mut keeps = facade.find_symbols_by_name("keep", None);
        keeps.sort_by_key(|s| s.range.start_line);
        assert_eq!(
            keeps.len(),
            2,
            "method and nested def both indexed: {keeps:?}"
        );

        let callees = facade.get_called_functions(keeps[1].id);
        assert!(
            callees.is_empty(),
            "a rebound `self` must fail closed: {callees:?}"
        );
    }

    // A decorated method nests its `function_definition` inside a
    // `decorated_definition`, so the barrier span and the member symbol's
    // own range must still agree for the walk to land.
    #[test]
    fn py_decorated_method_barrier_matches_member_range() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("widget.py");
        std::fs::write(
            &source,
            "class Widget:\n    @property\n    def value(self):\n        def value():\n            return self.compute()\n        return value\n\n    def compute(self):\n        return 1\n",
        )
        .unwrap();

        let settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        facade.index_file(&source).unwrap();

        let compute_id = facade
            .find_symbols_by_name("compute", None)
            .first()
            .expect("compute indexed")
            .id;
        let mut values = facade.find_symbols_by_name("value", None);
        values.sort_by_key(|s| s.range.start_line);
        assert_eq!(values.len(), 2, "method and nested def indexed: {values:?}");

        let callees = facade.get_called_functions(values[1].id);
        assert_eq!(
            callees.len(),
            1,
            "decorated method must still own the nested def's `self`: {callees:?}"
        );
        assert_eq!(callees[0].id, compute_id, "callee is the sibling member");
    }

    // A comment inside the parameter list is its first named child, ahead
    // of `self`. The method must still register as a barrier, or every
    // nested def under a lint-suppressed signature fails closed.
    #[test]
    fn py_comment_before_self_parameter_still_barriers() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("widget.py");
        std::fs::write(
            &source,
            "class Widget:\n    def build(  # noqa\n        self, x\n    ):\n        def inner(schema):\n            return self.other(schema)\n        return inner\n\n    def other(self, s):\n        return 1\n",
        )
        .unwrap();

        let settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        facade.index_file(&source).unwrap();

        let inner_id = facade
            .find_symbols_by_name("inner", None)
            .first()
            .expect("nested def indexed")
            .id;
        let other_id = facade
            .find_symbols_by_name("other", None)
            .first()
            .expect("sibling member indexed")
            .id;

        let callees = facade.get_called_functions(inner_id);
        assert_eq!(
            callees.len(),
            1,
            "comment-led parameter list must not break the barrier: {callees:?}"
        );
        assert_eq!(callees[0].id, other_id, "callee is the sibling member");
    }

    // A lambda whose own parameter is named `self` rebinds the name, so it
    // owns its `self` exactly as a def would. Without a barrier of its own
    // the walk would run past it to the enclosing method and resolve a name
    // that never referred to the instance.
    #[test]
    fn py_lambda_rebinding_self_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("widget.py");
        std::fs::write(
            &source,
            "class Widget:\n    def m(self):\n        def outer(x):\n            f = lambda self: self.other()\n            return f\n        return outer\n\n    def other(self):\n        return 1\n",
        )
        .unwrap();

        let settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        facade.index_file(&source).unwrap();

        let other_id = facade
            .find_symbols_by_name("other", None)
            .first()
            .expect("sibling member indexed")
            .id;
        for sym in facade.find_symbols_by_name("outer", None) {
            let callees = facade.get_called_functions(sym.id);
            assert!(
                !callees.iter().any(|c| c.id == other_id),
                "a lambda-rebound `self` must not reach the enclosing method: {callees:?}"
            );
        }
    }

    // `cls` is the second alias in the vocabulary: a classmethod owns its
    // `cls` and is a barrier, so a nested def capturing it reaches the
    // classmethod's class member.
    #[test]
    fn py_classmethod_cls_capture_resolves_to_member() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("widget.py");
        std::fs::write(
            &source,
            "class Widget:\n    @classmethod\n    def make(cls):\n        def build():\n            return cls.helper()\n        return build\n\n    @classmethod\n    def helper(cls):\n        return 1\n",
        )
        .unwrap();

        let settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        facade.index_file(&source).unwrap();

        let helper_id = facade
            .find_symbols_by_name("helper", None)
            .first()
            .expect("classmethod member indexed")
            .id;
        let build_id = facade
            .find_symbols_by_name("build", None)
            .first()
            .expect("nested def indexed")
            .id;

        let callees = facade.get_called_functions(build_id);
        assert_eq!(
            callees.len(),
            1,
            "nested def must reach the classmethod's member via `cls`: {callees:?}"
        );
        assert_eq!(
            callees[0].id, helper_id,
            "callee is the sibling classmethod"
        );
    }

    // A php enum is a container like a class: its methods carry class
    // evidence, so a `$this` call between them resolves. The class in the
    // same fixture is the control — it already resolves today.
    #[test]
    fn php_enum_method_self_call_resolves_to_sibling_member() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("status.php");
        std::fs::write(
            &source,
            "<?php\nenum Status: string {\n    case pending = 'pending';\n\n    public function description(): string { return 'd'; }\n\n    public function toArray() {\n        return ['description' => $this->description()];\n    }\n}\n\nclass C {\n    public function alpha() { return $this->beta(); }\n    public function beta() { return 1; }\n}\n",
        )
        .unwrap();

        let settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        facade.index_file(&source).unwrap();

        // Control: the class arm resolves today.
        let alpha_id = facade
            .find_symbols_by_name("alpha", None)
            .first()
            .expect("class method indexed")
            .id;
        let beta_id = facade
            .find_symbols_by_name("beta", None)
            .first()
            .expect("class method indexed")
            .id;
        let control = facade.get_called_functions(alpha_id);
        assert_eq!(
            control.iter().map(|c| c.id).collect::<Vec<_>>(),
            vec![beta_id],
            "control: class `$this` call must resolve"
        );

        let to_array_id = facade
            .find_symbols_by_name("toArray", None)
            .first()
            .expect("enum method indexed")
            .id;
        let description_id = facade
            .find_symbols_by_name("description", None)
            .first()
            .expect("enum method indexed")
            .id;
        let callees = facade.get_called_functions(to_array_id);
        assert_eq!(
            callees.iter().map(|c| c.id).collect::<Vec<_>>(),
            vec![description_id],
            "enum `$this` call must resolve to the sibling member"
        );
    }

    // The enum symbol itself must exist and carry the Enum kind, matching
    // the vocabulary java/kotlin/swift/rust already emit. Before the
    // container arm the symbol was absent entirely.
    #[test]
    fn php_enum_indexes_as_enum_kind_with_members_defined() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("status.php");
        std::fs::write(
            &source,
            "<?php\nenum Status: string {\n    case pending = 'pending';\n\n    public function description(): string { return 'd'; }\n}\n",
        )
        .unwrap();

        let settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        facade.index_file(&source).unwrap();

        let status = facade
            .find_symbols_by_name("Status", None)
            .into_iter()
            .next()
            .expect("enum symbol indexed");
        assert_eq!(
            status.kind,
            SymbolKind::Enum,
            "php enum takes the Enum kind"
        );

        let deps = facade.get_dependencies(status.id);
        let defined = deps
            .get(&RelationKind::Defines)
            .cloned()
            .unwrap_or_default();
        assert!(
            defined.iter().any(|s| s.name.as_ref() == "description"),
            "enum members are Defines targets: {defined:?}"
        );
    }

    // php enums implement interfaces (the laravel witness is
    // `enum ArrayableStatus: string implements Arrayable`), so the
    // interface clause must be read on the enum arm too.
    #[test]
    fn php_enum_implements_clause_emits_edge() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("status.php");
        std::fs::write(
            &source,
            "<?php\ninterface Arrayable {\n    public function toArray();\n}\n\nenum Status: string implements Arrayable {\n    case pending = 'pending';\n\n    public function toArray() { return []; }\n}\n",
        )
        .unwrap();

        let settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        facade.index_file(&source).unwrap();

        let status_id = facade
            .find_symbols_by_name("Status", None)
            .first()
            .expect("enum symbol indexed")
            .id;
        let implemented = facade.get_implemented_traits(status_id);
        assert!(
            implemented.iter().any(|s| s.name.as_ref() == "Arrayable"),
            "enum implements clause must emit an edge: {implemented:?}"
        );
    }

    // Enum cases are members: Constant kind, scoped to the enum, reachable
    // as Defines targets. Matches rust enum_variant / kotlin and swift
    // enum_entry.
    #[test]
    fn php_enum_case_indexes_as_constant_member() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("status.php");
        std::fs::write(
            &source,
            "<?php\nenum Status: string {\n    case pending = 'pending';\n\n    public function d(): string { return 'd'; }\n}\n",
        )
        .unwrap();

        let settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        facade.index_file(&source).unwrap();

        let pending = facade
            .find_symbols_by_name("pending", None)
            .into_iter()
            .next()
            .expect("enum case indexed");
        assert_eq!(
            pending.kind,
            SymbolKind::Constant,
            "enum case takes the Constant kind"
        );

        let status_id = facade
            .find_symbols_by_name("Status", None)
            .first()
            .expect("enum symbol indexed")
            .id;
        let deps = facade.get_dependencies(status_id);
        let defined = deps
            .get(&RelationKind::Defines)
            .cloned()
            .unwrap_or_default();
        assert!(
            defined.iter().any(|s| s.name.as_ref() == "pending"),
            "enum case is a Defines target of its enum: {defined:?}"
        );
    }

    // `case` is ambiguous in php: an enum case is a member, a switch case
    // is control flow. Only the former is a symbol. A pure (unbacked) case
    // is a member too.
    #[test]
    fn php_pure_enum_case_is_a_symbol_and_switch_case_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("mixed.php");
        std::fs::write(
            &source,
            "<?php\nenum Flag {\n    case bare;\n}\n\nfunction pick($x) {\n    switch ($x) {\n        case NOTASYMBOL:\n            return 1;\n    }\n    return 0;\n}\n",
        )
        .unwrap();

        let settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        facade.index_file(&source).unwrap();

        let bare = facade
            .find_symbols_by_name("bare", None)
            .into_iter()
            .next()
            .expect("unbacked enum case indexed");
        assert_eq!(bare.kind, SymbolKind::Constant, "pure case is a Constant");

        assert!(
            facade.find_symbols_by_name("NOTASYMBOL", None).is_empty(),
            "a switch case is control flow, not a member"
        );
    }

    // Single-file path (watcher reindex): the error names the language,
    // not an anonymous parse failure with an empty path.
    #[test]
    fn index_file_names_language_on_construction_failure() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("app.ts");
        std::fs::write(&source, "export function main() {}\n").unwrap();

        let settings = settings_with_broken_typescript(dir.path());
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();

        let err = facade
            .index_file(&source)
            .expect_err("construction failure must surface");
        let msg = err.to_string();
        assert!(
            msg.contains("cannot initialize typescript parser"),
            "error must carry the typed construction message: {msg}"
        );
    }

    fn test_facade(dir: &tempfile::TempDir) -> IndexFacade {
        let settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        IndexFacade::new(std::sync::Arc::new(settings)).unwrap()
    }

    /// Like [`test_facade`], but registers a valid, on-disk
    /// `indexing.indexed_paths` entry, so a `paths: None` reindex (force or
    /// not) has a rebuild source and does not trip the refuse-before-cost /
    /// skip-quietly guards in [`reindex_locked`].
    fn test_facade_with_indexed_path(dir: &tempfile::TempDir) -> IndexFacade {
        let registered = dir.path().join("registered");
        std::fs::create_dir_all(&registered).unwrap();
        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings
            .add_indexed_path(registered)
            .expect("register indexed path");
        IndexFacade::new(std::sync::Arc::new(settings)).unwrap()
    }

    // Covers `adopt_reindex_gate` as a primitive in isolation: it drives the
    // gate carry-over call directly rather than through
    // `HotReloadWatcher::check_and_reload`, so it does NOT exercise the
    // production wiring that actually had the facade-swap race (the real
    // wiring is covered by
    // `watcher::hot_reload::tests::check_and_reload_preserves_permit_held_across_swap`,
    // which drives `check_and_reload` end-to-end against a real on-disk
    // index).
    #[tokio::test]
    async fn adopt_reindex_gate_replaces_the_gate_handle() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let facade = Arc::new(tokio::sync::RwLock::new(test_facade(&dir_a)));

        // Simulate an in-flight `reindex_locked` call holding the permit.
        let held_permit = {
            let indexer = facade.read().await;
            indexer.reindex_gate()
        };
        let _permit = held_permit.try_acquire_owned().unwrap();

        // Simulate `HotReloadWatcher::check_and_reload`'s wholesale facade
        // replacement, carrying the outgoing gate into the replacement
        // BEFORE assigning it into the shared lock.
        let mut new_facade = test_facade(&dir_b);
        {
            let mut guard = facade.write().await;
            new_facade.adopt_reindex_gate(guard.reindex_gate());
            *guard = new_facade;
        }

        // A concurrent caller reading the gate handle after the swap must
        // still observe the permit as held.
        let gate_after_swap = {
            let indexer = facade.read().await;
            indexer.reindex_gate()
        };
        assert!(
            gate_after_swap.try_acquire_owned().is_err(),
            "permit held before the swap must still gate callers after it"
        );
    }

    // ── Phase 2 watchdog ─────────────────────────────────────────────────

    use std::sync::atomic::{AtomicU32, Ordering};

    // Advances virtual time in small steps so every intermediate `sleep`
    // deadline is actually crossed (a single large `advance` can outrun
    // deadlines the task hasn't rescheduled yet, since each `sleep` for the
    // next interval is only set up once the task resumes and runs past the
    // previous one).
    async fn advance_steps(steps: u32, unit: std::time::Duration) {
        for _ in 0..steps {
            tokio::time::advance(unit).await;
            tokio::task::yield_now().await;
        }
    }

    // The watchdog must fire, and keep re-firing indefinitely, once the
    // guarded work outruns the threshold — not just a bounded handful of
    // times before going silent. Uses tokio's paused virtual clock so the
    // test does not actually sleep for minutes.
    //
    // The backoff schedule (see `watchdog_backoff_widens_then_caps_hourly`)
    // means firings are not evenly spaced, so this asserts a strict
    // increase across two windows sized to the widest possible gap (the
    // capped interval) rather than assuming one firing per threshold tick.
    #[tokio::test(start_paused = true)]
    async fn watchdog_fires_repeatedly_past_threshold() {
        let threshold = std::time::Duration::from_millis(10);
        let count = Arc::new(AtomicU32::new(0));
        let count_clone = Arc::clone(&count);

        let _guard = spawn_reindex_watchdog_with(threshold, move |_elapsed| {
            count_clone.fetch_add(1, Ordering::SeqCst);
        });

        // Each window is 12 threshold-units (120ms), double the 6x-threshold
        // backoff cap (60ms) — the widest possible gap between firings once
        // the interval has widened — so each window is guaranteed to
        // contain at least one firing regardless of schedule phase.
        advance_steps(12, threshold).await;
        let after_first_window = count.load(Ordering::SeqCst);
        assert!(
            after_first_window >= 1,
            "watchdog should have fired at least once past the threshold, got {after_first_window}"
        );

        advance_steps(12, threshold).await;
        assert!(
            count.load(Ordering::SeqCst) > after_first_window,
            "watchdog must keep firing indefinitely, not a bounded number of times"
        );
    }

    // The firing schedule must widen (10m -> 20m -> 40m) and then cap at
    // hourly, scaled here to a 10ms base threshold, rather than firing on a
    // flat cadence forever.
    #[tokio::test(start_paused = true)]
    async fn watchdog_backoff_widens_then_caps_hourly() {
        let threshold = std::time::Duration::from_millis(10);
        let fire_times = Arc::new(Mutex::new(Vec::<std::time::Duration>::new()));
        let fire_times_clone = Arc::clone(&fire_times);

        let _guard = spawn_reindex_watchdog_with(threshold, move |elapsed| {
            fire_times_clone.lock().unwrap().push(elapsed);
        });

        // Enough virtual time for 5 firings under the widening schedule:
        // threshold, +2x, +4x, +cap, +cap (see arithmetic below).
        advance_steps(20, threshold).await;

        let times = fire_times.lock().unwrap().clone();
        assert!(
            times.len() >= 5,
            "expected at least 5 firings within the advanced window, got {}",
            times.len()
        );

        let cap = watchdog_backoff_cap(threshold);
        assert_eq!(times[0], threshold, "first firing at the base threshold");
        assert_eq!(
            times[1],
            threshold + threshold * 2,
            "second interval widens to 2x threshold"
        );
        assert_eq!(
            times[2],
            threshold + threshold * 2 + threshold * 4,
            "third interval widens to 4x threshold"
        );
        assert_eq!(
            times[3],
            times[2] + cap,
            "fourth interval is capped at 6x threshold (hourly-equivalent)"
        );
        assert_eq!(
            times[4],
            times[3] + cap,
            "subsequent intervals stay fixed at the cap, not uncapped"
        );
    }

    // The watchdog must NOT fire when the guarded work completes (guard
    // dropped) before the threshold elapses, even if time is later advanced
    // past the threshold.
    #[tokio::test(start_paused = true)]
    async fn watchdog_does_not_fire_before_threshold() {
        let threshold = std::time::Duration::from_millis(10);
        let count = Arc::new(AtomicU32::new(0));
        let count_clone = Arc::clone(&count);

        {
            let _guard = spawn_reindex_watchdog_with(threshold, move |_elapsed| {
                count_clone.fetch_add(1, Ordering::SeqCst);
            });
            // "Work" finishes well inside the threshold; guard drops here.
            tokio::time::advance(threshold / 2).await;
            tokio::task::yield_now().await;
        }

        // Advance well past the threshold after the guard is already gone.
        tokio::time::advance(threshold * 5).await;
        tokio::task::yield_now().await;

        assert_eq!(
            count.load(Ordering::SeqCst),
            0,
            "watchdog must not fire once the guarded work completed early"
        );
    }

    // Discriminates the drop-guard requirement from a manual `.abort()`
    // placed only on the success path: the guard is dropped by an early
    // `?`/error-path return (scope exit), not by an explicit abort call
    // after a successful await. A manual-abort-after-`??` implementation
    // would skip cleanup here and leak the watchdog task.
    #[tokio::test(start_paused = true)]
    async fn watchdog_cancelled_on_error_path() {
        let threshold = std::time::Duration::from_millis(10);
        let count = Arc::new(AtomicU32::new(0));
        let count_clone = Arc::clone(&count);

        fn fallible_scope(
            threshold: std::time::Duration,
            on_fire: impl Fn(std::time::Duration) + Send + 'static,
        ) -> Result<(), &'static str> {
            let _guard = spawn_reindex_watchdog_with(threshold, on_fire);
            // Simulate the `??` error-propagation exit out of phase 2:
            // the guard must still be dropped (and the watchdog aborted)
            // on this early return, not just on a success path.
            Err("simulated phase 2 failure")?;
            Ok(())
        }

        let result = fallible_scope(threshold, move |_elapsed| {
            count_clone.fetch_add(1, Ordering::SeqCst);
        });
        assert!(result.is_err());

        // Give the aborted task's cancellation a chance to land, then
        // advance well past the threshold. If the guard had failed to
        // cancel the task, this would fire.
        tokio::task::yield_now().await;
        tokio::time::advance(threshold * 5).await;
        tokio::task::yield_now().await;

        assert_eq!(
            count.load(Ordering::SeqCst),
            0,
            "watchdog must be cancelled on the error-path scope exit, not just on success"
        );
    }

    // --- Upstream codanna v0.12.0: additional tests below ---

    // Lane-parity lock for the inheritance-witness arm: a bare call to a
    // member the caller's class inherits resolves to the imported
    // parent's member — never the same-name decoy that sorts first —
    // identically in the force lane and the incremental lane. History:
    // before the module_path round-trip fix the incremental lane
    // first-picked the decoy while the force lane failed closed; before
    // the witness arm both lanes failed closed.
    #[test]
    fn incremental_lane_matches_fresh_verdict_on_receiverless_member_call() {
        for force in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let src = dir.path().join("src");
            for pkg in ["z", "b", "c"] {
                std::fs::create_dir_all(src.join(pkg)).unwrap();
            }
            std::fs::write(
                src.join("z/Base.java"),
                "package z;\npublic class Base { protected void helper() { } }\n",
            )
            .unwrap();
            std::fs::write(
                src.join("b/Child.java"),
                "package b;\nimport z.Base;\npublic class Child extends Base { public void run() { helper(); } }\n",
            )
            .unwrap();
            std::fs::write(
                src.join("c/Other.java"),
                "package c;\npublic class Other { protected void helper() { } }\n",
            )
            .unwrap();

            let settings = Settings {
                index_path: dir.path().join("index"),
                workspace_root: None,
                ..Default::default()
            };
            let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
            facade.index_directory(&src, force).unwrap();

            let runs = facade.find_symbols_by_name("run", None);
            assert_eq!(runs.len(), 1, "one run symbol expected (force={force})");
            let callees = facade.get_called_functions(runs[0].id);
            let picked: Vec<String> = callees
                .iter()
                .map(|s| {
                    format!(
                        "{}@{}",
                        s.name,
                        facade.get_file_path(s.file_id).unwrap_or_default()
                    )
                })
                .collect();
            assert_eq!(
                callees.len(),
                1,
                "inherited bare call must resolve on the witness (force={force}), got: {picked:?}"
            );
            let path = facade.get_file_path(callees[0].file_id).unwrap_or_default();
            assert!(
                callees[0].name.as_ref() == "helper"
                    && std::path::Path::new(&path).ends_with("z/Base.java"),
                "must resolve to the inherited parent's member, not the decoy \
                 (force={force}), got: {picked:?}"
            );
        }
    }

    // Inheritance-witness arm, kotlin same-package shape (the ktor
    // witness class): the parent is not imported, so the hop resolves
    // through the exactly-one same-module Class survivor — the same
    // evidence the Extends edge itself resolves through.
    #[test]
    fn kotlin_bare_call_to_inherited_member_resolves_on_witness() {
        for force in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let src = dir.path().join("src");
            std::fs::create_dir_all(&src).unwrap();
            std::fs::write(
                src.join("Base.kt"),
                "package p\n\nopen class Base {\n    protected fun helper() {\n    }\n}\n",
            )
            .unwrap();
            std::fs::write(
                src.join("Child.kt"),
                "package p\n\nclass Child : Base() {\n    fun run() {\n        helper()\n    }\n}\n",
            )
            .unwrap();

            let settings = Settings {
                index_path: dir.path().join("index"),
                workspace_root: None,
                ..Default::default()
            };
            let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
            facade.index_directory(&src, force).unwrap();

            let runs = facade.find_symbols_by_name("run", None);
            assert_eq!(runs.len(), 1, "one run symbol expected (force={force})");
            let callees = facade.get_called_functions(runs[0].id);
            let picked: Vec<String> = callees
                .iter()
                .map(|s| {
                    format!(
                        "{}@{}",
                        s.name,
                        facade.get_file_path(s.file_id).unwrap_or_default()
                    )
                })
                .collect();
            assert_eq!(
                callees.len(),
                1,
                "inherited bare call must resolve on the witness (force={force}), got: {picked:?}"
            );
            let path = facade.get_file_path(callees[0].file_id).unwrap_or_default();
            assert!(
                callees[0].name.as_ref() == "helper" && path.ends_with("Base.kt"),
                "must resolve to the superclass member (force={force}), got: {picked:?}"
            );
        }
    }

    // Slice 1b tracer bullet: an inherited `self.helper()` whose member
    // lives in the parent's file resolves on the inheritance walk from
    // the self-form miss path — to the parent's member, never the
    // same-name decoy. Production lanes only: fresh (auto-force shape),
    // then a seeded incremental re-index of the consumer. Python module
    // identity is path-derived, so incremental-on-empty (a lane the
    // facade's auto-force forbids anyway) degenerates and locks nothing.
    #[test]
    fn python_inherited_self_call_resolves_on_walk() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let pkg = src.join("pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(pkg.join("__init__.py"), "").unwrap();
        std::fs::write(
            pkg.join("base.py"),
            "class Base:\n    def helper(self):\n        pass\n",
        )
        .unwrap();
        let consumer = "from pkg.base import Base\n\n\nclass Child(Base):\n    def run(self):\n        self.helper()\n";
        std::fs::write(pkg.join("child.py"), consumer).unwrap();
        std::fs::write(
            pkg.join("other.py"),
            "class Other:\n    def helper(self):\n        pass\n",
        )
        .unwrap();

        let settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();

        let assert_resolves = |facade: &IndexFacade, leg: &str| {
            let runs = facade.find_symbols_by_name("run", None);
            assert_eq!(runs.len(), 1, "one run symbol expected ({leg})");
            let callees = facade.get_called_functions(runs[0].id);
            let picked: Vec<String> = callees
                .iter()
                .map(|s| {
                    format!(
                        "{}@{}",
                        s.name,
                        facade.get_file_path(s.file_id).unwrap_or_default()
                    )
                })
                .collect();
            assert!(
                callees.iter().any(|s| s.name.as_ref() == "helper"
                    && facade
                        .get_file_path(s.file_id)
                        .unwrap_or_default()
                        .ends_with("base.py")),
                "inherited self-form call must resolve to the parent's member \
                 ({leg}), got: {picked:?}"
            );
        };

        facade.index_directory(&src, true).unwrap();
        assert_resolves(&facade, "fresh");

        // Touch only the consumer; the parent and decoy stay unchanged.
        std::fs::write(pkg.join("child.py"), format!("{consumer}\n# touched\n")).unwrap();
        std::fs::File::options()
            .write(true)
            .open(pkg.join("child.py"))
            .unwrap()
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5))
            .unwrap();
        facade.index_directory(&src, false).unwrap();
        assert_resolves(&facade, "seeded incremental");
    }

    // Slice 1b, kotlin twin: an explicit `this.helper()` whose member is
    // inherited resolves on the walk — to the superclass member, never
    // the same-name decoy in an unrelated class. Production lanes:
    // fresh, then seeded incremental re-index of the consumer.
    #[test]
    fn kotlin_inherited_this_call_resolves_on_walk() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("Base.kt"),
            "package p\n\nopen class Base {\n    protected fun helper() {\n    }\n}\n",
        )
        .unwrap();
        let consumer = "package p\n\nclass Child : Base() {\n    fun run() {\n        this.helper()\n    }\n}\n";
        std::fs::write(src.join("Child.kt"), consumer).unwrap();
        std::fs::write(
            src.join("Other.kt"),
            "package p\n\nclass Other {\n    internal fun helper() {\n    }\n}\n",
        )
        .unwrap();

        let settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();

        let assert_resolves = |facade: &IndexFacade, leg: &str| {
            let runs = facade.find_symbols_by_name("run", None);
            assert_eq!(runs.len(), 1, "one run symbol expected ({leg})");
            let callees = facade.get_called_functions(runs[0].id);
            let picked: Vec<String> = callees
                .iter()
                .map(|s| {
                    format!(
                        "{}@{}",
                        s.name,
                        facade.get_file_path(s.file_id).unwrap_or_default()
                    )
                })
                .collect();
            assert!(
                callees.iter().any(|s| s.name.as_ref() == "helper"
                    && facade
                        .get_file_path(s.file_id)
                        .unwrap_or_default()
                        .ends_with("Base.kt")),
                "inherited this-call must resolve to the superclass member \
                 ({leg}), got: {picked:?}"
            );
        };

        facade.index_directory(&src, true).unwrap();
        assert_resolves(&facade, "fresh");

        std::fs::write(src.join("Child.kt"), format!("{consumer}\n// touched\n")).unwrap();
        std::fs::File::options()
            .write(true)
            .open(src.join("Child.kt"))
            .unwrap()
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5))
            .unwrap();
        facade.index_directory(&src, false).unwrap();
        assert_resolves(&facade, "seeded incremental");
    }

    // Found-arm member gate: a bare call whose sole same-language
    // candidate is another class's member — no receiver, no import, no
    // inheritance witness — fails closed. Module identity plus
    // candidate count is not evidence for a member pick; the same rule
    // already gates the Ambiguous path in `disambiguate`.
    #[test]
    fn java_bare_cross_file_member_pick_fails_closed_without_witness() {
        for force in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let src = dir.path().join("src");
            std::fs::create_dir_all(&src).unwrap();
            std::fs::write(
                src.join("Widget.java"),
                "package p;\npublic class Widget { public void setup() { } }\n",
            )
            .unwrap();
            std::fs::write(
                src.join("Factory.java"),
                "package p;\npublic class Factory { public void make() { setup(); } }\n",
            )
            .unwrap();

            let settings = Settings {
                index_path: dir.path().join("index"),
                workspace_root: None,
                ..Default::default()
            };
            let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
            facade.index_directory(&src, force).unwrap();

            let makes = facade.find_symbols_by_name("make", None);
            assert_eq!(makes.len(), 1, "one make symbol expected (force={force})");
            let callees = facade.get_called_functions(makes[0].id);
            let picked: Vec<String> = callees
                .iter()
                .map(|s| {
                    format!(
                        "{}@{}",
                        s.name,
                        facade.get_file_path(s.file_id).unwrap_or_default()
                    )
                })
                .collect();
            assert!(
                callees.is_empty(),
                "unwitnessed cross-file member pick must fail closed \
                 (force={force}), got: {picked:?}"
            );
        }
    }

    // Receiver-carrying exemption, both directions: a binding-inferred
    // receiver whose type places the member on the chain is class
    // evidence and survives the Found-arm gate; a chain-mismatched
    // receiver dies (pre-gate, at the instance-type check). TypeScript
    // fixture: its binding channel emits the name-to-type shape from
    // `const w = new Widget()`, and its class members are tier-3
    // visible cross-module, so the row reaches the Found arm (python
    // methods are not Public at tier 3 and detour to the typed-receiver
    // global path; kotlin records expression-text types; java's
    // `collect_variable_types` is a stub). No import statement: import
    // identity must not mask the receiver evidence under test.
    #[test]
    fn receiver_typed_member_call_survives_gate_and_mismatch_dies() {
        for force in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let src = dir.path().join("src");
            std::fs::create_dir_all(&src).unwrap();
            std::fs::write(
                src.join("widget.ts"),
                "export class Widget {\n    setup(): void {\n    }\n}\n",
            )
            .unwrap();
            std::fs::write(
                src.join("gadget.ts"),
                "export class Gadget {\n    frob(): void {\n    }\n}\n",
            )
            .unwrap();
            std::fs::write(
                src.join("factory.ts"),
                "export function good(): void {\n    const w = new Widget();\n    w.setup();\n}\n\nexport function bad(): void {\n    const g = new Gadget();\n    g.setup();\n}\n",
            )
            .unwrap();

            let settings = Settings {
                index_path: dir.path().join("index"),
                workspace_root: None,
                ..Default::default()
            };
            let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
            facade.index_directory(&src, force).unwrap();

            let named = |name: &str| {
                let syms = facade.find_symbols_by_name(name, None);
                assert_eq!(syms.len(), 1, "one {name} symbol expected (force={force})");
                syms.into_iter().next().unwrap()
            };

            let good_callees = facade.get_called_functions(named("good").id);
            assert!(
                good_callees.iter().any(|s| s.name.as_ref() == "setup"
                    && facade
                        .get_file_path(s.file_id)
                        .unwrap_or_default()
                        .ends_with("widget.ts")),
                "chain-verified receiver call must survive the gate \
                 (force={force}), got: {good_callees:?}"
            );

            let bad_callees = facade.get_called_functions(named("bad").id);
            assert!(
                !bad_callees.iter().any(|s| s.name.as_ref() == "setup"),
                "chain-mismatched receiver call must fail closed \
                 (force={force}), got: {bad_callees:?}"
            );
        }
    }

    // Cross-file same-type member: a self-form call whose member is
    // defined in another file of the SAME type (rust split impl
    // blocks) resolves on the named-ClassMember match — caller and
    // member both declare membership in Widget — behind exactly-one
    // same-language discipline and the same-tree constraint. The
    // Other.setup decoy is filtered by the named match. Production
    // lanes only, and the indexed path is PRE-REGISTERED in settings:
    // rust module identity is path-derived and the List lane has no
    // walk root, so its strip base comes from the registered indexed
    // paths — exactly the shape production incremental runs have
    // (invariant: bare test contexts without registered paths
    // degenerate to module None and the arm correctly fails closed).
    #[test]
    fn rust_split_impl_self_call_resolves_on_named_member() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("widget.rs"),
            "pub struct Widget {}\n\nimpl Widget {\n    pub fn setup(&self) {\n    }\n}\n",
        )
        .unwrap();
        let consumer = "use crate::widget::Widget;\n\nimpl Widget {\n    pub fn make(&self) {\n        self.setup();\n    }\n}\n";
        std::fs::write(src.join("consumer.rs"), consumer).unwrap();
        std::fs::write(
            src.join("other.rs"),
            "pub struct Other {}\n\nimpl Other {\n    pub fn setup(&self) {\n    }\n}\n",
        )
        .unwrap();

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings
            .add_indexed_path(src.clone())
            .expect("register indexed path");
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();

        let assert_resolves = |facade: &IndexFacade, leg: &str| {
            let makes = facade.find_symbols_by_name("make", None);
            assert_eq!(makes.len(), 1, "one make symbol expected ({leg})");
            let callees = facade.get_called_functions(makes[0].id);
            let picked: Vec<String> = callees
                .iter()
                .map(|s| {
                    format!(
                        "{}@{}",
                        s.name,
                        facade.get_file_path(s.file_id).unwrap_or_default()
                    )
                })
                .collect();
            assert!(
                callees.iter().any(|s| s.name.as_ref() == "setup"
                    && facade
                        .get_file_path(s.file_id)
                        .unwrap_or_default()
                        .ends_with("widget.rs")),
                "split-impl self call must resolve to the same type's \
                 member on the named-ClassMember witness ({leg}), \
                 got: {picked:?}"
            );
        };

        facade.index_directory(&src, true).unwrap();
        assert_resolves(&facade, "fresh");

        std::fs::write(src.join("consumer.rs"), format!("{consumer}\n// touched\n")).unwrap();
        std::fs::File::options()
            .write(true)
            .open(src.join("consumer.rs"))
            .unwrap()
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5))
            .unwrap();
        facade.index_directory(&src, false).unwrap();
        assert_resolves(&facade, "seeded incremental");
    }

    // Same-file name claimant vetoes the cross-file borrow: when the
    // caller's own file holds ANY member named like the call (under
    // whatever class), the tree-wide named match must not borrow a
    // same-named-class copy from another file. Witnessed leak:
    // three.js minified twin bundles — independent minification
    // scrambles class names, so the caller's class name matches the
    // TWIN bundle's copy while its own bundle's copy sits same-file
    // under a different name. The row still resolves through the
    // local tier to the same-file claimant.
    #[test]
    fn same_file_claimant_vetoes_cross_file_named_borrow() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        // Shared parent dir: both modules root at `lib`, so the (b)
        // same-tree constraint admits the twin — the veto is the only
        // discipline left between the caller and the wrong copy.
        let lib = src.join("lib");
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::write(
            lib.join("appA.js"),
            "class Painter {\n    parse() {\n        this.createNodeFromType();\n    }\n}\n\nclass Registry {\n    createNodeFromType() {\n    }\n}\n",
        )
        .unwrap();
        std::fs::write(
            lib.join("appB.js"),
            "class Painter {\n    createNodeFromType() {\n    }\n}\n",
        )
        .unwrap();

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings
            .add_indexed_path(src.clone())
            .expect("register indexed path");
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        facade.index_directory(&src, true).unwrap();

        let parses = facade.find_symbols_by_name("parse", None);
        assert_eq!(parses.len(), 1, "one parse symbol expected");
        let callees = facade.get_called_functions(parses[0].id);
        let picked: Vec<String> = callees
            .iter()
            .map(|s| {
                format!(
                    "{}@{}",
                    s.name,
                    facade.get_file_path(s.file_id).unwrap_or_default()
                )
            })
            .collect();
        assert!(
            !callees
                .iter()
                .any(|s| s.name.as_ref() == "createNodeFromType"
                    && facade
                        .get_file_path(s.file_id)
                        .unwrap_or_default()
                        .ends_with("appB.js")),
            "cross-file borrow past a same-file claimant is a wrong-copy \
             pick, got: {picked:?}"
        );
    }

    // Language gate on the split-type premise: php declares one class
    // per file, so a same-named class in another file is a DIFFERENT
    // class — the named match must not borrow its member (witnessed:
    // laravel Schema\Grammars\SqlServerGrammar callers borrowing
    // Query\Grammars\SqlServerGrammar's wrapTable — namespace twins,
    // no inheritance relation). The arm runs only where the language
    // has split-type syntax (rust impl blocks, cpp out-of-line,
    // csharp partial).
    #[test]
    fn php_namespace_twin_class_member_stays_closed() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let a = src.join("schema");
        let b = src.join("query");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(
            a.join("Widget.php"),
            "<?php\nnamespace App\\Schema;\n\nclass Widget {\n    public function make() {\n        $this->setup(1);\n    }\n}\n",
        )
        .unwrap();
        std::fs::write(
            b.join("Widget.php"),
            "<?php\nnamespace App\\Query;\n\nclass Widget {\n    public function setup($x) {\n    }\n}\n",
        )
        .unwrap();

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings
            .add_indexed_path(src.clone())
            .expect("register indexed path");
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        facade.index_directory(&src, true).unwrap();

        let makes = facade.find_symbols_by_name("make", None);
        assert_eq!(makes.len(), 1, "one make symbol expected");
        let callees = facade.get_called_functions(makes[0].id);
        assert!(
            !callees.iter().any(|s| s.name.as_ref() == "setup"),
            "a namespace twin's member is another class's member, got: {callees:?}"
        );
    }

    // Duplicate type copies: two same-named types in one tree, both
    // declaring the member — the named match cannot pick a copy, so
    // exactly-one discipline fails closed.
    #[test]
    fn rust_split_impl_duplicate_type_copies_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("widget.rs"),
            "pub struct Widget {}\n\nimpl Widget {\n    pub fn setup(&self) {\n    }\n}\n",
        )
        .unwrap();
        std::fs::write(
            src.join("twin.rs"),
            "pub struct Widget {}\n\nimpl Widget {\n    pub fn setup(&self) {\n    }\n}\n",
        )
        .unwrap();
        std::fs::write(
            src.join("consumer.rs"),
            "use crate::widget::Widget;\n\nimpl Widget {\n    pub fn make(&self) {\n        self.setup();\n    }\n}\n",
        )
        .unwrap();

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings
            .add_indexed_path(src.clone())
            .expect("register indexed path");
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        facade.index_directory(&src, true).unwrap();

        let makes = facade.find_symbols_by_name("make", None);
        assert_eq!(makes.len(), 1, "one make symbol expected");
        let callees = facade.get_called_functions(makes[0].id);
        assert!(
            !callees.iter().any(|s| s.name.as_ref() == "setup"),
            "two named claimants cannot license a copy pick, got: {callees:?}"
        );
    }

    // Cross-tree block, the (b) discipline: a single global claimant
    // in ANOTHER tree (different module root) is not a candidate — the
    // caller's own same-named class lacking the member must not borrow
    // it across trees.
    #[test]
    fn python_cross_tree_single_claimant_stays_closed() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let pkg_a = src.join("pkg_a");
        let pkg_b = src.join("pkg_b");
        std::fs::create_dir_all(&pkg_a).unwrap();
        std::fs::create_dir_all(&pkg_b).unwrap();
        std::fs::write(pkg_a.join("__init__.py"), "").unwrap();
        std::fs::write(pkg_b.join("__init__.py"), "").unwrap();
        std::fs::write(
            pkg_a.join("widget.py"),
            "class Widget:\n    def setup(self):\n        pass\n",
        )
        .unwrap();
        std::fs::write(
            pkg_b.join("consumer.py"),
            "class Widget:\n    def make(self):\n        self.setup()\n",
        )
        .unwrap();

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings
            .add_indexed_path(src.clone())
            .expect("register indexed path");
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        facade.index_directory(&src, true).unwrap();

        let makes = facade.find_symbols_by_name("make", None);
        assert_eq!(makes.len(), 1, "one make symbol expected");
        let callees = facade.get_called_functions(makes[0].id);
        assert!(
            !callees.iter().any(|s| s.name.as_ref() == "setup"),
            "a cross-tree claimant must not be borrowed, got: {callees:?}"
        );
    }

    // Own-scope exemption: a bare call to the caller's own non-public
    // member keeps its same-file evidence — the gate fires only on
    // cross-file picks. The cross-file public decoy guards that the
    // pick stays on the caller's own member.
    #[test]
    fn own_member_bare_call_survives_gate() {
        for force in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let src = dir.path().join("src");
            std::fs::create_dir_all(&src).unwrap();
            std::fs::write(
                src.join("Widget.java"),
                "package p;\npublic class Widget {\n    private void setup() { }\n    public void make() { setup(); }\n}\n",
            )
            .unwrap();
            std::fs::write(
                src.join("Decoy.java"),
                "package p;\npublic class Decoy { public void setup() { } }\n",
            )
            .unwrap();

            let settings = Settings {
                index_path: dir.path().join("index"),
                workspace_root: None,
                ..Default::default()
            };
            let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
            facade.index_directory(&src, force).unwrap();

            let makes = facade.find_symbols_by_name("make", None);
            assert_eq!(makes.len(), 1, "one make symbol expected (force={force})");
            let callees = facade.get_called_functions(makes[0].id);
            let picked: Vec<String> = callees
                .iter()
                .map(|s| {
                    format!(
                        "{}@{}",
                        s.name,
                        facade.get_file_path(s.file_id).unwrap_or_default()
                    )
                })
                .collect();
            assert!(
                callees.iter().any(|s| s.name.as_ref() == "setup"
                    && facade
                        .get_file_path(s.file_id)
                        .unwrap_or_default()
                        .ends_with("Widget.java")),
                "own-member bare call must survive on same-file evidence \
                 (force={force}), got: {picked:?}"
            );
        }
    }

    // Regression: re-indexing a file used to delete every edge pointing INTO
    // it. CleanupStage removed relationships in both directions for the
    // file's symbols, and the re-index that followed re-derived only that
    // file's OWN outgoing edges -- so edges owned by unchanged files died
    // silently and healed only on --force. Witnessed on gin @ 9914178:
    // 2159 -> 1969 edges after touching two files, identical under the CLI
    // lane, `serve --watch`, and the `codanna mcp <TOOL> --watch` preflight.
    #[test]
    fn reindexing_a_file_preserves_edges_pointing_into_it() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("pkg");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("__init__.py"), "").unwrap();
        std::fs::write(
            src.join("base.py"),
            "class Base:\n    def helper(self):\n        return 1\n",
        )
        .unwrap();
        std::fs::write(
            src.join("child.py"),
            "from pkg.base import Base\n\n\
             class Child(Base):\n    def run(self):\n        return self.helper()\n",
        )
        .unwrap();

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        // The incremental lane has no walk root; its strip base comes from
        // registered indexed paths (see .claude/rules/verification-gate.md).
        settings.add_indexed_path(src.clone()).unwrap();
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();

        facade.index_directory(&src, false).unwrap();
        let fresh = facade.relationship_count();
        assert!(
            fresh > 0,
            "seed pass must produce cross-file edges to make this meaningful"
        );
        let inbound_before = inbound_edge_names(&facade, "helper");
        assert!(
            !inbound_before.is_empty(),
            "fixture must produce at least one caller of helper before the touch"
        );

        // Touch the edge TARGET file. Its own content is semantically
        // unchanged; the edges at risk originate in child.py, which is
        // untouched.
        std::fs::write(
            src.join("base.py"),
            "class Base:\n    def helper(self):\n        return 1\n\n# touched\n",
        )
        .unwrap();
        facade.index_file(src.join("base.py")).unwrap();

        assert_eq!(
            inbound_edge_names(&facade, "helper"),
            inbound_before,
            "edges owned by the unchanged child.py must survive a re-index of base.py"
        );
        assert_eq!(
            facade.relationship_count(),
            fresh,
            "re-indexing a file must not shed edges pointing into it"
        );
    }

    // Rebind must not resurrect. A symbol the edit genuinely removed has no
    // replacement, so its inbound edges stay dead -- this is the invariant
    // that makes deleting them during cleanup safe. A best-effort rebind that
    // left unmatched captures in place would trade a recall gap for an edge
    // pointing at a symbol that no longer exists.
    #[test]
    fn reindexing_drops_inbound_edges_whose_target_the_edit_removed() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("pkg");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("__init__.py"), "").unwrap();
        std::fs::write(
            src.join("base.py"),
            "class Base:\n    def helper(self):\n        return 1\n",
        )
        .unwrap();
        std::fs::write(
            src.join("child.py"),
            "from pkg.base import Base\n\n\
             class Child(Base):\n    def run(self):\n        return self.helper()\n",
        )
        .unwrap();

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.add_indexed_path(src.clone()).unwrap();
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();

        facade.index_directory(&src, false).unwrap();
        assert_eq!(
            inbound_edge_names(&facade, "helper").len(),
            1,
            "fixture must start with one caller of helper"
        );

        // The edit deletes helper outright.
        std::fs::write(
            src.join("base.py"),
            "class Base:\n    def other(self):\n        return 1\n",
        )
        .unwrap();
        facade.index_file(src.join("base.py")).unwrap();

        assert!(
            facade.find_symbols_by_name("helper", None).is_empty(),
            "helper is gone from source, so it must be gone from the index"
        );
        let run = facade.find_symbols_by_name("run", None);
        assert_eq!(run.len(), 1, "run must still exist");
        // Asserting merely "no callee named helper" is too weak: a
        // best-effort rebind would re-point the edge at some OTHER symbol in
        // the file and slip past that check. run called exactly one thing,
        // and that thing is gone, so its callee set must be empty.
        let callees: Vec<String> = facade
            .get_called_functions(run[0].id)
            .iter()
            .map(|s| s.name.to_string())
            .collect();
        assert!(
            callees.is_empty(),
            "an edge whose target the edit removed must be dropped, not rebound \
             to a surviving symbol; got: {callees:?}"
        );
    }

    // The batch incremental lane is a separate entry point from the
    // single-file lane the watcher uses, and it is the one behind bare
    // `codanna index` and the `codanna mcp <TOOL> --watch` preflight. Both
    // must preserve inbound edges; fixing only one leaves the defect live for
    // the CLI-only agent workflow.
    #[test]
    fn batch_incremental_reindex_preserves_edges_pointing_into_the_changed_file() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("pkg");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("__init__.py"), "").unwrap();
        std::fs::write(
            src.join("base.py"),
            "class Base:\n    def helper(self):\n        return 1\n",
        )
        .unwrap();
        std::fs::write(
            src.join("child.py"),
            "from pkg.base import Base\n\n\
             class Child(Base):\n    def run(self):\n        return self.helper()\n",
        )
        .unwrap();

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.add_indexed_path(src.clone()).unwrap();
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();

        facade.index_directory(&src, false).unwrap();
        let fresh = facade.relationship_count();
        let inbound_before = inbound_edge_names(&facade, "helper");
        assert!(
            !inbound_before.is_empty(),
            "fixture must produce at least one caller of helper before the touch"
        );

        std::fs::write(
            src.join("base.py"),
            "class Base:\n    def helper(self):\n        return 1\n\n# touched\n",
        )
        .unwrap();
        // Re-index through the DIRECTORY lane, not index_file.
        facade.index_directory(&src, false).unwrap();

        assert_eq!(
            inbound_edge_names(&facade, "helper"),
            inbound_before,
            "batch incremental must preserve edges owned by the unchanged child.py"
        );
        assert_eq!(
            facade.relationship_count(),
            fresh,
            "batch incremental must not shed edges pointing into the changed file"
        );
    }

    // Two files edited in one run, with edges between them. The naive capture
    // (exclude only the captured file's own symbols) records a from-id living
    // in the OTHER changed file, which is itself getting fresh ids -- the
    // rebind then persists an edge from a dead symbol. Witnessed on gin as 4
    // `<orphan:Some(N)>` rows gained; single-file tests cannot reach it.
    #[test]
    fn reindexing_two_mutually_referencing_files_at_once_creates_no_orphan_edges() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("pkg");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("__init__.py"), "").unwrap();
        let base = "class Base:\n    def helper(self):\n        return 1\n";
        let child = "from pkg.base import Base\n\n\
                     class Child(Base):\n    def run(self):\n        return self.helper()\n";
        std::fs::write(src.join("base.py"), base).unwrap();
        std::fs::write(src.join("child.py"), child).unwrap();

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.add_indexed_path(src.clone()).unwrap();
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();

        facade.index_directory(&src, false).unwrap();
        let fresh = facade.relationship_count();

        // Touch BOTH ends of the cross-file edge in the same run.
        std::fs::write(src.join("base.py"), format!("{base}\n# touched\n")).unwrap();
        std::fs::write(src.join("child.py"), format!("{child}\n# touched\n")).unwrap();
        facade.index_directory(&src, false).unwrap();

        assert_eq!(
            facade.relationship_count(),
            fresh,
            "editing both ends at once must not gain duplicate or orphan edges"
        );
        // Every surviving edge must have a live symbol on both ends.
        let helper = facade.find_symbols_by_name("helper", None);
        assert_eq!(helper.len(), 1);
        for (from, to, _) in facade.get_relationships_for_symbol(helper[0].id).unwrap() {
            assert!(
                facade.get_symbol(from).is_some(),
                "edge from a dead symbol id {from:?} survived the rebind"
            );
            assert!(
                facade.get_symbol(to).is_some(),
                "edge to a dead symbol id {to:?} survived the rebind"
            );
        }
    }

    // The line is a proxy for identity and any edit above a symbol breaks it.
    // Two impl blocks each defining `new` are told apart by their containing
    // type, which no range shift can move. Verified with a PREPEND, not an
    // append: appending leaves every start line intact and so cannot exercise
    // the tie at all.
    #[test]
    fn rebind_disambiguates_same_name_members_by_scope_across_a_line_shift() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let types = "pub struct Alpha;\npub struct Beta;\n\
                     impl Alpha {\n    pub fn make() -> u32 { 1 }\n}\n\
                     impl Beta {\n    pub fn make() -> u32 { 2 }\n}\n";
        std::fs::write(src.join("types.rs"), types).unwrap();
        std::fs::write(
            src.join("user.rs"),
            "use crate::types::Alpha;\npub fn go() -> u32 { Alpha::make() }\n",
        )
        .unwrap();

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.add_indexed_path(src.clone()).unwrap();
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();

        facade.index_directory(&src, false).unwrap();
        let fresh = facade.relationship_count();
        let go = facade.find_symbols_by_name("go", None);
        assert_eq!(go.len(), 1);
        let before: Vec<String> = facade
            .get_called_functions(go[0].id)
            .iter()
            .map(|s| s.name.to_string())
            .collect();
        assert!(
            before.iter().any(|n| n == "make"),
            "fixture must resolve Alpha::make before the shift; got {before:?}"
        );

        // PREPEND: every symbol in types.rs shifts down one line.
        std::fs::write(src.join("types.rs"), format!("// shifted\n{types}")).unwrap();
        facade.index_file(src.join("types.rs")).unwrap();

        let go = facade.find_symbols_by_name("go", None);
        let after: Vec<String> = facade
            .get_called_functions(go[0].id)
            .iter()
            .map(|s| s.name.to_string())
            .collect();
        assert_eq!(
            after, before,
            "an edge into one of two same-named members must survive an edit \
             that shifts every line in the target file"
        );
        assert_eq!(facade.relationship_count(), fresh);
    }

    // Watcher-eligibility parity lock: discoverable_files answers "would
    // the index walk pick this file up" by WALKING FROM THE REGISTERED
    // ROOT, so .gitignore/.codannaignore chains apply exactly as the
    // batch walk applies them -- including to scopes INSIDE an ignored
    // directory, which a walk rooted at the scope itself would miss.
    #[test]
    fn discoverable_files_match_walk_semantics_from_registered_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let pkg = root.join("pkg");
        std::fs::create_dir_all(pkg.join("generated")).unwrap();
        std::fs::create_dir_all(pkg.join("newmod")).unwrap();
        std::fs::create_dir_all(root.join("vendor")).unwrap();
        std::fs::write(root.join(".gitignore"), "generated/\n").unwrap();
        std::fs::write(root.join(".codannaignore"), "vendor/\n").unwrap();
        std::fs::write(pkg.join("a.py"), "def a():\n    pass\n").unwrap();
        std::fs::write(pkg.join("generated/b.py"), "def b():\n    pass\n").unwrap();
        std::fs::write(root.join("vendor/c.py"), "def c():\n    pass\n").unwrap();
        std::fs::write(pkg.join(".hidden.py"), "def h():\n    pass\n").unwrap();
        std::fs::write(pkg.join("d.txt"), "not code").unwrap();
        std::fs::write(pkg.join("newmod/e.py"), "def e():\n    pass\n").unwrap();

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings
            .add_indexed_path(root.clone())
            .expect("register indexed path");
        let facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();

        let canonical_root = root.canonicalize().unwrap();
        // Compare PathBufs, not display strings: component-wise equality is
        // separator-agnostic where a `/`-joined string compare is not.
        let names = |scope: &std::path::Path| -> Vec<std::path::PathBuf> {
            let mut v: Vec<std::path::PathBuf> = facade
                .discoverable_files(scope)
                .unwrap()
                .into_iter()
                .map(|p| p.strip_prefix(&canonical_root).unwrap().to_path_buf())
                .collect();
            v.sort();
            v
        };

        assert_eq!(
            names(&root),
            vec![
                std::path::PathBuf::from("pkg/a.py"),
                std::path::PathBuf::from("pkg/newmod/e.py")
            ],
            "root scope: ignore chains, dot-files, and extensions filter"
        );
        assert_eq!(
            names(&pkg.join("newmod")),
            vec![std::path::PathBuf::from("pkg/newmod/e.py")],
            "subtree scope restricts to the subtree"
        );
        assert_eq!(
            names(&pkg.join("generated")),
            Vec::<std::path::PathBuf>::new(),
            "a scope inside an ignored directory is empty because the \
             chain anchors at the registered root"
        );
        assert_eq!(
            names(&dir.path().join("outside")),
            Vec::<std::path::PathBuf>::new(),
            "a scope outside every registered root is empty"
        );
    }

    // Companion to discoverable_files for watch registration: dirs the
    // walk would traverse under a scope, ignore chains anchored at the
    // registered root. An empty new module dir is yielded (it needs a
    // watch before files land in it); an ignored subtree is not.
    #[test]
    fn discoverable_dirs_yield_traversable_subtree_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join("newmod/empty_sub")).unwrap();
        std::fs::create_dir_all(root.join("newmod/generated/deep")).unwrap();
        std::fs::write(root.join(".gitignore"), "generated/\n").unwrap();

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings
            .add_indexed_path(root.clone())
            .expect("register indexed path");
        let facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        let canonical_root = root.canonicalize().unwrap();

        let mut dirs: Vec<std::path::PathBuf> = facade
            .discoverable_dirs(&root.join("newmod"))
            .unwrap()
            .into_iter()
            .map(|p| p.strip_prefix(&canonical_root).unwrap().to_path_buf())
            .collect();
        dirs.sort();
        assert_eq!(
            dirs,
            vec![
                std::path::PathBuf::from("newmod"),
                std::path::PathBuf::from("newmod/empty_sub")
            ],
            "empty dirs watched, ignored subtree pruned by the root-anchored chain"
        );
    }

    // Composition lock for `discoverable_dirs`: this is deliberately NOT
    // redundant with `walker::tests::walk_dirs_honors_ignore_patterns`.
    // That test proves `FileWalker::walk_dirs` itself honors
    // `ignore_patterns`; this one proves `discoverable_dirs` actually
    // routes through that walker rather than reaching the filesystem
    // some other way. `indexed_paths_cache` is set directly (not via
    // `Settings::add_indexed_path`) because `discoverable_dirs` reads
    // `settings.indexed_paths_cache`, not the facade's own
    // `indexed_paths` set -- those are different collections with
    // different lifecycles, and this test would pass vacuously if the
    // implementation read the wrong one.
    #[test]
    fn discoverable_dirs_honors_ignore_patterns() -> crate::IndexResult<()> {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join("keep")).unwrap();
        std::fs::create_dir_all(root.join("skipped")).unwrap();
        let root = root.canonicalize().unwrap();

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.indexing.ignore_patterns = vec!["skipped/".into()];
        settings.indexed_paths_cache = vec![root.clone()];
        let facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();

        let dirs: Vec<std::path::PathBuf> = facade
            .discoverable_dirs(&root)?
            .into_iter()
            .map(|p| p.strip_prefix(&root).unwrap().to_path_buf())
            .collect();

        assert!(
            dirs.contains(&std::path::PathBuf::from("keep")),
            "kept subdirectory must be discoverable: {dirs:?}"
        );
        assert!(
            !dirs.contains(&std::path::PathBuf::from("skipped")),
            "ignore_patterns entry must exclude the directory via the real walk: {dirs:?}"
        );
        Ok(())
    }

    // Strip-base lock: a recorded workspace_root carrying a symlink
    // component must derive module paths identical to the canonical
    // control. Settings go through Settings::load_from — the boundary
    // that canonicalizes — because hand-built Settings bypass the fix.
    // Fresh lane; the CLI witness shape (indexing a subdir of the
    // recorded root, so the workspace_root tier is the one that matters).
    #[cfg(unix)]
    #[test]
    fn symlinked_recorded_root_derives_canonical_module_paths_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let pkg = root.join("pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(pkg.join("base.py"), "def helper():\n    pass\n").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        let canonical_root = root.canonicalize().unwrap();

        let module_for = |leg: &str, recorded_root: &std::path::Path| {
            let toml_path = dir.path().join(format!("settings-{leg}.toml"));
            std::fs::write(
                &toml_path,
                format!(
                    "workspace_root = \"{}\"\nindex_path = \"{}\"\n",
                    recorded_root.display(),
                    dir.path().join(format!("index-{leg}")).display(),
                ),
            )
            .unwrap();
            let settings = Settings::load_from(&toml_path).unwrap();
            let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
            facade.index_directory(&pkg, true).unwrap();
            let syms = facade.find_symbols_by_name("helper", None);
            assert_eq!(syms.len(), 1, "one helper expected ({leg})");
            syms[0].module_path.clone()
        };

        let control = module_for("control", &canonical_root);
        let probe = module_for("probe", &link);
        assert_eq!(
            control.as_deref(),
            Some("pkg.base"),
            "control must derive relative to the recorded root"
        );
        assert_eq!(
            probe, control,
            "symlinked recorded root must match the canonical control"
        );
    }

    // Watcher-lane strip lock: index_file_single normalizes the incoming
    // absolute path against workspace_root for storage. A symlinked
    // recorded root made that strip fail, storing the file under its
    // absolute path — keyed differently from the batch lane's relative
    // form, so the re-index minted a DUPLICATE identity instead of
    // replacing the row. Both legs re-index one changed file through
    // facade.index_file after a batch seed and must agree with the
    // canonical control on symbol count, module path, and stored form.
    #[cfg(unix)]
    #[test]
    fn symlinked_recorded_root_single_file_reindex_keeps_identity() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let pkg = root.join("pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        let canonical_root = root.canonicalize().unwrap();

        let leg = |leg: &str, recorded_root: &std::path::Path| {
            std::fs::write(pkg.join("base.py"), "def helper():\n    pass\n").unwrap();
            let toml_path = dir.path().join(format!("settings-sf-{leg}.toml"));
            std::fs::write(
                &toml_path,
                format!(
                    "workspace_root = \"{}\"\nindex_path = \"{}\"\n",
                    recorded_root.display(),
                    dir.path().join(format!("index-sf-{leg}")).display(),
                ),
            )
            .unwrap();
            let settings = Settings::load_from(&toml_path).unwrap();
            let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
            facade.index_directory(&pkg, true).unwrap();

            std::fs::write(
                pkg.join("base.py"),
                "def helper():\n    pass\n\ndef extra():\n    pass\n",
            )
            .unwrap();
            facade.index_file(pkg.join("base.py")).unwrap();

            let syms = facade.find_symbols_by_name("helper", None);
            assert_eq!(
                syms.len(),
                1,
                "single-file re-index must replace the row, not mint a \
                 duplicate identity ({leg})"
            );
            let stored = facade.get_file_path(syms[0].file_id).unwrap_or_default();
            (syms[0].module_path.clone(), stored)
        };

        let (control_module, control_path) = leg("control", &canonical_root);
        let (probe_module, probe_path) = leg("probe", &link);
        assert_eq!(
            control_module.as_deref(),
            Some("pkg.base"),
            "control must derive relative to the recorded root"
        );
        assert_eq!(
            (probe_module, probe_path),
            (control_module, control_path),
            "symlinked recorded root must match the canonical control"
        );
    }

    /// Names of symbols holding an inbound edge to the (single) symbol
    /// called `name`. Sorted so comparisons are order-independent.
    // A pure rename is a relocation, not delete+create: the byte-identical
    // replacement carries the same symbols, so edges owned by unchanged
    // callers must survive, re-pointed at the new file's ids. Pairing
    // evidence is the stored content hash; go makes the rename semantically
    // neutral because package identity comes from the directory, not the
    // file name.
    #[test]
    fn renaming_a_file_relocates_inbound_edges_from_unchanged_callers() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("pkg");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("callee.go"),
            "package pkg\n\nfunc Helper() int {\n\treturn 1\n}\n",
        )
        .unwrap();
        std::fs::write(
            src.join("caller.go"),
            "package pkg\n\nfunc Run() int {\n\treturn Helper()\n}\n",
        )
        .unwrap();

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.add_indexed_path(src.clone()).unwrap();
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();

        facade.index_directory(&src, false).unwrap();
        let fresh = facade.relationship_count();
        let inbound_before = inbound_edge_names(&facade, "Helper");
        assert!(
            !inbound_before.is_empty(),
            "fixture must produce a caller of Helper before the rename"
        );

        std::fs::rename(src.join("callee.go"), src.join("callee_renamed.go")).unwrap();
        facade.index_directory(&src, false).unwrap();

        assert_eq!(
            inbound_edge_names(&facade, "Helper"),
            inbound_before,
            "a pure rename must relocate inbound edges owned by the unchanged caller"
        );
        assert_eq!(
            facade.relationship_count(),
            fresh,
            "a pure rename must not shed edges"
        );
    }

    // Rename plus content edit forms no exact-hash pair: it enters the
    // run as an unpaired deleted-plus-new set. No rebind occurs -- the
    // deleted target's callers re-enter the parse-and-resolve lane, and
    // source evidence selects the destination. Go package identity is
    // path-independent, so the unchanged caller's bare call resolves to
    // the edited destination exactly as a fresh index does.
    #[test]
    fn renaming_with_a_content_edit_restores_supported_caller_edges() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("pkg");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("callee.go"),
            "package pkg\n\nfunc Helper() int {\n\treturn 1\n}\n",
        )
        .unwrap();
        std::fs::write(
            src.join("caller.go"),
            "package pkg\n\nfunc Run() int {\n\treturn Helper()\n}\n",
        )
        .unwrap();

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.add_indexed_path(src.clone()).unwrap();
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();

        facade.index_directory(&src, false).unwrap();
        assert_eq!(inbound_edge_names(&facade, "Helper"), vec!["Run:Calls"]);

        std::fs::remove_file(src.join("callee.go")).unwrap();
        std::fs::write(
            src.join("callee_renamed.go"),
            "package pkg\n\nfunc Helper() int {\n\treturn 2\n}\n",
        )
        .unwrap();
        facade.index_directory(&src, false).unwrap();

        assert_eq!(
            inbound_edge_names(&facade, "Helper"),
            vec!["Run:Calls"],
            "an edited relocation must re-resolve the caller to the edited \
             destination when source evidence supports it"
        );

        let oracle_dir = tempfile::tempdir().unwrap();
        let mut oracle_settings = Settings {
            index_path: oracle_dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        oracle_settings.add_indexed_path(src.clone()).unwrap();
        let mut oracle = IndexFacade::new(std::sync::Arc::new(oracle_settings)).unwrap();
        oracle.index_directory(&src, false).unwrap();
        assert_eq!(
            facade.relationship_count(),
            oracle.relationship_count(),
            "incremental edge set must match the fresh oracle after an \
             edited relocation"
        );
    }

    // Genuine-deletion control: a change set with no new files keeps
    // die-with-target semantics -- no caller invalidation fires, and
    // the result still matches the fresh oracle because the caller's
    // evidence has no surviving referent.
    #[test]
    fn genuine_deletion_kills_inbound_edges_and_matches_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("pkg");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("callee.go"),
            "package pkg\n\nfunc Helper() int {\n\treturn 1\n}\n",
        )
        .unwrap();
        std::fs::write(
            src.join("caller.go"),
            "package pkg\n\nfunc Run() int {\n\treturn Helper()\n}\n",
        )
        .unwrap();

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.add_indexed_path(src.clone()).unwrap();
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();

        facade.index_directory(&src, false).unwrap();
        assert_eq!(inbound_edge_names(&facade, "Helper"), vec!["Run:Calls"]);

        std::fs::remove_file(src.join("callee.go")).unwrap();
        facade.index_directory(&src, false).unwrap();

        assert!(
            facade.find_symbols_by_name("Helper", None).is_empty(),
            "a genuinely deleted target must not resurrect"
        );

        let oracle_dir = tempfile::tempdir().unwrap();
        let mut oracle_settings = Settings {
            index_path: oracle_dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        oracle_settings.add_indexed_path(src.clone()).unwrap();
        let mut oracle = IndexFacade::new(std::sync::Arc::new(oracle_settings)).unwrap();
        oracle.index_directory(&src, false).unwrap();
        assert_eq!(
            facade.relationship_count(),
            oracle.relationship_count(),
            "incremental edge set must match the fresh oracle after a \
             genuine deletion"
        );
    }

    // Unrelated delete-plus-new control: the deleted target's callers
    // re-enter the run, but the unrelated new file is not a
    // destination -- resolution finds no referent and the edge dies,
    // matching the fresh oracle.
    #[test]
    fn unrelated_delete_plus_new_drops_edges_without_false_binding() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("pkg");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("callee.go"),
            "package pkg\n\nfunc Helper() int {\n\treturn 1\n}\n",
        )
        .unwrap();
        std::fs::write(
            src.join("caller.go"),
            "package pkg\n\nfunc Run() int {\n\treturn Helper()\n}\n",
        )
        .unwrap();

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.add_indexed_path(src.clone()).unwrap();
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();

        facade.index_directory(&src, false).unwrap();
        assert_eq!(inbound_edge_names(&facade, "Helper"), vec!["Run:Calls"]);

        std::fs::remove_file(src.join("callee.go")).unwrap();
        std::fs::write(
            src.join("other.go"),
            "package pkg\n\nfunc Other() int {\n\treturn 9\n}\n",
        )
        .unwrap();
        facade.index_directory(&src, false).unwrap();

        assert!(
            facade.find_symbols_by_name("Helper", None).is_empty(),
            "the deleted target must not resurrect"
        );
        let runs = facade.find_symbols_by_name("Run", None);
        assert_eq!(runs.len(), 1);
        assert!(
            facade.get_called_functions(runs[0].id).is_empty(),
            "the re-resolved caller must not bind to the unrelated new file"
        );

        let oracle_dir = tempfile::tempdir().unwrap();
        let mut oracle_settings = Settings {
            index_path: oracle_dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        oracle_settings.add_indexed_path(src.clone()).unwrap();
        let mut oracle = IndexFacade::new(std::sync::Arc::new(oracle_settings)).unwrap();
        oracle.index_directory(&src, false).unwrap();
        assert_eq!(
            facade.relationship_count(),
            oracle.relationship_count(),
            "incremental edge set must match the fresh oracle after an \
             unrelated delete-plus-new batch"
        );
    }

    // The drop side of edited relocation: a path-coupled import is dead
    // evidence, and re-resolution must fail closed rather than select a
    // destination -- no pairing, no fuzzy pick. Same decoy discipline as
    // the pure-rename stale-import lock.
    #[test]
    fn edited_relocation_drops_stale_import_edges() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let pkg = src.join("pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(pkg.join("__init__.py"), "").unwrap();
        std::fs::write(pkg.join("util.py"), "def helper():\n    pass\n").unwrap();
        std::fs::write(pkg.join("decoy.py"), "def helper():\n    return 1\n").unwrap();
        std::fs::write(
            pkg.join("main.py"),
            "from pkg.util import helper\n\n\ndef run():\n    return helper()\n",
        )
        .unwrap();

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.add_indexed_path(src.clone()).unwrap();
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();

        let helper_callee_count = |facade: &IndexFacade| -> usize {
            let runs = facade.find_symbols_by_name("run", None);
            assert_eq!(runs.len(), 1, "fixture expects exactly one `run`");
            facade
                .get_called_functions(runs[0].id)
                .iter()
                .filter(|s| s.name.as_ref() == "helper")
                .count()
        };

        facade.index_directory(&src, true).unwrap();
        assert_eq!(helper_callee_count(&facade), 1);

        std::fs::remove_file(pkg.join("util.py")).unwrap();
        std::fs::write(pkg.join("util_renamed.py"), "def helper():\n    return 3\n").unwrap();
        facade.index_directory(&src, false).unwrap();

        assert_eq!(
            helper_callee_count(&facade),
            0,
            "a dead import after an edited relocation must fail closed, \
             not pick a destination"
        );

        let oracle_dir = tempfile::tempdir().unwrap();
        let mut oracle_settings = Settings {
            index_path: oracle_dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        oracle_settings.add_indexed_path(src.clone()).unwrap();
        let mut oracle = IndexFacade::new(std::sync::Arc::new(oracle_settings)).unwrap();
        oracle.index_directory(&src, true).unwrap();
        assert_eq!(
            facade.relationship_count(),
            oracle.relationship_count(),
            "incremental edge set must match the fresh oracle after an \
             edited relocation with a stale import"
        );
    }

    // Relocation changes the target's path identity; the persisted edge
    // carries only resolved endpoints, so unchanged callers re-enter the
    // parse-and-resolve lane and source evidence decides survival. The
    // decoy makes the fail-closed arm deterministic: with the import
    // dead, two same-named candidates and no evidence must drop the
    // edge, exactly as a fresh index of the renamed tree does.
    #[test]
    fn renaming_a_file_drops_stale_import_edges_via_caller_reresolution() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let pkg = src.join("pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(pkg.join("__init__.py"), "").unwrap();
        std::fs::write(pkg.join("util.py"), "def helper():\n    pass\n").unwrap();
        std::fs::write(pkg.join("decoy.py"), "def helper():\n    return 1\n").unwrap();
        std::fs::write(
            pkg.join("main.py"),
            "from pkg.util import helper\n\n\ndef run():\n    return helper()\n",
        )
        .unwrap();

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.add_indexed_path(src.clone()).unwrap();
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();

        let helper_callees = |facade: &IndexFacade| -> Vec<String> {
            let runs = facade.find_symbols_by_name("run", None);
            assert_eq!(runs.len(), 1, "fixture expects exactly one `run`");
            facade
                .get_called_functions(runs[0].id)
                .iter()
                .filter(|s| s.name.as_ref() == "helper")
                .map(|s| facade.get_file_path(s.file_id).unwrap_or_default())
                .collect()
        };

        facade.index_directory(&src, true).unwrap();
        let before = helper_callees(&facade);
        assert_eq!(
            before.len(),
            1,
            "import-bound call must resolve pre-rename, got: {before:?}"
        );
        assert!(before[0].ends_with("util.py"), "got: {before:?}");

        std::fs::rename(pkg.join("util.py"), pkg.join("util_renamed.py")).unwrap();
        facade.index_directory(&src, false).unwrap();
        let incremental = helper_callees(&facade);
        let incremental_count = facade.relationship_count();

        let oracle_dir = tempfile::tempdir().unwrap();
        let mut oracle_settings = Settings {
            index_path: oracle_dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        oracle_settings.add_indexed_path(src.clone()).unwrap();
        let mut oracle = IndexFacade::new(std::sync::Arc::new(oracle_settings)).unwrap();
        oracle.index_directory(&src, true).unwrap();

        assert!(
            helper_callees(&oracle).is_empty(),
            "oracle premise: a fresh index must fail closed on the dead import"
        );
        assert!(
            incremental.is_empty(),
            "a relocation must re-resolve the caller; the stale-import edge \
             drops, got: {incremental:?}"
        );
        assert_eq!(
            incremental_count,
            oracle.relationship_count(),
            "incremental edge set must match the fresh oracle after relocation"
        );
    }

    // A caller that is itself modified in the relocation's change set
    // enters the run exactly once: discovery already carries it, so
    // invalidation must not add it again. Double-entry would parse the
    // file twice in one batch and duplicate its rows.
    #[test]
    fn relocation_with_a_co_modified_caller_indexes_the_caller_once() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("pkg");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("callee.go"),
            "package pkg\n\nfunc Helper() int {\n\treturn 1\n}\n",
        )
        .unwrap();
        let caller = "package pkg\n\nfunc Run() int {\n\treturn Helper()\n}\n";
        std::fs::write(src.join("caller.go"), caller).unwrap();

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.add_indexed_path(src.clone()).unwrap();
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();

        facade.index_directory(&src, false).unwrap();
        let fresh = facade.relationship_count();
        assert_eq!(inbound_edge_names(&facade, "Helper"), vec!["Run:Calls"]);

        std::fs::rename(src.join("callee.go"), src.join("callee_renamed.go")).unwrap();
        std::fs::write(src.join("caller.go"), format!("// touched\n{caller}")).unwrap();
        facade.index_directory(&src, false).unwrap();

        assert_eq!(
            inbound_edge_names(&facade, "Helper"),
            vec!["Run:Calls"],
            "the co-modified caller's edge must survive exactly once"
        );
        assert_eq!(
            facade.relationship_count(),
            fresh,
            "one relocation plus one semantics-preserving edit must not \
             change the edge count"
        );
        let runs = facade.find_symbols_by_name("Run", None);
        assert_eq!(
            runs.len(),
            1,
            "double-entry would duplicate the caller's rows"
        );
    }

    // Out-of-tree lock: the fixture root is an external tempdir, so stored
    // file paths are ABSOLUTE -- the lane every in-tree suite misses. The
    // shape is the three.js drop signature: a typed-receiver member call
    // whose receiver type arrives through a parent-relative import from a
    // file TWO levels deep. Normalizing `../math/Vector4.js` without the
    // importing file's module identity yields `math.Vector4`, not
    // `app.math.Vector4`, and the mirrored decoy tree makes every suffix
    // rescue ambiguous -- only a builder that consumes the parse-derived
    // module_path can bind the import. A fabricated-root re-derivation
    // starves the binding and the member edge fails closed.
    #[test]
    fn js_out_of_tree_import_bound_receiver_member_call_resolves() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("lib");
        std::fs::create_dir_all(src.join("app/sub")).unwrap();
        std::fs::create_dir_all(src.join("app/math")).unwrap();
        std::fs::create_dir_all(src.join("legacy/math")).unwrap();
        std::fs::write(
            src.join("app/math/Vector4.js"),
            "export class Vector4 {\n  set(x, y, z, w) {\n    return this;\n  }\n}\n",
        )
        .unwrap();
        std::fs::write(
            src.join("legacy/math/Vector4.js"),
            "export class Vector4 {\n  set(x, y, z, w) {\n    return null;\n  }\n}\n",
        )
        .unwrap();
        std::fs::write(
            src.join("app/sub/main.js"),
            "import { Vector4 } from '../math/Vector4.js';\n\n\
             export function setup() {\n  const color = new Vector4();\n  return color.set(1, 2, 3, 4);\n}\n",
        )
        .unwrap();

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.add_indexed_path(src.clone()).unwrap();
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();

        // force: the full lane resolves on the run-scoped cache, whose
        // symbols carry the collect-stage ABSOLUTE paths -- the lane the
        // battery witnesses. The non-force lane re-reads symbols through
        // the decode boundary, which relativizes paths and masks the
        // fabricated-root failure.
        facade.index_directory(&src, true).unwrap();

        let setup = facade
            .find_symbols_by_name("setup", None)
            .into_iter()
            .next()
            .expect("setup indexed");
        let callees = facade.get_called_functions(setup.id);
        let set_callees: Vec<_> = callees.iter().filter(|c| &*c.name == "set").collect();
        assert_eq!(
            set_callees.len(),
            1,
            "setup must resolve its import-anchored receiver member call: {callees:?}"
        );
        assert!(
            set_callees[0].file_path.ends_with("app/math/Vector4.js"),
            "the binding must anchor the receiver to the imported class, got {}",
            set_callees[0].file_path
        );
    }

    // Dotted-stem lock: module strings cannot distinguish a stem dot
    // (`app.web`) from a path separator, so string-domain normalization
    // of `./app.core.js` against module `build.app.web` yields a module
    // that matches no candidate and the import binding starves. The twin
    // file makes the ladder's exactly-one rescue ambiguous, so only a
    // path-domain resolution of the relative specifier can bind. force:
    // the full lane seeds from `SymbolLookupCache::from_index` (see the
    // out-of-tree lock above).
    #[test]
    fn js_relative_import_between_dotted_stem_files_binds() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("lib");
        std::fs::create_dir_all(src.join("build")).unwrap();
        std::fs::write(
            src.join("build/app.core.js"),
            "export function warn(msg) {\n  return msg;\n}\n",
        )
        .unwrap();
        std::fs::write(
            src.join("build/app.cjs"),
            "function warn(msg) {\n  return msg;\n}\nmodule.exports = { warn };\n",
        )
        .unwrap();
        std::fs::write(
            src.join("build/app.web.js"),
            "import { warn } from './app.core.js';\n\nexport function generate() {\n  return warn(1);\n}\n",
        )
        .unwrap();

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.add_indexed_path(src.clone()).unwrap();
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();

        facade.index_directory(&src, true).unwrap();

        let generate = facade
            .find_symbols_by_name("generate", None)
            .into_iter()
            .next()
            .expect("generate indexed");
        let callees = facade.get_called_functions(generate.id);
        assert_eq!(
            callees.len(),
            1,
            "generate must bind its relative import despite the twin: {callees:?}"
        );
        assert!(
            callees[0].file_path.ends_with("app.core.js"),
            "the binding must pick the imported file, got {}",
            callees[0].file_path
        );
    }

    // TypeScript twin of the dotted-stem lock.
    #[test]
    fn ts_relative_import_between_dotted_stem_files_binds() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("lib");
        std::fs::create_dir_all(src.join("build")).unwrap();
        std::fs::write(
            src.join("build/app.core.ts"),
            "export function warn(msg: string): string {\n  return msg;\n}\n",
        )
        .unwrap();
        std::fs::write(
            src.join("build/app.legacy.ts"),
            "export function warn(msg: string): string {\n  return msg + '!';\n}\n",
        )
        .unwrap();
        std::fs::write(
            src.join("build/app.web.ts"),
            "import { warn } from './app.core';\n\nexport function generate(): string {\n  return warn('x');\n}\n",
        )
        .unwrap();

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.add_indexed_path(src.clone()).unwrap();
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();

        facade.index_directory(&src, true).unwrap();

        let generate = facade
            .find_symbols_by_name("generate", None)
            .into_iter()
            .next()
            .expect("generate indexed");
        let callees = facade.get_called_functions(generate.id);
        assert_eq!(
            callees.len(),
            1,
            "generate must bind its relative import despite the twin: {callees:?}"
        );
        assert!(
            callees[0].file_path.ends_with("app.core.ts"),
            "the binding must pick the imported file, got {}",
            callees[0].file_path
        );
    }

    // A specifier that already spells out the language's own extension
    // (`./app.core.ts`) must resolve directly, not have `.ts` appended
    // again (`app.core.ts.ts`) or an `index.ts` join attempted underneath
    // it (`app.core.ts/index.ts`).
    #[test]
    fn ts_relative_import_with_explicit_extension_binds_without_double_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("lib");
        std::fs::create_dir_all(src.join("build")).unwrap();
        std::fs::write(
            src.join("build/app.core.ts"),
            "export function warn(msg: string): string {\n  return msg;\n}\n",
        )
        .unwrap();
        std::fs::write(
            src.join("build/app.web.ts"),
            "import { warn } from './app.core.ts';\n\nexport function generate(): string {\n  return warn('x');\n}\n",
        )
        .unwrap();

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.add_indexed_path(src.clone()).unwrap();
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();

        facade.index_directory(&src, true).unwrap();

        let generate = facade
            .find_symbols_by_name("generate", None)
            .into_iter()
            .next()
            .expect("generate indexed");
        let callees = facade.get_called_functions(generate.id);
        assert_eq!(
            callees.len(),
            1,
            "generate must bind its relative import with an explicit extension: {callees:?}"
        );
        assert!(
            callees[0].file_path.ends_with("app.core.ts"),
            "the binding must pick the imported file, got {}",
            callees[0].file_path
        );
    }

    // Aliased named import: the local binding (`renamed`) is not the
    // imported member's name (`sharedTarget`). A builder that searches the
    // target file by the local binding finds nothing, marks the binding
    // External, installs no scope entry, and the call through the alias
    // never gets a Calls edge. force: the full lane seeds from
    // `SymbolLookupCache::from_index` (see the out-of-tree lock above).
    #[test]
    fn ts_aliased_named_import_call_resolves_to_imported_member() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("lib");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("target.ts"),
            "export function sharedTarget(): number {\n  return 1;\n}\n",
        )
        .unwrap();
        std::fs::write(
            src.join("caller.ts"),
            "import { sharedTarget as renamed } from './target';\n\n\
             export function entry(): number {\n  return renamed();\n}\n",
        )
        .unwrap();

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.add_indexed_path(src.clone()).unwrap();
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();

        facade.index_directory(&src, true).unwrap();

        let entry = facade
            .find_symbols_by_name("entry", None)
            .into_iter()
            .next()
            .expect("entry indexed");
        let callees = facade.get_called_functions(entry.id);
        assert_eq!(
            callees.len(),
            1,
            "entry must resolve the call through the import alias: {callees:?}"
        );
        assert_eq!(&*callees[0].name, "sharedTarget");
        assert!(
            callees[0].file_path.ends_with("target.ts"),
            "the edge must target the imported member's file, got {}",
            callees[0].file_path
        );
    }

    // JavaScript twin of the aliased named import lock.
    #[test]
    fn js_aliased_named_import_call_resolves_to_imported_member() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("lib");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("target.js"),
            "export function sharedTarget() {\n  return 1;\n}\n",
        )
        .unwrap();
        std::fs::write(
            src.join("caller.js"),
            "import { sharedTarget as renamed } from './target';\n\n\
             export function entry() {\n  return renamed();\n}\n",
        )
        .unwrap();

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.add_indexed_path(src.clone()).unwrap();
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();

        facade.index_directory(&src, true).unwrap();

        let entry = facade
            .find_symbols_by_name("entry", None)
            .into_iter()
            .next()
            .expect("entry indexed");
        let callees = facade.get_called_functions(entry.id);
        assert_eq!(
            callees.len(),
            1,
            "entry must resolve the call through the import alias: {callees:?}"
        );
        assert_eq!(&*callees[0].name, "sharedTarget");
        assert!(
            callees[0].file_path.ends_with("target.js"),
            "the edge must target the imported member's file, got {}",
            callees[0].file_path
        );
    }

    fn inbound_edge_names(facade: &IndexFacade, name: &str) -> Vec<String> {
        let targets = facade.find_symbols_by_name(name, None);
        assert_eq!(targets.len(), 1, "fixture expects exactly one `{name}`");
        let mut callers: Vec<String> = facade
            .get_relationships_for_symbol(targets[0].id)
            .unwrap()
            .into_iter()
            .filter(|(_, to, _)| *to == targets[0].id)
            .map(|(from, _, rel)| {
                let from_name = facade
                    .get_symbol(from)
                    .map(|s| s.name.to_string())
                    .unwrap_or_else(|| format!("<{from:?}>"));
                format!("{from_name}:{:?}", rel.kind)
            })
            .collect();
        callers.sort();
        callers
    }

    // ── reindex_locked: clear-guard against an empty rebuild source ────────
    //
    // This trio is the falsifiability pair (plus a paths:Some regression
    // lock) for the `should_clear` guard added to `reindex_locked`: the
    // guard MUST read `pipeline.settings().resolved_indexed_paths()` (what
    // `ReindexHandles::run` actually walks for `paths: None`), not the
    // facade's own `indexed_paths: HashSet` field, which is a different
    // collection that starts empty on every freshly constructed facade (see
    // `IndexFacade::new`) and never carries over to the fresh build
    // generation a full force reindex opens. Reading the wrong collection
    // would make these tests pass vacuously in one direction or the other.

    // Facade built via the shared `test_facade` helper has no resolved
    // indexed roots (never populated by `add_indexed_path`). A `force`
    // reindex with no explicit paths has nothing to rebuild from, so
    // `reindex_locked` must refuse rather than clear a populated index and
    // report success.
    #[tokio::test]
    async fn reindex_force_with_no_indexed_paths_does_not_clear_populated_index() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("seed.rs");
        std::fs::write(&source, "pub fn seeded_symbol() {}\n").unwrap();

        let mut facade = test_facade(&dir);
        facade.index_file(&source).unwrap();
        let before = facade.document_index().count_symbols().unwrap();
        assert!(before > 0, "fixture must seed at least one symbol");
        assert!(
            facade
                .pipeline()
                .settings()
                .indexing
                .indexed_paths
                .is_empty(),
            "fixture must not register any indexed_paths"
        );

        let facade = Arc::new(tokio::sync::RwLock::new(facade));
        let err = reindex_locked(&facade, None, true, None, None, None)
            .await
            .expect_err("force reindex with no rebuild source must be refused");
        assert!(
            matches!(err, IndexError::ReindexHasNothingToRebuild),
            "unexpected error variant: {err:?}"
        );

        let indexer = facade.read().await;
        let after = indexer.document_index().count_symbols().unwrap();
        assert_eq!(
            before, after,
            "refused reindex must leave the populated index untouched"
        );
    }

    // Same starting shape (facade's own `indexed_paths` HashSet is empty
    // right after construction), but `settings.indexing.indexed_paths` IS
    // non-empty, so the clear-and-rebuild path must run: symbols indexed
    // outside the registered path are cleared, and symbols under the
    // registered path are rebuilt in their place.
    #[tokio::test]
    async fn reindex_force_clears_when_settings_list_non_empty_even_if_facade_set_empty() {
        let dir = tempfile::tempdir().unwrap();

        let stray = dir.path().join("stray");
        std::fs::create_dir_all(&stray).unwrap();
        let stray_file = stray.join("stray.rs");
        std::fs::write(&stray_file, "pub fn stray_symbol() {}\n").unwrap();

        let registered = dir.path().join("registered");
        std::fs::create_dir_all(&registered).unwrap();
        std::fs::write(registered.join("reg.rs"), "pub fn registered_symbol() {}\n").unwrap();

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings
            .add_indexed_path(registered.clone())
            .expect("register indexed path");

        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        // Index a file outside the registered path to prove a subsequent
        // clear actually ran (this symbol must be gone afterward).
        facade.index_file(&stray_file).unwrap();
        assert!(
            !facade.find_symbols_by_name("stray_symbol", None).is_empty(),
            "fixture must seed the stray symbol before reindex"
        );
        assert!(
            facade.get_indexed_paths().is_empty(),
            "facade's own indexed_paths set must still be empty at this point"
        );

        let facade = Arc::new(tokio::sync::RwLock::new(facade));
        reindex_locked(&facade, None, true, None, None, None)
            .await
            .expect("non-empty settings.indexing.indexed_paths must permit the clear");

        let indexer = facade.read().await;
        assert!(
            indexer
                .find_symbols_by_name("stray_symbol", None)
                .is_empty(),
            "clear-and-rebuild must drop symbols outside the registered path"
        );
        assert!(
            !indexer
                .find_symbols_by_name("registered_symbol", None)
                .is_empty(),
            "clear-and-rebuild must repopulate symbols under the registered path"
        );
    }

    // Third leg of the falsifiability trio: `settings.indexing.indexed_paths`
    // is non-empty, but every entry is stale (registered, then removed from
    // disk). `!indexed_paths.is_empty()` alone would pass this case and let
    // phase 1 open an empty build generation with phase 2 rebuilding
    // nothing; the guard must instead check that at least one entry still
    // exists on disk as a directory.
    #[tokio::test]
    async fn reindex_force_refuses_when_all_indexed_paths_are_stale() {
        let dir = tempfile::tempdir().unwrap();

        let seed = dir.path().join("seed.rs");
        std::fs::write(&seed, "pub fn seeded_symbol() {}\n").unwrap();

        let registered = dir.path().join("registered");
        std::fs::create_dir_all(&registered).unwrap();

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings
            .add_indexed_path(registered.clone())
            .expect("register indexed path");

        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        facade.index_file(&seed).unwrap();
        let before = facade.document_index().count_symbols().unwrap();
        assert!(before > 0, "fixture must seed at least one symbol");

        // Remove the registered directory from disk without pruning
        // `settings.indexing.indexed_paths` -- `add_indexed_path`/
        // `remove_indexed_path` never prune against disk, so this
        // reproduces a renamed/deleted/broken-symlink directory that stays
        // registered forever.
        std::fs::remove_dir_all(&registered).unwrap();
        assert!(
            !facade
                .pipeline()
                .settings()
                .indexing
                .indexed_paths
                .is_empty(),
            "fixture must keep the now-stale path registered"
        );

        let facade = Arc::new(tokio::sync::RwLock::new(facade));
        let err = reindex_locked(&facade, None, true, None, None, None)
            .await
            .expect_err("force reindex with only stale indexed_paths must be refused");
        assert!(
            matches!(err, IndexError::ReindexHasNothingToRebuild),
            "unexpected error variant: {err:?}"
        );

        let indexer = facade.read().await;
        let after = indexer.document_index().count_symbols().unwrap();
        assert_eq!(
            before, after,
            "refused reindex must leave the populated index untouched"
        );
    }

    // Incremental catch-up (`force: false`) counterpart to the refuse-before-
    // cost trio above: with nothing to rebuild from, it must converge
    // quietly (`Ok` with an empty outcome) rather than erroring, and -- the
    // point of the guard -- without ever opening a `CloneCurrent` build
    // (which would clone the generation and reload the semantic store for no
    // reason).
    #[tokio::test]
    async fn reindex_incremental_with_no_indexed_paths_skips_build_quietly() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("seed.rs");
        std::fs::write(&source, "pub fn seeded_symbol() {}\n").unwrap();

        let mut facade = test_facade(&dir);
        facade.index_file(&source).unwrap();
        let before = facade.document_index().count_symbols().unwrap();
        assert!(before > 0, "fixture must seed at least one symbol");
        assert!(
            facade
                .pipeline()
                .settings()
                .indexing
                .indexed_paths
                .is_empty(),
            "fixture must not register any indexed_paths"
        );

        let facade = Arc::new(tokio::sync::RwLock::new(facade));
        let outcome = reindex_locked(&facade, None, false, None, None, None)
            .await
            .expect("incremental catch-up with no rebuild source must converge quietly");
        assert_eq!(outcome.reindexed, 0);
        assert!(outcome.indexed_dirs.is_empty());

        let indexer = facade.read().await;
        let after = indexer.document_index().count_symbols().unwrap();
        assert_eq!(
            before, after,
            "skipped incremental catch-up must leave the populated index untouched"
        );
    }

    // ── generation_roots_are_stale ──────────────────────────────────────────
    //
    // Direct unit coverage for the fresh-fallback predicate, independent of
    // the full `reindex_locked` orchestration: a generation's own recorded
    // roots (`IndexFacade::get_indexed_paths`) must be checked against the
    // live resolved indexed roots and against disk, matching what
    // `generation_roots_are_stale` claims in its doc comment.

    #[test]
    fn generation_roots_are_stale_when_root_removed_from_config() {
        let dir = tempfile::tempdir().unwrap();
        let registered = dir.path().join("registered");
        std::fs::create_dir_all(&registered).unwrap();

        // Live config no longer names `registered` (simulates it having
        // been removed from `settings.toml` since the generation carrying
        // it was built).
        let settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        facade.add_indexed_path(&registered);

        assert!(
            generation_roots_are_stale(&facade),
            "a recorded root absent from the live config must be reported stale"
        );
    }

    #[test]
    fn generation_roots_are_stale_when_root_directory_vanished() {
        let dir = tempfile::tempdir().unwrap();
        let registered = dir.path().join("registered");
        std::fs::create_dir_all(&registered).unwrap();

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings
            .add_indexed_path(registered.clone())
            .expect("register indexed path");

        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        facade.add_indexed_path(&registered);
        std::fs::remove_dir_all(&registered).unwrap();

        assert!(
            generation_roots_are_stale(&facade),
            "a recorded root whose directory vanished from disk must be reported stale"
        );
    }

    #[test]
    fn generation_roots_are_not_stale_when_root_still_configured_and_present() {
        let dir = tempfile::tempdir().unwrap();
        let registered = dir.path().join("registered");
        std::fs::create_dir_all(&registered).unwrap();

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings
            .add_indexed_path(registered.clone())
            .expect("register indexed path");

        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        facade.add_indexed_path(&registered);

        assert!(
            !generation_roots_are_stale(&facade),
            "a recorded root that is still configured and present on disk must not be stale"
        );
    }

    // Loaded settings resolve a relative `indexed_paths` entry against the
    // config-derived workspace anchor, not the process cwd. These two tests
    // fail if a server-side reader goes back to the raw list, because cargo
    // test's cwd is the crate root, which holds neither probe directory.
    fn load_settings_anchored_at(dir: &Path, indexed_entry: &str) -> Settings {
        let config_dir = dir.join(crate::init::local_dir_name());
        std::fs::create_dir_all(&config_dir).unwrap();
        let config = config_dir.join("settings.toml");
        std::fs::write(
            &config,
            format!(
                "index_path = \"{}\"\n[indexing]\nindexed_paths = [\"{indexed_entry}\"]\n\
                 [semantic_search]\nenabled = false\n",
                dir.join("index").display()
            ),
        )
        .unwrap();
        Settings::load_from(&config).unwrap()
    }

    #[tokio::test]
    async fn reindex_none_walks_workspace_anchored_relative_root_not_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path().canonicalize().unwrap();
        let probe_name = "codanna-anchor-probe-reindex";
        let probe = tmp.join(probe_name);
        std::fs::create_dir_all(&probe).unwrap();
        std::fs::write(
            probe.join("x.py"),
            "def anchored_probe_symbol():\n    pass\n",
        )
        .unwrap();
        assert!(
            !Path::new(probe_name).exists(),
            "probe dir must not exist relative to the test cwd"
        );

        let settings = load_settings_anchored_at(&tmp, probe_name);
        let facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        let facade = Arc::new(tokio::sync::RwLock::new(facade));

        let outcome = reindex_locked(&facade, None, true, None, None, None)
            .await
            .expect("relative root must resolve against the workspace anchor");

        assert_eq!(outcome.indexed_dirs, vec![probe]);
        let indexer = facade.read().await;
        assert!(
            !indexer
                .find_symbols_by_name("anchored_probe_symbol", None)
                .is_empty(),
            "symbol under the anchored relative root must be indexed"
        );
    }

    #[test]
    fn generation_roots_are_not_stale_for_dot_root_anchored_at_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path().canonicalize().unwrap();

        let settings = load_settings_anchored_at(&tmp, ".");
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        facade.set_indexed_paths(vec![tmp]);

        assert!(
            !generation_roots_are_stale(&facade),
            "'.' resolves to the workspace anchor, so the recorded root is still configured"
        );
    }

    // A seeded build publishes even when a root walk fails, so an
    // unresolvable containment root must fail the reindex before any walk.
    #[tokio::test]
    async fn test_reindex_with_unresolvable_containment_root_errors_and_keeps_current() {
        let _serial_guard = crate::mcp::server::REINDEX_TEST_SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("src").canonicalize_or_create();
        let seed = root.join("seed.rs");
        std::fs::write(&seed, "pub fn seeded_symbol() {}\n").unwrap();
        let gone = dir.path().join("moved-workspace");

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: Some(gone.clone()),
            ..Default::default()
        };
        settings.indexing.follow_links = true;
        settings.add_indexed_path(root).unwrap();
        let index_root = settings.index_path.clone();
        let mut facade = IndexFacade::new(Arc::new(settings)).unwrap();
        facade.index_file(&seed).unwrap();
        IndexPersistence::new(index_root.clone())
            .save_facade(&facade)
            .unwrap();

        let layout = IndexLayout::new(index_root);
        let current_before = layout.read_current().unwrap();
        let facade = Arc::new(tokio::sync::RwLock::new(facade));
        let result = reindex_locked(&facade, None, false, None, None, None).await;

        assert!(
            matches!(result, Err(IndexError::ConfigError { .. })),
            "expected Err(ConfigError), got: {result:?}"
        );
        assert_eq!(
            layout.read_current().unwrap(),
            current_before,
            "a refused reindex must leave `current` unchanged"
        );
        assert!(!gone.exists(), "the stale root must not be recreated");
    }

    // Regression lock: an explicit `paths: Some(..)` reindex must never
    // clear the whole index, force or not, and must leave symbols outside
    // the explicit paths untouched.
    #[tokio::test]
    async fn reindex_with_explicit_paths_never_clears() {
        let dir = tempfile::tempdir().unwrap();

        let untouched = dir.path().join("untouched.rs");
        std::fs::write(&untouched, "pub fn untouched_symbol() {}\n").unwrap();

        let explicit = dir.path().join("explicit");
        std::fs::create_dir_all(&explicit).unwrap();
        std::fs::write(explicit.join("e.rs"), "pub fn explicit_symbol() {}\n").unwrap();

        let mut facade = test_facade(&dir);
        facade.index_file(&untouched).unwrap();
        assert!(
            !facade
                .find_symbols_by_name("untouched_symbol", None)
                .is_empty(),
            "fixture must seed the untouched symbol before reindex"
        );

        let facade = Arc::new(tokio::sync::RwLock::new(facade));
        let explicit_str = explicit.to_string_lossy().into_owned();
        reindex_locked(&facade, Some(vec![explicit_str]), true, None, None, None)
            .await
            .expect("explicit-paths reindex must succeed");

        let indexer = facade.read().await;
        assert!(
            !indexer
                .find_symbols_by_name("untouched_symbol", None)
                .is_empty(),
            "explicit-paths reindex must never clear symbols outside the given paths"
        );
        assert!(
            !indexer
                .find_symbols_by_name("explicit_symbol", None)
                .is_empty(),
            "explicit path must still be indexed"
        );
    }

    // An explicit file that cannot be read is surfaced as a per-file failure
    // rather than silently dropped; the reindex itself still succeeds.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_reindex_with_unreadable_explicit_file_reports_files_failed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("unreadable.rs");
        std::fs::write(&bad, "pub fn hidden_symbol() {}\n").unwrap();
        std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::File::open(&bad).is_ok() {
            // Running as root: permissions are not enforced.
            eprintln!("SKIPPED: file permissions are not enforced (running as root)");
            return;
        }

        let facade = Arc::new(tokio::sync::RwLock::new(test_facade(&dir)));
        let bad_str = bad.to_string_lossy().into_owned();
        let outcome = reindex_locked(&facade, Some(vec![bad_str]), false, None, None, None)
            .await
            .expect("a reindex with per-file failures is still a success");
        assert_eq!(outcome.files_failed, 1);
        assert_eq!(outcome.paths_failed, 0);
        assert_eq!(outcome.reindexed, 0);
    }

    // Verifies the low-level failure-injection primitive itself: arming it
    // makes the very next `ReindexHandles::run` fail after the walk has
    // already completed (so `indexed_dirs`/`symbol_count` were computed,
    // proving the walk itself ran to completion), and it disarms itself so
    // it does not leak into a subsequent, unrelated `run` call. Driving this
    // through the full `reindex_locked` orchestration to prove phase 3 is
    // skipped is out of scope here.
    #[tokio::test]
    async fn fail_after_walk_hook_fires_once_after_walk_completes() {
        let _serial_guard = crate::mcp::server::REINDEX_TEST_SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let mut facade = test_facade(&dir);
        let handles = facade.snapshot_reindex_handles().unwrap();

        arm_fail_after_walk_for_test(&dir.path().join("index"));
        let err = handles
            .run(None, false)
            .expect_err("armed hook must fail the run after the walk completes");
        assert!(
            matches!(err, IndexError::General(_)),
            "unexpected error variant: {err:?}"
        );

        let handles = facade.snapshot_reindex_handles().unwrap();
        handles
            .run(None, false)
            .expect("hook must disarm itself after firing once");
    }

    // W-1 regression: `build` (the generation's `BUILDING` ownership guard)
    // must survive phase 2 even if the task driving `reindex_locked` is
    // aborted while phase 2's off-lock walk is still in flight on its
    // `spawn_blocking` worker thread. Before the fix, `build` was bound in
    // `reindex_locked`'s own async-fn frame and got dropped -- releasing
    // the generation's `BUILDING` lock -- the instant that frame was
    // dropped by `.abort()`, while the detached walk thread kept writing
    // into the same generation directory; a next-startup `gc()` could then
    // reclaim a generation still being written. Parking the walk at a
    // mid-walk barrier lets this test observe the marker's liveness while
    // phase 2 is genuinely still in flight, past the abort, rather than
    // racing a real walk's completion.
    #[tokio::test]
    async fn reindex_locked_keeps_building_guard_alive_across_outer_task_abort() {
        let _serial_guard = crate::mcp::server::REINDEX_TEST_SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let index_root = dir.path().join("index");
        let facade = test_facade_with_indexed_path(&dir);
        let layout = IndexLayout::new(index_root.clone());

        let current_before = layout
            .read_current()
            .unwrap()
            .expect("bootstrap must publish an initial current generation");

        arm_mid_walk_barrier_for_test(&index_root);
        // Guarantees the barrier is released even if an assertion below
        // panics, so a failing run reports as a normal test failure
        // instead of hanging the whole binary: dropping the `#[tokio::test]`
        // runtime waits for outstanding `spawn_blocking` tasks to finish,
        // and one would stay parked at the barrier forever otherwise.
        // Releasing twice (once here, once at the explicit call point
        // below on the success path) is harmless -- see
        // `release_mid_walk_barrier_for_test`'s doc comment.
        struct ReleaseBarrierOnDrop;
        impl Drop for ReleaseBarrierOnDrop {
            fn drop(&mut self) {
                release_mid_walk_barrier_for_test();
            }
        }
        let _release_on_drop = ReleaseBarrierOnDrop;

        let facade = Arc::new(tokio::sync::RwLock::new(facade));
        let (phase2_tx, phase2_rx) = tokio::sync::oneshot::channel();
        let facade_for_task = Arc::clone(&facade);
        let task = tokio::spawn(async move {
            reindex_locked(&facade_for_task, None, false, None, None, Some(phase2_tx)).await
        });

        phase2_rx
            .await
            .expect("reindex must signal phase 2 start before completing");

        // Phase 1 has already opened the build generation (its `BUILDING`
        // marker is on disk) by the time phase 2 is signaled; phase 2's
        // off-lock walk either has started or is about to, and either way
        // will park at the mid-walk barrier before touching any file.
        let build_id = crate::storage::generation::list_generations(&layout)
            .unwrap()
            .into_iter()
            .map(|(id, _, _, _)| id)
            .find(|id| *id != current_before)
            .expect("phase 1 must have opened a new build generation");
        let marker_path = layout.building_marker(&build_id);
        assert!(
            marker_path.is_file(),
            "BUILDING marker must exist once phase 1 has opened the build"
        );

        task.abort();
        let _ = task.await;

        // Liveness is judged the same way `gc` does: via the marker's
        // advisory lock, not mere file presence -- the marker file itself
        // is never deleted by dropping the `Building` guard (see
        // `Building`'s doc comment), so an existence check alone would
        // pass both with and without the fix. This is the assertion that
        // fails without the W-1 fix (the guard, and its lock, would
        // already be gone here) and passes with it (the guard now lives
        // inside phase 2's `spawn_blocking` closure, unaffected by the
        // outer task's abort).
        assert!(
            crate::storage::generation::Building::is_alive(&marker_path),
            "BUILDING marker must still be alive immediately after abort, while \
             phase 2's walk thread is still parked at the barrier"
        );

        release_mid_walk_barrier_for_test();

        // Bounded poll: the walk thread drains almost immediately once
        // released (there is nothing registered to walk here), but a
        // generous window is used rather than assuming a specific number
        // of scheduler yields.
        let mut released = false;
        for _ in 0..200 {
            if !crate::storage::generation::Building::is_alive(&marker_path) {
                released = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            released,
            "BUILDING marker must be released once the walk thread finishes draining"
        );

        assert_eq!(
            layout.read_current().unwrap(),
            Some(current_before),
            "an aborted reindex must never publish; `current` must be unchanged"
        );

        let retention = crate::storage::generation::RetentionPolicy {
            max_age: std::time::Duration::ZERO,
            max_previous: 0,
        };
        let summary = crate::storage::generation::gc(&layout, retention).unwrap();
        assert!(
            summary.removed.contains(&build_id),
            "gc must reclaim the orphaned build generation left behind by the aborted reindex"
        );
    }

    // Error-surface lock for the new variant: both accessors must be wired,
    // not just the `#[error(...)]` message, or the error is invisible to
    // MCP clients that key off `status_code()`/`recovery_suggestions()`
    // rather than message text.
    #[test]
    fn reindex_has_nothing_to_rebuild_error_surface() {
        let err = IndexError::ReindexHasNothingToRebuild;
        assert_eq!(err.status_code(), "REINDEX_HAS_NOTHING_TO_REBUILD");
        assert!(
            !err.recovery_suggestions().is_empty(),
            "recovery_suggestions must be non-empty for the new variant"
        );
        assert!(
            err.to_string().contains("codanna index"),
            "message must name the recovery command: {err}"
        );
    }

    // W-2: the phase-3 checkpoint must observe cancellation and refuse to
    // publish, rather than letting an already-detached `spawn_blocking`
    // closure run `publish_into_facade` (including its CAS-rename of
    // `current`) to completion after the caller has stopped awaiting.
    // Unlike the W-1 abort test above, this test never calls `.abort()` --
    // it lets the spawned task run to completion normally, so the only
    // thing under test is the in-closure `is_cancelled()` check itself.
    // Without the W-2 fix, `cancellation` would not exist as a parameter at
    // all, `current` would flip to the new generation, and this call would
    // return `Ok(..)` instead of `Err(IndexError::ReindexCancelled)`.
    #[tokio::test]
    async fn reindex_locked_orphans_the_build_when_cancelled_before_publish() {
        let _serial_guard = crate::mcp::server::REINDEX_TEST_SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let index_root = dir.path().join("index");
        let facade = test_facade_with_indexed_path(&dir);
        let layout = IndexLayout::new(index_root.clone());

        let current_before = layout
            .read_current()
            .unwrap()
            .expect("bootstrap must publish an initial current generation");

        let facade = Arc::new(tokio::sync::RwLock::new(facade));
        // Cancelled before the call, not mid-flight: the walk of a one-file
        // fixture can finish and publish before a late `cancel()` lands on a
        // loaded runner, and the phase-3 checkpoint is the only place the
        // token is read, so cancelling up front tests it deterministically.
        let token = tokio_util::sync::CancellationToken::new();
        token.cancel();
        let (phase2_tx, phase2_rx) = tokio::sync::oneshot::channel();

        let facade_for_task = Arc::clone(&facade);
        let token_for_task = token.clone();
        let task = tokio::spawn(async move {
            // `force: false` (staged clone-current), matching the W-1 abort
            // test above. The fixture registers a valid
            // `indexing.indexed_paths` entry (`test_facade_with_indexed_path`)
            // so this has a rebuild source and actually reaches phase 2
            // instead of tripping either refuse-before-cost guard.
            reindex_locked(
                &facade_for_task,
                None,
                false,
                None,
                Some(token_for_task),
                Some(phase2_tx),
            )
            .await
        });

        phase2_rx
            .await
            .expect("reindex must signal phase 2 start before completing");

        // Phase 1 has already opened the build generation by the time
        // phase 2 is signaled.
        let build_id = crate::storage::generation::list_generations(&layout)
            .unwrap()
            .into_iter()
            .map(|(id, _, _, _)| id)
            .find(|id| *id != current_before)
            .expect("phase 1 must have opened a new build generation");

        // The task is not aborted -- it runs phase 2 and phase 3 for real so
        // the in-closure checkpoint is what is exercised, not
        // `spawn_blocking`'s detach-on-drop behavior (that's the W-1 test
        // above).
        let result = task.await.expect("reindex task must not panic");
        assert!(
            matches!(result, Err(IndexError::ReindexCancelled)),
            "expected Err(ReindexCancelled), got: {result:?}"
        );

        assert_eq!(
            layout.read_current().unwrap(),
            Some(current_before),
            "a cancelled reindex must never publish; `current` must be unchanged"
        );

        let retention = crate::storage::generation::RetentionPolicy {
            max_age: std::time::Duration::ZERO,
            max_previous: 0,
        };
        let summary = crate::storage::generation::gc(&layout, retention).unwrap();
        assert!(
            summary.removed.contains(&build_id),
            "gc must reclaim the orphaned build generation left behind by cancellation"
        );
    }

    /// Two-root fixture for the walk-failure publish gate: roots `a` and `b`
    /// each hold one uniquely named Python symbol. Both are indexed into the
    /// bootstrap generation, which is then published as `current`. When
    /// `config_roots` is `OnlyA`, `b` is indexed (so the facade records it)
    /// but absent from the live config, which makes the roots stale.
    enum ConfigRoots {
        Both,
        OnlyA,
    }

    struct WalkFailureFixture {
        facade: Arc<tokio::sync::RwLock<IndexFacade>>,
        layout: IndexLayout,
        root_a: PathBuf,
        root_b: PathBuf,
        generation_before: crate::storage::GenerationId,
        symbols_before: usize,
    }

    async fn walk_failure_fixture(
        dir: &tempfile::TempDir,
        config_roots: ConfigRoots,
    ) -> WalkFailureFixture {
        let root_a = dir.path().join("root_a").canonicalize_or_create();
        let root_b = dir.path().join("root_b").canonicalize_or_create();
        std::fs::write(root_a.join("a.py"), "def alpha_symbol():\n    pass\n").unwrap();
        std::fs::write(root_b.join("b.py"), "def beta_symbol():\n    pass\n").unwrap();

        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.add_indexed_path(root_a.clone()).unwrap();
        if matches!(config_roots, ConfigRoots::Both) {
            settings.add_indexed_path(root_b.clone()).unwrap();
        }
        let index_root = settings.index_path.clone();
        let mut facade = IndexFacade::new(Arc::new(settings)).unwrap();
        facade.index_directory(&root_a, false).unwrap();
        facade.index_directory(&root_b, false).unwrap();

        // Publish the seeded rows as `current` so the reindex has a parent.
        let persistence = IndexPersistence::new(index_root.clone());
        let facade = Arc::new(tokio::sync::RwLock::new(facade));
        {
            let guard = facade.read().await;
            persistence.save_facade(&guard).unwrap();
        }

        let layout = IndexLayout::new(index_root);
        let (generation_before, symbols_before) = {
            let guard = facade.read().await;
            (guard.generation_id().clone(), guard.symbol_count())
        };
        assert!(symbols_before >= 2, "seed must index both roots");
        WalkFailureFixture {
            facade,
            layout,
            root_a,
            root_b,
            generation_before,
            symbols_before,
        }
    }

    trait CanonicalizeOrCreate {
        fn canonicalize_or_create(self) -> PathBuf;
    }

    impl CanonicalizeOrCreate for PathBuf {
        fn canonicalize_or_create(self) -> PathBuf {
            std::fs::create_dir_all(&self).unwrap();
            self.canonicalize().unwrap()
        }
    }

    /// Asserts a refused reindex left the served state and the generation
    /// directory listing exactly as seeded, and sent no reload event.
    async fn assert_walk_failure_left_state_unchanged(
        fixture: &WalkFailureFixture,
        result: FacadeResult<ReindexOutcome>,
        reload_rx: &mut tokio::sync::broadcast::Receiver<
            crate::mcp::notifications::FileChangeEvent,
        >,
    ) {
        assert!(
            matches!(
                result,
                Err(IndexError::ReindexWalkFailed {
                    paths_failed: 1,
                    ..
                })
            ),
            "expected Err(ReindexWalkFailed {{ paths_failed: 1, .. }}), got: {result:?}"
        );
        assert_eq!(
            fixture.layout.read_current().unwrap().as_ref(),
            Some(&fixture.generation_before),
            "a refused reindex must leave `current` unchanged"
        );
        {
            let guard = fixture.facade.read().await;
            assert_eq!(guard.generation_id(), &fixture.generation_before);
            assert_eq!(guard.symbol_count(), fixture.symbols_before);
        }
        let generations: Vec<_> = crate::storage::generation::list_generations(&fixture.layout)
            .unwrap()
            .into_iter()
            .map(|(id, _, _, _)| id)
            .collect();
        assert_eq!(
            generations,
            vec![fixture.generation_before.clone()],
            "the discarded build directory must be removed, not orphaned"
        );
        assert!(
            matches!(
                reload_rx.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ),
            "a refused reindex must not broadcast IndexReloaded"
        );
    }

    #[tokio::test]
    async fn test_force_reindex_refuses_publish_when_a_root_walk_fails() {
        let _serial_guard = crate::mcp::server::REINDEX_TEST_SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let fixture = walk_failure_fixture(&dir, ConfigRoots::Both).await;
        let broadcaster = crate::mcp::notifications::NotificationBroadcaster::new(8);
        let mut reload_rx = broadcaster.subscribe();

        arm_fail_root_walk_for_test(&fixture.root_b);
        let result =
            reindex_locked(&fixture.facade, None, true, Some(&broadcaster), None, None).await;

        assert_walk_failure_left_state_unchanged(&fixture, result, &mut reload_rx).await;
    }

    #[tokio::test]
    async fn test_stale_root_fallback_refuses_publish_when_a_root_walk_fails() {
        let _serial_guard = crate::mcp::server::REINDEX_TEST_SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let fixture = walk_failure_fixture(&dir, ConfigRoots::OnlyA).await;
        let broadcaster = crate::mcp::notifications::NotificationBroadcaster::new(8);
        let mut reload_rx = broadcaster.subscribe();
        assert!(
            generation_roots_are_stale(&*fixture.facade.read().await),
            "fixture must record a root that the live config no longer names"
        );

        // Only root A is in the live config, so it is the only root walked.
        arm_fail_root_walk_for_test(&fixture.root_a);
        let result =
            reindex_locked(&fixture.facade, None, false, Some(&broadcaster), None, None).await;

        assert_walk_failure_left_state_unchanged(&fixture, result, &mut reload_rx).await;
    }

    #[tokio::test]
    async fn test_clone_current_reindex_publishes_despite_root_walk_failure() {
        let _serial_guard = crate::mcp::server::REINDEX_TEST_SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let fixture = walk_failure_fixture(&dir, ConfigRoots::Both).await;
        assert!(
            !generation_roots_are_stale(&*fixture.facade.read().await),
            "fixture roots must not be stale so the build is seeded from current"
        );

        arm_fail_root_walk_for_test(&fixture.root_b);
        let outcome = reindex_locked(&fixture.facade, None, false, None, None, None)
            .await
            .expect("a seeded clone-current build carries the failed root's rows and publishes");

        assert_eq!(outcome.paths_failed, 1);
        let current = fixture.layout.read_current().unwrap();
        assert_ne!(current.as_ref(), Some(&fixture.generation_before));
        let guard = fixture.facade.read().await;
        assert_eq!(Some(guard.generation_id()), current.as_ref());
        assert!(
            !guard.find_symbols_by_name("beta_symbol", None).is_empty(),
            "the failed root's symbols must survive in the published generation"
        );
        assert!(!guard.find_symbols_by_name("alpha_symbol", None).is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_force_reindex_with_only_file_failures_still_publishes() {
        use std::os::unix::fs::PermissionsExt;
        let _serial_guard = crate::mcp::server::REINDEX_TEST_SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let fixture = walk_failure_fixture(&dir, ConfigRoots::Both).await;
        let bad = fixture.root_b.join("unreadable.py");
        std::fs::write(&bad, "def hidden_symbol():\n    pass\n").unwrap();
        std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::File::open(&bad).is_ok() {
            // Running as root: permissions are not enforced.
            eprintln!("SKIPPED: file permissions are not enforced (running as root)");
            return;
        }

        let outcome = reindex_locked(&fixture.facade, None, true, None, None, None)
            .await
            .expect("per-file failures alone never block a publish");

        assert!(
            outcome.files_failed > 0,
            "fixture must produce a file failure"
        );
        assert_eq!(outcome.paths_failed, 0);
        let current = fixture.layout.read_current().unwrap();
        assert_ne!(current.as_ref(), Some(&fixture.generation_before));
        assert_eq!(
            Some(fixture.facade.read().await.generation_id()),
            current.as_ref()
        );
    }

    // Cross-root resolution locks: a tests-root import binding into a
    // src-root symbol must produce its Calls edge in every walk order
    // and lane. Per-root resolution with a run-scoped candidate table
    // lost the edge under force and under reversed registration order,
    // and the sync lane (new dir added to an existing index) lost it
    // always.
    fn write_two_root_python_fixture(root: &Path) -> (PathBuf, PathBuf) {
        let src = root.join("src");
        let tests = root.join("tests");
        std::fs::create_dir_all(src.join("pkg")).unwrap();
        std::fs::create_dir_all(&tests).unwrap();
        std::fs::write(src.join("pkg/__init__.py"), "").unwrap();
        std::fs::write(
            src.join("pkg/mod.py"),
            "def target_function():\n    return 42\n",
        )
        .unwrap();
        std::fs::write(
            tests.join("test_mod.py"),
            "from pkg.mod import target_function\n\ndef test_target_function():\n    assert target_function() == 42\n",
        )
        .unwrap();
        (src, tests)
    }

    fn two_root_facade(index_root: &Path, src: &Path, tests: &Path) -> IndexFacade {
        let mut settings = Settings {
            index_path: index_root.join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.add_indexed_path(src.to_path_buf()).unwrap();
        settings.add_indexed_path(tests.to_path_buf()).unwrap();
        IndexFacade::new(std::sync::Arc::new(settings)).unwrap()
    }

    fn assert_cross_root_edge(facade: &IndexFacade, label: &str) {
        let callers = facade.find_symbols_by_name("test_target_function", None);
        assert_eq!(callers.len(), 1, "one test symbol expected ({label})");
        let callees = facade.get_called_functions(callers[0].id);
        let picked: Vec<String> = callees
            .iter()
            .map(|s| {
                format!(
                    "{}@{}",
                    s.name,
                    facade.get_file_path(s.file_id).unwrap_or_default()
                )
            })
            .collect();
        assert_eq!(
            callees.len(),
            1,
            "cross-root call must resolve ({label}), got: {picked:?}"
        );
        let path = facade.get_file_path(callees[0].file_id).unwrap_or_default();
        assert!(
            callees[0].name.as_ref() == "target_function"
                && std::path::Path::new(&path).ends_with("pkg/mod.py"),
            "edge must land on the src-root symbol ({label}), got: {picked:?}"
        );
    }

    #[test]
    fn multi_root_force_lane_resolves_cross_root_import_in_either_order() {
        for reversed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (src, tests) = write_two_root_python_fixture(dir.path());
            let mut facade = two_root_facade(dir.path(), &src, &tests);
            let dirs = if reversed {
                [tests.clone(), src.clone()]
            } else {
                [src.clone(), tests.clone()]
            };
            facade
                .index_directories_with_options(
                    &dirs,
                    false,
                    false,
                    true,
                    None,
                    DryRunOutput::default(),
                )
                .unwrap();
            assert_cross_root_edge(&facade, &format!("force, reversed={reversed}"));
        }
    }

    #[test]
    fn multi_root_incremental_lane_resolves_cross_root_import_in_either_order() {
        for reversed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (src, tests) = write_two_root_python_fixture(dir.path());
            let mut facade = two_root_facade(dir.path(), &src, &tests);
            let dirs = if reversed {
                [tests.clone(), src.clone()]
            } else {
                [src.clone(), tests.clone()]
            };
            facade
                .index_directories_with_options(
                    &dirs,
                    false,
                    false,
                    false,
                    None,
                    DryRunOutput::default(),
                )
                .unwrap();
            assert_cross_root_edge(&facade, &format!("incremental, reversed={reversed}"));
        }
    }

    #[test]
    fn sync_added_root_resolves_cross_root_import() {
        let dir = tempfile::tempdir().unwrap();
        let (src, tests) = write_two_root_python_fixture(dir.path());
        let src = src.canonicalize().unwrap();
        let tests = tests.canonicalize().unwrap();
        let mut facade = two_root_facade(dir.path(), &src, &tests);

        // First session: only src registered and indexed.
        facade.index_directory(&src, false).unwrap();

        // Second session: tests added to config; sync indexes the new
        // root through its incremental lane (module paths resolve via the
        // indexed_paths_cache fallback).
        facade
            .sync_with_config(
                Some(vec![src.clone()]),
                &[src.clone(), tests.clone()],
                false,
            )
            .unwrap();
        assert_cross_root_edge(&facade, "sync-added root");
    }

    fn set_of(paths: &[&Path]) -> HashSet<PathBuf> {
        paths.iter().map(|p| p.to_path_buf()).collect()
    }

    // A config root spelled non-canonically (`x/sub/..`) is the same root
    // as the stored canonical one: sync must be a no-op.
    #[test]
    fn sync_non_canonical_config_root_is_noop() {
        let dir = tempfile::tempdir().unwrap();
        let (src, tests) = write_two_root_python_fixture(dir.path());
        let src = src.canonicalize().unwrap();
        let mut facade = two_root_facade(dir.path(), &src, &tests);
        facade.index_directory(&src, false).unwrap();
        let docs_before = facade.document_count().unwrap();

        let non_canonical = src.join("pkg/..");
        let stats = facade
            .sync_with_config(Some(vec![src.clone()]), &[non_canonical], false)
            .unwrap();

        assert_eq!(stats.added_dirs, 0);
        assert_eq!(stats.files_indexed, 0);
        assert!(!stats.has_changes());
        assert_eq!(facade.document_count().unwrap(), docs_before);
    }

    // A symlinked spelling of an indexed root is also the same root.
    #[cfg(unix)]
    #[test]
    fn sync_symlinked_config_root_is_noop() {
        let dir = tempfile::tempdir().unwrap();
        let (src, tests) = write_two_root_python_fixture(dir.path());
        let src = src.canonicalize().unwrap();
        let link = dir.path().join("src_link");
        std::os::unix::fs::symlink(&src, &link).unwrap();
        let mut facade = two_root_facade(dir.path(), &src, &tests);
        facade.index_directory(&src, false).unwrap();

        let stats = facade
            .sync_with_config(Some(vec![src.clone()]), &[link], false)
            .unwrap();

        assert!(!stats.has_changes());
        assert_eq!(stats.files_indexed, 0);
    }

    // An added root nested in an already-indexed root takes the
    // incremental lane: unchanged files are hash-skipped, and a file added
    // later is indexed exactly once.
    #[test]
    fn sync_added_child_root_hash_skips_then_catches_up_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("parent");
        let child = parent.join("child");
        std::fs::create_dir_all(&child).unwrap();
        std::fs::write(parent.join("top.py"), "def top_symbol():\n    return 1\n").unwrap();
        std::fs::write(
            child.join("inner.py"),
            "def inner_symbol():\n    return 2\n",
        )
        .unwrap();
        let parent = parent.canonicalize().unwrap();
        let child = child.canonicalize().unwrap();
        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.add_indexed_path(parent.clone()).unwrap();
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        facade.index_directory(&parent, false).unwrap();
        let docs_before = facade.document_count().unwrap();

        let stats = facade
            .sync_with_config(
                Some(vec![parent.clone()]),
                &[parent.clone(), child.clone()],
                false,
            )
            .unwrap();
        assert_eq!(stats.added_dirs, 1);
        assert_eq!(
            stats.files_indexed, 0,
            "already-indexed files under the new root must be hash-skipped"
        );
        assert_eq!(facade.document_count().unwrap(), docs_before);

        std::fs::write(
            child.join("fresh.py"),
            "def fresh_symbol():\n    return 3\n",
        )
        .unwrap();
        let stats = facade
            .sync_with_config(
                Some(vec![parent.clone()]),
                &[parent.clone(), child.clone()],
                false,
            )
            .unwrap();
        assert_eq!(stats.files_indexed, 1);
        assert_eq!(facade.find_symbols_by_name("fresh_symbol", None).len(), 1);
        assert_eq!(facade.find_symbols_by_name("inner_symbol", None).len(), 1);
    }

    // After a sync the tracked set equals the canonical config set, the
    // idle predicate agrees, and a repeat sync reports nothing.
    #[test]
    fn sync_reaches_fixed_point() {
        let dir = tempfile::tempdir().unwrap();
        let (src, tests) = write_two_root_python_fixture(dir.path());
        let src = src.canonicalize().unwrap();
        let tests = tests.canonicalize().unwrap();
        let mut facade = two_root_facade(dir.path(), &src, &tests);
        facade.index_directory(&src, false).unwrap();

        let config = vec![src.clone(), tests.join("x/..")];
        std::fs::create_dir_all(tests.join("x")).unwrap();
        let first = facade
            .sync_with_config(Some(vec![src.clone()]), &config, false)
            .unwrap();
        assert!(first.has_changes());

        let expected = set_of(&[&src, &tests]);
        assert_eq!(facade.get_indexed_paths(), &expected);
        let stored: Vec<PathBuf> = facade.get_indexed_paths().iter().cloned().collect();
        assert!(!IndexFacade::indexed_paths_need_sync(
            &IndexFacade::canonical_path_set(&stored),
            &IndexFacade::canonical_path_set(&config),
        ));

        let second = facade
            .sync_with_config(Some(stored), &config, false)
            .unwrap();
        assert!(!second.has_changes());
        assert_eq!(second.files_indexed, 0);
    }

    // A configured path that does not exist must not abort the sync nor
    // be recorded as tracked.
    #[test]
    fn sync_skips_nonexistent_config_root() {
        let dir = tempfile::tempdir().unwrap();
        let (src, tests) = write_two_root_python_fixture(dir.path());
        let src = src.canonicalize().unwrap();
        let mut facade = two_root_facade(dir.path(), &src, &tests);
        facade.index_directory(&src, false).unwrap();
        let missing = dir.path().join("does_not_exist");

        let stats = facade
            .sync_with_config(
                Some(vec![src.clone()]),
                &[src.clone(), missing.clone()],
                false,
            )
            .unwrap();

        assert_eq!(stats.added_dirs, 0);
        assert_eq!(stats.removed_dirs, 0);
        assert!(!facade.get_indexed_paths().contains(&missing));
        assert_eq!(facade.get_indexed_paths(), &set_of(&[&src]));
    }

    // Dropping a root from config purges its files, symbols and rows while
    // the surviving root stays intact.
    #[test]
    fn sync_removed_root_purges_its_content() {
        let dir = tempfile::tempdir().unwrap();
        let (src, tests) = write_two_root_python_fixture(dir.path());
        let src = src.canonicalize().unwrap();
        let tests = tests.canonicalize().unwrap();
        let mut facade = two_root_facade(dir.path(), &src, &tests);
        facade.index_directory(&src, false).unwrap();
        facade.index_directory(&tests, false).unwrap();
        let docs_before = facade.document_count().unwrap();
        assert_eq!(
            facade
                .find_symbols_by_name("test_target_function", None)
                .len(),
            1
        );

        let stats = facade
            .sync_with_config(
                Some(vec![src.clone(), tests.clone()]),
                std::slice::from_ref(&src),
                false,
            )
            .unwrap();

        assert_eq!(stats.removed_dirs, 1);
        assert!(facade.document_count().unwrap() < docs_before);
        assert!(
            facade
                .find_symbols_by_name("test_target_function", None)
                .is_empty()
        );
        assert_eq!(
            facade.find_symbols_by_name("target_function", None).len(),
            1
        );
    }

    // A removed root nested under a surviving root keeps the shared files;
    // a removed parent purges its files outside the surviving child.
    #[test]
    fn sync_removed_nested_root_respects_survivors() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("parent");
        let child = parent.join("child");
        std::fs::create_dir_all(&child).unwrap();
        std::fs::write(parent.join("top.py"), "def top_symbol():\n    return 1\n").unwrap();
        std::fs::write(
            child.join("inner.py"),
            "def inner_symbol():\n    return 2\n",
        )
        .unwrap();
        let parent = parent.canonicalize().unwrap();
        let child = child.canonicalize().unwrap();
        let settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        facade.index_directory(&parent, false).unwrap();

        // Child dropped, parent survives: nothing purged.
        let stats = facade
            .sync_with_config(
                Some(vec![parent.clone(), child.clone()]),
                std::slice::from_ref(&parent),
                false,
            )
            .unwrap();
        assert_eq!(stats.removed_dirs, 1);
        assert_eq!(facade.find_symbols_by_name("inner_symbol", None).len(), 1);
        assert_eq!(facade.find_symbols_by_name("top_symbol", None).len(), 1);

        // Parent dropped, child survives: only the child's files remain.
        facade
            .sync_with_config(
                Some(vec![parent.clone()]),
                std::slice::from_ref(&child),
                false,
            )
            .unwrap();
        assert!(facade.find_symbols_by_name("top_symbol", None).is_empty());
        assert_eq!(facade.find_symbols_by_name("inner_symbol", None).len(), 1);
    }

    // A root deleted from disk is still purged: matching is lexical on the
    // stored paths, never per-file canonicalization.
    #[test]
    fn sync_removed_root_deleted_from_disk_is_purged() {
        let dir = tempfile::tempdir().unwrap();
        let (src, tests) = write_two_root_python_fixture(dir.path());
        let src = src.canonicalize().unwrap();
        let tests = tests.canonicalize().unwrap();
        let mut facade = two_root_facade(dir.path(), &src, &tests);
        facade.index_directory(&src, false).unwrap();
        facade.index_directory(&tests, false).unwrap();
        std::fs::remove_dir_all(&tests).unwrap();

        let stats = facade
            .sync_with_config(
                Some(vec![src.clone(), tests.clone()]),
                std::slice::from_ref(&src),
                false,
            )
            .unwrap();

        assert_eq!(stats.removed_dirs, 1);
        assert!(
            facade
                .find_symbols_by_name("test_target_function", None)
                .is_empty()
        );
        assert_eq!(
            facade.find_symbols_by_name("target_function", None).len(),
            1
        );
    }

    // A configured root that cannot be resolved right now must not make a
    // stored root look removed: removals fail closed until it resolves.
    #[test]
    fn sync_defers_removal_while_a_configured_root_is_unresolvable() {
        let dir = tempfile::tempdir().unwrap();
        let (src, tests) = write_two_root_python_fixture(dir.path());
        let src = src.canonicalize().unwrap();
        let tests = tests.canonicalize().unwrap();
        let mut facade = two_root_facade(dir.path(), &src, &tests);
        facade.index_directory(&src, false).unwrap();
        facade.index_directory(&tests, false).unwrap();
        let unavailable = dir.path().join("unavailable-link");

        let stats = facade
            .sync_with_config(
                Some(vec![src.clone(), tests.clone()]),
                &[src.clone(), unavailable.clone()],
                false,
            )
            .unwrap();

        assert_eq!(stats.removed_dirs, 0);
        assert_eq!(
            facade
                .find_symbols_by_name("test_target_function", None)
                .len(),
            1
        );
        assert!(facade.indexed_paths.contains(&tests));
        assert!(!facade.indexed_paths.contains(&unavailable));
    }

    fn workspace_facade(index_dir: &Path, root: &Path) -> IndexFacade {
        let settings = Settings {
            index_path: index_dir.join("index"),
            workspace_root: Some(root.to_path_buf()),
            ..Default::default()
        };
        IndexFacade::new(std::sync::Arc::new(settings)).unwrap()
    }

    // With `workspace_root` set (every real run) stored paths are
    // workspace-relative; the purge must still find the removed root.
    #[test]
    fn sync_removed_root_purges_with_workspace_root_set() {
        let dir = tempfile::tempdir().unwrap();
        let (src, tests) = write_two_root_python_fixture(dir.path());
        let root = dir.path().canonicalize().unwrap();
        let src = src.canonicalize().unwrap();
        let tests = tests.canonicalize().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let mut facade = workspace_facade(outside.path(), &root);
        facade.index_directory(&src, false).unwrap();
        facade.index_directory(&tests, false).unwrap();
        let docs_before = facade.document_count().unwrap();
        assert_eq!(
            facade
                .find_symbols_by_name("test_target_function", None)
                .len(),
            1
        );

        let stats = facade
            .sync_with_config(
                Some(vec![src.clone(), tests.clone()]),
                std::slice::from_ref(&src),
                false,
            )
            .unwrap();

        assert_eq!(stats.removed_dirs, 1);
        assert!(facade.document_count().unwrap() < docs_before);
        assert!(
            facade
                .find_symbols_by_name("test_target_function", None)
                .is_empty()
        );
        assert_eq!(
            facade.find_symbols_by_name("target_function", None).len(),
            1
        );
    }

    #[test]
    fn sync_removed_parent_keeps_surviving_child_with_workspace_root_set() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("parent");
        let child = parent.join("child");
        std::fs::create_dir_all(&child).unwrap();
        std::fs::write(parent.join("top.py"), "def top_symbol():\n    return 1\n").unwrap();
        std::fs::write(
            child.join("inner.py"),
            "def inner_symbol():\n    return 2\n",
        )
        .unwrap();
        let root = dir.path().canonicalize().unwrap();
        let parent = parent.canonicalize().unwrap();
        let child = child.canonicalize().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let mut facade = workspace_facade(outside.path(), &root);
        facade.index_directory(&parent, false).unwrap();

        // Second session: tests added to config; sync indexes the new
        // root through incremental discovery.
        facade
            .sync_with_config(
                Some(vec![parent.clone()]),
                std::slice::from_ref(&child),
                false,
            )
            .unwrap();

        assert!(facade.find_symbols_by_name("top_symbol", None).is_empty());
        assert_eq!(facade.find_symbols_by_name("inner_symbol", None).len(), 1);
    }

    #[test]
    fn indexed_paths_need_sync_predicate() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().to_path_buf();
        let missing = dir.path().join("missing");

        // Missing and stored (e.g. dir deleted since): same set, idle.
        assert!(!IndexFacade::indexed_paths_need_sync(
            &set_of(&[&missing]),
            &set_of(&[&missing])
        ));
        // Missing and not stored: sync would skip it, so idle.
        assert!(!IndexFacade::indexed_paths_need_sync(
            &HashSet::new(),
            &set_of(&[&missing])
        ));
        // Existing added root: sync.
        assert!(IndexFacade::indexed_paths_need_sync(
            &HashSet::new(),
            &set_of(&[&existing])
        ));
        // Removed root: sync.
        assert!(IndexFacade::indexed_paths_need_sync(
            &set_of(&[&existing]),
            &HashSet::new()
        ));
        // Equal: idle.
        assert!(!IndexFacade::indexed_paths_need_sync(
            &set_of(&[&existing]),
            &set_of(&[&existing])
        ));
    }

    // A root indexed outside the CLI (serve's settings reload) is absent
    // from the stored paths the next start diffs against. Sync must diff
    // that root against the index; indexing it as new duplicates every
    // symbol and edge under it.
    #[test]
    fn sync_of_an_already_indexed_root_duplicates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (src, tests) = write_two_root_python_fixture(dir.path());
        let src = src.canonicalize().unwrap();
        let tests = tests.canonicalize().unwrap();
        let mut facade = two_root_facade(dir.path(), &src, &tests);
        facade.index_directory(&src, false).unwrap();
        let mut pending = crate::indexing::pipeline::PendingResolution::default();
        facade
            .index_directory_deferred(&tests, false, &mut pending)
            .unwrap();
        facade.resolve_deferred(&pending).unwrap();
        let (symbols, relationships) = (facade.symbol_count(), facade.relationship_count());

        facade
            .sync_with_config(
                Some(vec![src.clone()]),
                &[src.clone(), tests.clone()],
                false,
            )
            .unwrap();

        assert_eq!(
            (facade.symbol_count(), facade.relationship_count()),
            (symbols, relationships)
        );
        assert_cross_root_edge(&facade, "sync over an indexed root");
    }

    // Serve-lane shape: a settled burst creates the importing and the
    // imported file in DIFFERENT roots, and the batch sync loops the
    // covered roots through per-root incremental runs — importing root
    // first (the order that lost the edge when each run resolved
    // against itself).

    #[test]
    fn deferred_directory_sync_resolves_cross_root_new_file_pair() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let tests = dir.path().join("tests");
        std::fs::create_dir_all(src.join("pkg")).unwrap();
        std::fs::create_dir_all(&tests).unwrap();
        std::fs::write(src.join("pkg/__init__.py"), "").unwrap();
        let mut facade = two_root_facade(dir.path(), &src, &tests);
        facade
            .index_directories_with_options(
                &[src.clone(), tests.clone()],
                false,
                false,
                false,
                None,
                DryRunOutput::default(),
            )
            .unwrap();

        // The burst: both endpoint files appear at once.
        std::fs::write(
            src.join("pkg/mod.py"),
            "def target_function():\n    return 42\n",
        )
        .unwrap();
        std::fs::write(
            tests.join("test_mod.py"),
            "from pkg.mod import target_function\n\ndef test_target_function():\n    assert target_function() == 42\n",
        )
        .unwrap();

        let mut pending = crate::indexing::pipeline::PendingResolution::default();
        facade
            .index_directory_deferred(&tests, false, &mut pending)
            .unwrap();
        facade
            .index_directory_deferred(&src, false, &mut pending)
            .unwrap();
        facade.resolve_deferred(&pending).unwrap();
        assert_cross_root_edge(&facade, "deferred burst sync, tests root first");
    }

    // Modification lane under deferral: both endpoint files content-edit
    // in one multi-root run, so cleanup captures the tests-root inbound
    // edge, root B's cleanup runs between root A's Phase 1 and the
    // single Phase 2, and the rebind re-points after resolution. The
    // edge must survive exactly once.
    #[test]
    fn multi_root_incremental_edit_preserves_cross_root_edge() {
        let dir = tempfile::tempdir().unwrap();
        let (src, tests) = write_two_root_python_fixture(dir.path());
        let mut facade = two_root_facade(dir.path(), &src, &tests);
        let dirs = [src.clone(), tests.clone()];
        facade
            .index_directories_with_options(
                &dirs,
                false,
                false,
                false,
                None,
                DryRunOutput::default(),
            )
            .unwrap();
        assert_cross_root_edge(&facade, "pre-edit");

        // Prepend into the imported file (shifts ranges), append into
        // the importer; both roots carry a modified file in one run.
        std::fs::write(
            src.join("pkg/mod.py"),
            "# shifted\ndef target_function():\n    return 42\n",
        )
        .unwrap();
        std::fs::write(
            tests.join("test_mod.py"),
            "from pkg.mod import target_function\n\ndef test_target_function():\n    assert target_function() == 42\n# touched\n",
        )
        .unwrap();
        facade
            .index_directories_with_options(
                &dirs,
                false,
                false,
                false,
                None,
                DryRunOutput::default(),
            )
            .unwrap();
        assert_cross_root_edge(&facade, "post-edit");
    }

    // =========================================================================
    // Generation-aware construction (open / new bootstrap / flat migration)
    // =========================================================================

    fn settings_for(root: &Path) -> Arc<Settings> {
        Arc::new(Settings {
            index_path: root.to_path_buf(),
            workspace_root: None,
            ..Default::default()
        })
    }

    #[test]
    fn open_reads_an_existing_generation_fixture() {
        let dir = tempfile::tempdir().unwrap();
        let layout = IndexLayout::new(dir.path().to_path_buf());
        let id = GenerationId::generate();
        let settings = settings_for(dir.path());

        // Build a minimal real generation fixture the same way
        // `bootstrap_empty_generation` does: DocumentIndex::new creates the
        // tantivy skeleton, then index.meta + COMPLETE + current are
        // written directly.
        {
            let _doc_index =
                DocumentIndex::new(layout.tantivy_dir(&id), &settings).expect("seed tantivy dir");
        }
        let mut meta = IndexMetadata::new();
        meta.emission_version = Some(EMISSION_SEMANTICS_VERSION);
        meta.save(&layout.gen_dir(&id)).expect("save index.meta");
        Complete {
            id: id.clone(),
            parent: None,
            started_at: 0,
            completed_at: 0,
            builder_version: "0.0.0".to_string(),
            symbol_count: 0,
            file_count: 0,
            files: Vec::new(),
        }
        .write(&layout)
        .expect("write COMPLETE manifest");
        layout.write_current(&id).expect("write current");

        let facade = IndexFacade::open(settings, layout.clone(), id.clone())
            .expect("open must succeed over a fixture generation dir");

        assert_eq!(facade.generation_id(), &id);
        assert_eq!(facade.generation_dir(), layout.gen_dir(&id));
        assert_eq!(
            facade.pipeline.semantic_dir(),
            layout.semantic_dir(&id),
            "the pipeline must write embeddings into the opened generation"
        );
    }

    #[test]
    fn new_over_an_empty_root_bootstraps_and_publishes_an_empty_generation() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings_for(dir.path());

        let facade = IndexFacade::new(settings).expect("new must bootstrap an empty generation");

        assert_eq!(facade.symbol_count(), 0);

        let layout = IndexLayout::new(dir.path().to_path_buf());
        let current = layout
            .read_current()
            .expect("read current")
            .expect("current must be published");
        assert_eq!(&current, facade.generation_id());

        assert!(
            facade
                .generation_dir()
                .join("tantivy")
                .join("meta.json")
                .is_file(),
            "bootstrap must create the tantivy skeleton under gen/<id>/tantivy"
        );
        assert!(
            !dir.path().join("tantivy").is_dir(),
            "artifacts must live under gen/, never directly at the index root"
        );
    }

    #[test]
    fn test_bootstrap_opens_a_generation_published_while_waiting() {
        let dir = tempfile::TempDir::new().unwrap();
        let settings = settings_for(dir.path());
        let layout = IndexLayout::new(dir.path().to_path_buf());
        let gc_lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(layout.gc_lock())
            .expect("open gc.lock");
        gc_lock.lock().expect("hold gc.lock as a publisher would");
        let id = GenerationId::generate();

        let (published, served) = std::thread::scope(|scope| {
            let opener = scope.spawn(|| {
                IndexFacade::new(Arc::clone(&settings)).map(|f| f.generation_id().clone())
            });
            std::thread::sleep(std::time::Duration::from_millis(200));

            // Collected, not asserted: a panic while the lock is held would
            // hang the join.
            let published = (|| -> FacadeResult<()> {
                DocumentIndex::new(layout.tantivy_dir(&id), &settings)?;
                let mut meta = IndexMetadata::new();
                meta.emission_version = Some(EMISSION_SEMANTICS_VERSION);
                meta.save(&layout.gen_dir(&id))?;
                Complete {
                    id: id.clone(),
                    parent: None,
                    started_at: 0,
                    completed_at: 0,
                    builder_version: "0.0.0".to_string(),
                    symbol_count: 0,
                    file_count: 0,
                    files: Vec::new(),
                }
                .write(&layout)?;
                layout.write_current(&id)?;
                Ok(())
            })();

            drop(gc_lock);
            (published, opener.join().expect("opener thread"))
        });

        published.expect("publish a generation");
        assert_eq!(served.expect("facade must open"), id);
        assert_eq!(
            std::fs::read_dir(dir.path().join("gen")).unwrap().count(),
            1
        );
    }

    #[test]
    fn new_over_a_flat_pre_migration_fixture_migrates_it() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings_for(dir.path());

        // Seed a flat (pre-generations) layout directly, bypassing
        // IndexFacade::new so the flat shape is never migrated up front.
        {
            let _doc_index = DocumentIndex::new(dir.path().join("tantivy"), &settings)
                .expect("seed flat tantivy dir");
        }
        let mut meta = IndexMetadata::new();
        meta.emission_version = Some(EMISSION_SEMANTICS_VERSION);
        meta.save(dir.path()).expect("save flat index.meta");

        assert!(dir.path().join("tantivy").join("meta.json").is_file());
        assert!(!dir.path().join("gen").is_dir());

        let facade = IndexFacade::new(settings).expect("new must migrate the flat layout");

        assert!(
            dir.path().join("gen").is_dir(),
            "flat layout must be migrated under gen/"
        );
        assert!(
            !dir.path().join("tantivy").is_dir(),
            "flat tantivy/ must be moved out of the root, not left in place"
        );

        let layout = IndexLayout::new(dir.path().to_path_buf());
        let current = layout
            .read_current()
            .expect("read current")
            .expect("current must be published");
        assert_eq!(&current, facade.generation_id());
    }

    // A pre-generations flat layout must migrate on the first facade open,
    // and a second open of the same root must be a no-op: same generation
    // id, same `index.meta` bytes.
    #[test]
    fn new_migrates_a_flat_layout_and_is_idempotent_on_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("index");
        let settings = settings_for(&root);

        {
            let _doc_index =
                DocumentIndex::new(root.join("tantivy"), &settings).expect("seed flat tantivy");
        }
        std::fs::create_dir_all(root.join("semantic")).unwrap();
        crate::semantic::SemanticMetadata::new("test-model".to_string(), 384, 0)
            .save(&root.join("semantic"))
            .unwrap();
        IndexMetadata::new().save(&root).unwrap();
        assert!(!root.join("current").is_file(), "fixture precondition");
        assert!(!root.join("gen").is_dir(), "fixture precondition");

        let _facade = IndexFacade::new(settings.clone()).unwrap();

        assert!(
            !root.join("tantivy").exists(),
            "flat tantivy/ must move under gen/"
        );
        assert!(
            !root.join("semantic").exists(),
            "flat semantic/ must move under gen/"
        );
        assert!(
            !root.join("index.meta").is_file(),
            "flat index.meta must move under gen/"
        );

        let layout = IndexLayout::new(root.clone());
        let first_id = resolve_current(&layout)
            .unwrap()
            .expect("migrated generation resolves");
        let gen_dir = layout.gen_dir(&first_id);
        assert!(gen_dir.join("tantivy").join("meta.json").is_file());
        assert!(gen_dir.join("semantic").join("metadata.json").is_file());
        let meta_after_first_open = std::fs::read(gen_dir.join("index.meta")).unwrap();

        let _facade_again = IndexFacade::new(settings).unwrap();
        let second_id = resolve_current(&layout)
            .unwrap()
            .expect("current still resolves");
        assert_eq!(first_id, second_id, "reopen must not mint a new generation");
        assert_eq!(
            meta_after_first_open,
            std::fs::read(gen_dir.join("index.meta")).unwrap(),
            "reopen must leave index.meta untouched"
        );
    }

    // Lock for the pipeline's cached result: a second index of unchanged
    // content is `Cached`; an edit is `Indexed` again and replaces the
    // symbols.
    #[test]
    fn index_file_returns_cached_for_unchanged_content_and_indexed_for_an_edit() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("src");
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("a.py");
        std::fs::write(&file, "def alpha():\n    pass\n").unwrap();
        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.add_indexed_path(root.clone()).unwrap();
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();

        let first = facade.index_file(&file).unwrap();
        let crate::IndexingResult::Indexed(file_id) = first else {
            panic!("first index: expected Indexed, got {first:?}");
        };
        assert_eq!(
            facade.index_file(&file).unwrap(),
            crate::IndexingResult::Cached(file_id)
        );

        std::fs::write(&file, "def beta():\n    pass\n").unwrap();
        assert!(matches!(
            facade.index_file(&file).unwrap(),
            crate::IndexingResult::Indexed(_)
        ));
        assert!(facade.find_symbols_by_name("alpha", None).is_empty());
        assert_eq!(facade.find_symbols_by_name("beta", None).len(), 1);
    }

    // S4: with the index writer held by another handle, a deferred
    // resolution must report failure, not success with zero rows.
    #[test]
    fn deferred_resolution_with_writer_held_elsewhere_is_an_error_and_retries() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("src");
        std::fs::create_dir_all(root.join("pkg")).unwrap();
        std::fs::write(root.join("pkg/__init__.py"), "").unwrap();
        std::fs::write(root.join("pkg/mod.py"), "def callee():\n    return 42\n").unwrap();
        std::fs::write(
            root.join("use_mod.py"),
            "from pkg.mod import callee\n\ndef caller():\n    return callee()\n",
        )
        .unwrap();
        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.add_indexed_path(root.clone()).unwrap();
        let settings = std::sync::Arc::new(settings);
        let mut facade = IndexFacade::new(std::sync::Arc::clone(&settings)).unwrap();

        let mut pending = crate::indexing::pipeline::PendingResolution::default();
        facade
            .index_directory_deferred(&root, false, &mut pending)
            .unwrap();

        let other = DocumentIndex::new(facade.document_index().path(), &settings).unwrap();
        other.start_batch().unwrap();

        let err = match facade.resolve_deferred(&pending) {
            Ok(()) => {
                other.rollback_batch().unwrap();
                panic!(
                    "resolution with the writer held elsewhere must fail, got Ok with {} relationship rows",
                    facade.relationship_count()
                );
            }
            Err(e) => e,
        };
        assert!(
            err.is_writer_unavailable(),
            "expected the nothing-written error, got: {err}"
        );
        // The storage source rides along in the message; the watcher
        // classifies lock contention from it.
        assert!(
            err.to_string().contains("Failed to acquire Lockfile"),
            "source not carried: {err}"
        );
        let callers = facade.find_symbols_by_name("caller", None);
        assert_eq!(callers.len(), 1, "one caller symbol expected");
        let caller_id = callers[0].id;
        let rows_before = facade
            .document_index()
            .get_relationships_from(caller_id, RelationKind::Calls)
            .unwrap();
        assert!(rows_before.is_empty(), "nothing written: {rows_before:?}");

        // The value is still held; the retry succeeds once the writer is free.
        other.rollback_batch().unwrap();
        facade.resolve_deferred(&pending).unwrap();
        let rows = facade
            .document_index()
            .get_relationships_from(caller_id, RelationKind::Calls)
            .unwrap();
        assert_eq!(rows.len(), 1, "exactly one Calls row expected: {rows:?}");
        let callee = facade.get_symbol(rows[0].1).unwrap();
        assert_eq!(callee.name.as_ref(), "callee");
    }

    // S1 (story 10): a Defines-only resolution releases the writer. The
    // Defines row is durable and a second handle on the same directory
    // can start a batch once resolve_deferred returns.
    #[test]
    fn deferred_resolution_of_defines_only_set_releases_the_writer() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("src");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("decl.py"),
            "class Widget:\n    def alpha(self):\n        pass\n",
        )
        .unwrap();
        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.add_indexed_path(root.clone()).unwrap();
        let settings = std::sync::Arc::new(settings);
        let mut facade = IndexFacade::new(std::sync::Arc::clone(&settings)).unwrap();

        let mut pending = crate::indexing::pipeline::PendingResolution::default();
        facade
            .index_directory_deferred(&root, false, &mut pending)
            .unwrap();
        facade.resolve_deferred(&pending).unwrap();

        let classes = facade.find_symbols_by_name("Widget", None);
        assert_eq!(classes.len(), 1, "one class symbol expected");
        let rows = facade
            .document_index()
            .get_relationships_from(classes[0].id, RelationKind::Defines)
            .unwrap();
        assert_eq!(rows.len(), 1, "exactly one Defines row expected: {rows:?}");
        assert_eq!(facade.get_symbol(rows[0].1).unwrap().name.as_ref(), "alpha");

        let other = DocumentIndex::new(facade.document_index().path(), &settings).unwrap();
        other
            .start_batch()
            .expect("writer must be released after a Defines-only resolution");
        other.rollback_batch().unwrap();
    }

    // Dangling relative import locks: each fixture's expected row set is a
    // golden captured from the release binary of the tree before typed
    // negative evidence landed, normalized to the relationship multiset
    // (session-scoped ids stripped, endpoints identified by
    // `<root>/<file>`, every metadata field kept, no dedup). Equality
    // proves the fix moved no row these fixtures cover.

    /// The relationship multiset of `facade`, one tab-separated row per
    /// relationship, sorted. Mirrors the golden normalization exactly.
    fn normalized_edges(facade: &IndexFacade) -> String {
        use crate::dump::{DumpFilter, DumpStamp, Rows, write_dump};

        let mut buf = Vec::new();
        let filter = DumpFilter {
            rows: Rows::Relationships,
            ..Default::default()
        };
        let summary = write_dump(facade, DumpStamp::default(), &filter, &mut buf).unwrap();
        assert_eq!(summary.orphan_edges_dropped, 0, "dump dropped orphan edges");
        assert_eq!(summary.duplicate_symbol_ids, 0, "dump saw duplicate ids");

        fn cell(value: &serde_json::Value) -> String {
            match value {
                serde_json::Value::Null => "-".to_string(),
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            }
        }
        fn ident(value: &serde_json::Value) -> String {
            let path = value.as_str().unwrap_or("-").replace('\\', "/");
            let parts: Vec<&str> = path.rsplit('/').take(2).collect();
            parts.into_iter().rev().collect::<Vec<_>>().join("/")
        }

        let mut rows: Vec<String> = std::str::from_utf8(&buf)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|env| env["type"] == "result" && env["meta"]["entity_type"] == "relationship")
            .map(|env| {
                let d = &env["data"];
                let m = &d["metadata"];
                let meta_cell = |key: &str| {
                    if m.is_null() {
                        "-".to_string()
                    } else {
                        cell(&m[key])
                    }
                };
                [
                    cell(&d["relation"]),
                    cell(&d["from"]["name"]),
                    cell(&d["from"]["kind"]),
                    ident(&d["from"]["file_path"]),
                    cell(&d["from"]["line"]),
                    cell(&d["to"]["name"]),
                    cell(&d["to"]["kind"]),
                    ident(&d["to"]["file_path"]),
                    cell(&d["to"]["line"]),
                    meta_cell("line"),
                    meta_cell("column"),
                    meta_cell("receiver"),
                    meta_cell("static_call"),
                    meta_cell("context"),
                ]
                .join("\t")
            })
            .collect();
        rows.sort();
        rows.into_iter().map(|r| r + "\n").collect()
    }

    /// Index `lib` on the force lane and return its relationship multiset.
    fn force_indexed_edges(dir: &Path, lib: &Path) -> String {
        let mut settings = Settings {
            index_path: dir.join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.add_indexed_path(lib.to_path_buf()).unwrap();
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        facade.index_directory(lib, true).unwrap();
        normalized_edges(&facade)
    }

    fn write_lib(dir: &Path, files: &[(&str, &str)]) -> PathBuf {
        let lib = dir.join("lib");
        for (rel, content) in files {
            let path = lib.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        lib
    }

    const SHARED_TARGET: &str = "export function sharedTarget() { return 42; }\n";
    const CALL_SHARED_TARGET: &str = "import { sharedTarget } from './target';\nexport function entry() { return sharedTarget(); }\n";

    /// One `f` at `<dep>` and a caller importing it through `<specifier>`,
    /// indexed on the force lane: the relationship multiset.
    fn single_import_edges(dep: &str, dep_source: &str, caller: &str, specifier: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let lib = write_lib(
            dir.path(),
            &[
                (dep, dep_source),
                (
                    caller,
                    &format!(
                        "import {{ f }} from '{specifier}';\nexport function entry() {{ return f(); }}\n"
                    ),
                ),
            ],
        );
        force_indexed_edges(dir.path(), &lib)
    }

    // A specifier naming a sibling the path generator does not model
    // (`./dep.js` for `dep.ts`, `dep.jsx`, `dep.tsx`, `dep.d.ts`) shares
    // the file's first-dot stem with it, so absence of the literal path
    // is not evidence and main's row survives.
    #[test]
    fn ts_substituted_extension_specifier_rows_equal_golden() {
        assert_eq!(
            single_import_edges(
                "repo_a/dep.ts",
                "export function f() { return 1; }\n",
                "repo_a/caller.ts",
                "./dep.js"
            ),
            include_str!("../../tests/fixtures/dangling_import/f5-ts.rows")
        );
    }

    #[test]
    fn js_specifier_with_jsx_sibling_rows_equal_golden() {
        assert_eq!(
            single_import_edges(
                "repo_a/dep.jsx",
                "export function f() { return 1; }\n",
                "repo_a/caller.js",
                "./dep.js"
            ),
            include_str!("../../tests/fixtures/dangling_import/f5b-js-jsx.rows")
        );
    }

    #[test]
    fn ts_jsx_specifier_with_tsx_sibling_rows_equal_golden() {
        assert_eq!(
            single_import_edges(
                "repo_a/dep.tsx",
                "export function f() { return 1; }\n",
                "repo_a/caller.ts",
                "./dep.jsx"
            ),
            include_str!("../../tests/fixtures/dangling_import/f5b-ts-jsx-tsx.rows")
        );
    }

    #[test]
    fn ts_js_specifier_with_declaration_sibling_rows_equal_golden() {
        assert_eq!(
            single_import_edges(
                "repo_a/dep.d.ts",
                "export declare const f: () => number;\n",
                "repo_a/caller.ts",
                "./dep.js"
            ),
            include_str!("../../tests/fixtures/dangling_import/f5b-ts-dts.rows")
        );
    }

    // A barrel: `./index` is present but does not define `f`, so the
    // lookup is `Unknown` and main's row through the ladder survives.
    #[test]
    fn ts_barrel_reexport_rows_equal_golden() {
        let dir = tempfile::tempdir().unwrap();
        let lib = write_lib(
            dir.path(),
            &[
                ("repo_a/impl.ts", "export function f() { return 1; }\n"),
                ("repo_a/index.ts", "export { f } from './impl';\n"),
                (
                    "repo_a/caller.ts",
                    "import { f } from './index';\nexport function entry() { return f(); }\n",
                ),
            ],
        );
        assert_eq!(
            force_indexed_edges(dir.path(), &lib),
            include_str!("../../tests/fixtures/dangling_import/f6-ts.rows")
        );
    }

    #[test]
    fn js_barrel_reexport_rows_equal_golden() {
        let dir = tempfile::tempdir().unwrap();
        let lib = write_lib(
            dir.path(),
            &[
                ("repo_a/impl.js", "export function f() { return 1; }\n"),
                ("repo_a/index.js", "export { f } from './impl';\n"),
                (
                    "repo_a/caller.js",
                    "import { f } from './index';\nexport function entry() { return f(); }\n",
                ),
            ],
        );
        assert_eq!(
            force_indexed_edges(dir.path(), &lib),
            include_str!("../../tests/fixtures/dangling_import/f6-js.rows")
        );
    }

    // A package specifier is not relative: `Unknown`, and main's row
    // through the ladder survives.
    #[test]
    fn ts_package_specifier_rows_equal_golden() {
        assert_eq!(
            single_import_edges(
                "repo_b/somepkg.ts",
                "export function f() { return 1; }\n",
                "repo_a/caller.ts",
                "somepkg"
            ),
            include_str!("../../tests/fixtures/dangling_import/f8-pkg-ts.rows")
        );
    }

    #[test]
    fn js_package_specifier_rows_equal_golden() {
        assert_eq!(
            single_import_edges(
                "repo_b/somepkg.js",
                "export function f() { return 1; }\n",
                "repo_a/caller.js",
                "somepkg"
            ),
            include_str!("../../tests/fixtures/dangling_import/f8-pkg-js.rows")
        );
    }

    /// Seed `lib` on the force lane and require the golden (positive
    /// control), delete `deleted` under `lib`, then re-index on the
    /// incremental lane and on the force lane: after each, no `kind` row
    /// targets `foreign`.
    fn assert_deletion_kills_kind_rows(
        dir: &Path,
        lib: &Path,
        golden: &str,
        deleted: &str,
        kind: &str,
        foreign: &str,
    ) {
        let mut settings = Settings {
            index_path: dir.join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.add_indexed_path(lib.to_path_buf()).unwrap();
        let mut facade = IndexFacade::new(std::sync::Arc::new(settings)).unwrap();
        facade.index_directory(lib, true).unwrap();
        assert_eq!(normalized_edges(&facade), golden, "positive control");

        std::fs::remove_file(lib.join(deleted)).unwrap();
        let mut wrong: Vec<String> = Vec::new();
        for (lane, force) in [("incremental", false), ("force", true)] {
            facade.index_directory(lib, force).unwrap();
            let rows = normalized_edges(&facade);
            let hits: Vec<&str> = rows
                .lines()
                .filter(|row| {
                    row.starts_with(&format!("{kind}\t")) && row.contains(&format!("\t{foreign}\t"))
                })
                .collect();
            if !hits.is_empty() {
                wrong.push(format!("{lane}:\n{}\n", hits.join("\n")));
            }
        }
        assert!(
            wrong.is_empty(),
            "{kind} rows into {foreign} after deleting {deleted}:\n{}",
            wrong.join("")
        );
    }

    const BASE_CLASS: &str = "export class Base {\n  greet() { return 1; }\n}\n";
    const FOREIGN_BASE_CLASS: &str = "export class Base {\n  greet() { return 2; }\n}\n";
    const CHILD_CLASS: &str = "import { Base } from './base';\nexport class Child extends Base {\n  run() { return this.greet(); }\n}\n";
    const SHAPE_INTERFACE: &str = "export interface Shape {\n  area(): number;\n}\n";

    // Every relation kind honors the negative evidence: after the
    // imported file is deleted, no Extends / Implements / Uses row lands
    // on the foreign namesake.
    #[test]
    fn ts_extends_into_deleted_import_binds_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let lib = write_lib(
            dir.path(),
            &[
                ("repo_a/base.ts", BASE_CLASS),
                ("repo_b/base.ts", FOREIGN_BASE_CLASS),
                ("repo_a/child.ts", CHILD_CLASS),
            ],
        );
        assert_deletion_kills_kind_rows(
            dir.path(),
            &lib,
            include_str!("../../tests/fixtures/dangling_import/f10-extends-ts.rows"),
            "repo_a/base.ts",
            "Extends",
            "repo_b/base.ts",
        );
    }

    #[test]
    fn js_extends_into_deleted_import_binds_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let lib = write_lib(
            dir.path(),
            &[
                ("repo_a/base.js", BASE_CLASS),
                ("repo_b/base.js", FOREIGN_BASE_CLASS),
                ("repo_a/child.js", CHILD_CLASS),
            ],
        );
        assert_deletion_kills_kind_rows(
            dir.path(),
            &lib,
            include_str!("../../tests/fixtures/dangling_import/f10-extends-js.rows"),
            "repo_a/base.js",
            "Extends",
            "repo_b/base.js",
        );
    }

    #[test]
    fn ts_implements_into_deleted_import_binds_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let lib = write_lib(
            dir.path(),
            &[
                ("repo_a/shape.ts", SHAPE_INTERFACE),
                ("repo_b/shape.ts", SHAPE_INTERFACE),
                (
                    "repo_a/square.ts",
                    "import { Shape } from './shape';\nexport class Square implements Shape {\n  area() { return 4; }\n}\n",
                ),
            ],
        );
        assert_deletion_kills_kind_rows(
            dir.path(),
            &lib,
            include_str!("../../tests/fixtures/dangling_import/f10-implements-ts.rows"),
            "repo_a/shape.ts",
            "Implements",
            "repo_b/shape.ts",
        );
    }

    #[test]
    fn ts_uses_into_deleted_import_binds_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let lib = write_lib(
            dir.path(),
            &[
                ("repo_a/shape.ts", SHAPE_INTERFACE),
                ("repo_b/shape.ts", SHAPE_INTERFACE),
                (
                    "repo_a/measure.ts",
                    "import { Shape } from './shape';\nexport function measure(s: Shape): number {\n  return s.area();\n}\n",
                ),
            ],
        );
        assert_deletion_kills_kind_rows(
            dir.path(),
            &lib,
            include_str!("../../tests/fixtures/dangling_import/f10-uses-ts.rows"),
            "repo_a/shape.ts",
            "Uses",
            "repo_b/shape.ts",
        );
    }

    // `./target.js` with no `target.*` sibling indexed and a foreign
    // namesake: no same-stem file a substitution could name, so the
    // specifier is dangling and the namesake must not bind. The shape has
    // no positive control (binding through the substitution is out of
    // scope); the sibling-present cases are the goldens above.
    #[test]
    fn ts_substituted_specifier_with_no_twin_binds_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let lib = write_lib(
            dir.path(),
            &[
                ("repo_b/target.ts", SHARED_TARGET),
                (
                    "repo_a/caller.ts",
                    "import { sharedTarget } from './target.js';\nexport function entry() { return sharedTarget(); }\n",
                ),
            ],
        );
        let rows = force_indexed_edges(dir.path(), &lib);
        assert!(
            !rows.lines().any(|row| row.starts_with("Calls\tentry\t")),
            "a dangling substituted specifier must not bind the foreign namesake:\n{rows}"
        );
    }

    // An indexed target with zero symbols is present: file rows, not
    // symbols, decide presence, so the import is not dangling.
    #[test]
    fn ts_empty_target_file_is_present_rows_equal_golden() {
        let dir = tempfile::tempdir().unwrap();
        let lib = write_lib(
            dir.path(),
            &[
                ("repo_a/target.ts", ""),
                ("repo_b/target.ts", SHARED_TARGET),
                ("repo_a/caller.ts", CALL_SHARED_TARGET),
            ],
        );
        assert_eq!(
            force_indexed_edges(dir.path(), &lib),
            include_str!("../../tests/fixtures/dangling_import/f7-ts.rows")
        );
    }

    #[test]
    fn js_empty_target_file_is_present_rows_equal_golden() {
        let dir = tempfile::tempdir().unwrap();
        let lib = write_lib(
            dir.path(),
            &[
                ("repo_a/target.js", ""),
                ("repo_b/target.js", SHARED_TARGET),
                ("repo_a/caller.js", CALL_SHARED_TARGET),
            ],
        );
        assert_eq!(
            force_indexed_edges(dir.path(), &lib),
            include_str!("../../tests/fixtures/dangling_import/f7-js.rows")
        );
    }

    // A dangling import and a same-name function in the caller file: the
    // scope hit on the file's own definition is independent evidence.
    #[test]
    fn ts_local_definition_wins_over_dangling_import_rows_equal_golden() {
        let dir = tempfile::tempdir().unwrap();
        let lib = write_lib(
            dir.path(),
            &[
                (
                    "repo_b/helper.ts",
                    "export function helper() { return 2; }\n",
                ),
                (
                    "repo_a/caller.ts",
                    "import { helper } from './missing';\nfunction helper() { return 1; }\nexport function entry() { return helper(); }\n",
                ),
            ],
        );
        let rows = force_indexed_edges(dir.path(), &lib);
        assert_eq!(
            rows,
            include_str!("../../tests/fixtures/dangling_import/f9-ts.rows")
        );
        assert!(
            rows.contains("\thelper\tFunction\trepo_a/caller.ts\t"),
            "the call resolves to the local function: {rows}"
        );
    }

    #[test]
    fn js_local_definition_wins_over_dangling_import_rows_equal_golden() {
        let dir = tempfile::tempdir().unwrap();
        let lib = write_lib(
            dir.path(),
            &[
                (
                    "repo_b/helper.js",
                    "export function helper() { return 2; }\n",
                ),
                (
                    "repo_a/caller.js",
                    "import { helper } from './missing';\nfunction helper() { return 1; }\nexport function entry() { return helper(); }\n",
                ),
            ],
        );
        let rows = force_indexed_edges(dir.path(), &lib);
        assert_eq!(
            rows,
            include_str!("../../tests/fixtures/dangling_import/f9-js.rows")
        );
        assert!(
            rows.contains("\thelper\tFunction\trepo_a/caller.js\t"),
            "the call resolves to the local function: {rows}"
        );
    }

    // Aliased named import with the target indexed: the lookup keys on the
    // member name and the file is present, never dangling.
    #[test]
    fn ts_aliased_named_import_rows_equal_golden() {
        let dir = tempfile::tempdir().unwrap();
        let lib = write_lib(
            dir.path(),
            &[
                ("repo_a/dep.ts", "export function f() { return 1; }\n"),
                ("repo_b/dep.ts", "export function f() { return 2; }\n"),
                (
                    "repo_a/caller.ts",
                    "import { f as g } from './dep';\nexport function entry() { return g(); }\n",
                ),
            ],
        );
        assert_eq!(
            force_indexed_edges(dir.path(), &lib),
            include_str!("../../tests/fixtures/dangling_import/f12-ts.rows")
        );
    }

    #[test]
    fn js_aliased_named_import_rows_equal_golden() {
        let dir = tempfile::tempdir().unwrap();
        let lib = write_lib(
            dir.path(),
            &[
                ("repo_a/dep.js", "export function f() { return 1; }\n"),
                ("repo_b/dep.js", "export function f() { return 2; }\n"),
                (
                    "repo_a/caller.js",
                    "import { f as g } from './dep';\nexport function entry() { return g(); }\n",
                ),
            ],
        );
        assert_eq!(
            force_indexed_edges(dir.path(), &lib),
            include_str!("../../tests/fixtures/dangling_import/f12-js.rows")
        );
    }

    // Receiver-bearing calls (static and typed receiver) whose receiver
    // type names a dangling import keep the pre-existing rows: the gate
    // classifies by emitted metadata, and these rows carry a receiver.
    const WIDGET: &str = "export class Widget {\n  render() { return 1; }\n  static create() { return new Widget(); }\n}\n";
    const CALL_WIDGET: &str = "import { Widget } from './widget';\nexport function build() {\n  const w = new Widget();\n  w.render();\n  return Widget.create();\n}\n";

    #[test]
    fn ts_receiver_bearing_calls_on_dangling_import_rows_equal_golden() {
        let dir = tempfile::tempdir().unwrap();
        let lib = write_lib(
            dir.path(),
            &[
                ("repo_b/widget.ts", WIDGET),
                ("repo_a/caller.ts", CALL_WIDGET),
            ],
        );
        assert_eq!(
            force_indexed_edges(dir.path(), &lib),
            include_str!("../../tests/fixtures/dangling_import/f13-ts.rows")
        );
    }

    #[test]
    fn js_receiver_bearing_calls_on_dangling_import_rows_equal_golden() {
        let dir = tempfile::tempdir().unwrap();
        let lib = write_lib(
            dir.path(),
            &[
                ("repo_b/widget.js", WIDGET),
                ("repo_a/caller.js", CALL_WIDGET),
            ],
        );
        assert_eq!(
            force_indexed_edges(dir.path(), &lib),
            include_str!("../../tests/fixtures/dangling_import/f13-js.rows")
        );
    }
}
