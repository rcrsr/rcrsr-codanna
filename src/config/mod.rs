//! Configuration module for the codebase intelligence system.
//!
//! This module provides a layered configuration system that supports:
//! - Default values
//! - TOML configuration file
//! - Environment variable overrides
//! - CLI argument overrides
//!
//! # Environment Variables
//!
//! Environment variables must be prefixed with `CI_` and use double underscores
//! to separate nested levels:
//! - `CI_INDEXING__PARALLELISM=8` sets `indexing.parallelism`
//! - `CI_LOGGING__DEFAULT=debug` sets `logging.default`
//! - `CI_INDEXING__INCLUDE_TESTS=false` sets `indexing.include_tests`
//!
//! For logging, use `RUST_LOG` environment variable directly (standard Rust pattern).

use crate::storage::generation::RetentionPolicy;
use figment::{
    Figment,
    providers::{Env, Format, Serialized, Toml},
};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

mod defaults;
mod init;
mod paths;

pub(crate) use paths::absolutize;

use defaults::*;

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct Settings {
    /// Version of the configuration schema
    #[serde(default = "default_version")]
    pub version: u32,

    /// Path to the index directory
    #[serde(default = "default_index_path")]
    pub index_path: PathBuf,

    /// Workspace root directory (where .codanna is located)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_root: Option<PathBuf>,

    /// Indexing configuration
    #[serde(default)]
    pub indexing: IndexingConfig,

    /// Cached canonicalized paths for fast lookups (not serialized)
    #[serde(skip)]
    pub indexed_paths_cache: Vec<PathBuf>,

    /// Workspace owning the `--config` file, when that file sets no
    /// `workspace_root` (not serialized; see `effective_root`).
    #[serde(skip)]
    pub config_workspace: Option<PathBuf>,

    /// Language-specific settings (IndexMap preserves insertion order)
    #[serde(default)]
    pub languages: IndexMap<String, LanguageConfig>,

    /// MCP server settings
    #[serde(default)]
    pub mcp: McpConfig,

    /// Semantic search settings
    #[serde(default)]
    pub semantic_search: SemanticSearchConfig,

    /// File watching settings
    #[serde(default)]
    pub file_watch: FileWatchConfig,

    /// Server settings (stdio/http mode)
    #[serde(default)]
    pub server: ServerConfig,

    /// Logging configuration
    #[serde(default)]
    pub logging: LoggingConfig,

    /// AI guidance settings for multi-hop queries
    #[serde(default)]
    pub guidance: GuidanceConfig,

    /// Document embedding settings for RAG
    #[serde(default)]
    pub documents: crate::documents::DocumentsConfig,

    /// Caller classification settings (e.g. distinguishing test callers)
    #[serde(default)]
    pub caller_classification: CallerClassificationConfig,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct IndexingConfig {
    /// CPU cores to use for indexing (0 = auto-detect all cores)
    /// Thread counts for each stage are derived from this value
    #[serde(default = "default_parallelism")]
    pub parallelism: usize,

    /// Tantivy heap size in megabytes
    /// Controls memory usage before flushing to disk
    #[serde(default = "default_tantivy_heap_mb")]
    pub tantivy_heap_mb: usize,

    /// Maximum retry attempts for transient file system errors
    /// Handles permission delays from antivirus, SELinux, etc.
    #[serde(default = "default_max_retry_attempts")]
    pub max_retry_attempts: u32,

    /// Maximum age (in hours) a previous (non-current) generation may reach
    /// before the next GC pass deletes it.
    ///
    /// `0` means DELETE EVERY previous generation on the next GC — i.e. `0`
    /// is *immediate deletion*, not "disabled". This is the opposite
    /// convention from `idle_shutdown_minutes`, where `0` means the timeout
    /// is disabled; do not assume the same meaning here.
    #[serde(default = "default_previous_generation_max_age_hours")]
    pub previous_generation_max_age_hours: u64,

    /// Maximum number of previous (non-current) generations kept by a GC
    /// pass, newest first. A previous generation is deleted when it exceeds
    /// this count or `previous_generation_max_age_hours`, whichever comes
    /// first. `0` keeps none.
    #[serde(default = "default_previous_generation_max_count")]
    pub previous_generation_max_count: usize,

    /// Patterns to ignore during indexing
    #[serde(default)]
    pub ignore_patterns: Vec<String>,

    /// List of directories to index
    /// This list is managed by the add-dir and remove-dir commands
    #[serde(default)]
    pub indexed_paths: Vec<PathBuf>,

    // Pipeline settings (parallel indexer)
    /// Symbols per batch before flushing to Tantivy
    #[serde(default = "default_batch_size")]
    pub batch_size: usize,

    /// Batches to accumulate before Tantivy commit
    #[serde(default = "default_batches_per_commit")]
    pub batches_per_commit: usize,

    /// Enable detailed pipeline stage tracing (timing, memory, throughput)
    /// Set logging.modules.pipeline = "info" to see output
    #[serde(default)]
    pub pipeline_tracing: bool,

    /// Show progress bars during indexing (default: true)
    #[serde(default = "default_true")]
    pub show_progress: bool,

    /// Follow symlinked directories during indexing (default: false)
    /// When false, symlinked directories are not descended into; a
    /// warning is logged for each one encountered so the exclusion is
    /// never silent.
    #[serde(default = "default_false")]
    pub follow_links: bool,
}

impl IndexingConfig {
    /// Build the GC [`RetentionPolicy`] from the configured age and count
    /// limits.
    ///
    /// This is the single hours-to-duration conversion point for previous
    /// generation age; all callers should use this accessor rather than
    /// computing `Duration::from_secs(hours * 3600)` inline.
    pub fn previous_generation_retention(&self) -> RetentionPolicy {
        RetentionPolicy {
            max_age: std::time::Duration::from_secs(
                self.previous_generation_max_age_hours.saturating_mul(3600),
            ),
            max_previous: self.previous_generation_max_count,
        }
    }
}

#[cfg(test)]
mod indexing_config_tests {
    use super::*;

    #[test]
    fn test_absent_previous_generation_max_count_defaults_to_three() {
        let config: IndexingConfig = toml::from_str("").expect("parse empty indexing table");

        assert_eq!(config.previous_generation_retention().max_previous, 3);
        assert_eq!(
            IndexingConfig::default()
                .previous_generation_retention()
                .max_previous,
            3
        );
    }

    #[test]
    fn test_explicit_previous_generation_max_count_is_parsed() {
        let config: IndexingConfig =
            toml::from_str("previous_generation_max_count = 7").expect("parse explicit count");

        assert_eq!(config.previous_generation_retention().max_previous, 7);
    }

    #[test]
    fn test_negative_previous_generation_max_count_is_rejected() {
        assert!(toml::from_str::<IndexingConfig>("previous_generation_max_count = -1").is_err());
    }

    #[test]
    fn previous_generation_max_age_saturates_instead_of_overflowing() {
        let config = IndexingConfig {
            previous_generation_max_age_hours: u64::MAX,
            ..IndexingConfig::default()
        };

        // `u64::MAX * 3600` would overflow; saturating multiplication caps at
        // `u64::MAX` seconds, an effectively-infinite cutoff -- the safe
        // direction, since it never deletes rather than wrapping to a small
        // cutoff that would delete everything.
        assert_eq!(
            config.previous_generation_retention().max_age,
            std::time::Duration::from_secs(u64::MAX)
        );
    }
}

/// Source layout for project resolution
/// Determines how source roots are discovered from build configuration files
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum SourceLayout {
    /// Standard JVM layout: src/main/{lang}, src/test/{lang}
    #[default]
    Jvm,
    /// Standard Kotlin Multiplatform: src/commonMain/kotlin, src/jvmMain/kotlin, etc.
    StandardKmp,
    /// Flat KMP layout (ktor-style): common/src/, jvm/src/, posix/src/
    FlatKmp,
}

/// Per-project configuration with explicit source layout
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ProjectConfig {
    /// Path to the project configuration file (e.g., build.gradle.kts)
    pub config_file: PathBuf,

    /// Source layout for this project
    #[serde(default)]
    pub source_layout: SourceLayout,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct LanguageConfig {
    /// Whether this language is enabled
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// File extensions for this language
    #[serde(default)]
    pub extensions: Vec<String>,

    /// Additional parser options
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub parser_options: HashMap<String, serde_json::Value>,

    /// Project configuration files to monitor (e.g., tsconfig.json, pyproject.toml)
    /// Empty by default - project resolution is opt-in
    /// For simple cases where auto-detection works
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub config_files: Vec<PathBuf>,

    /// Per-project configuration with explicit source layout
    /// Use when auto-detection fails (e.g., custom build plugins)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub projects: Vec<ProjectConfig>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct McpConfig {
    /// Maximum context size in bytes
    #[serde(default = "default_max_context_size")]
    pub max_context_size: usize,

    /// `Host` allowlist for Streamable HTTP inbound. None ⇒ loopback-only default.
    #[serde(default)]
    pub allowed_hosts: Option<Vec<String>>,

    /// `Origin` allowlist for Streamable HTTP inbound. None ⇒ no Origin check.
    #[serde(default)]
    pub allowed_origins: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct SemanticSearchConfig {
    /// Enable semantic search
    #[serde(default = "default_false")]
    pub enabled: bool,

    /// Model to use for embeddings
    #[serde(default = "default_embedding_model")]
    pub model: String,

    /// Similarity threshold for search results
    #[serde(default = "default_similarity_threshold")]
    pub threshold: f32,

    /// Number of local embedding model instances and the size of the
    /// process-wide ONNX Runtime thread pool they share, so about `2N-1`
    /// threads are busy at peak (`N-1` pool threads plus the `N` workers
    /// calling into it). Clamped to `1..=available_parallelism`. Fixed at
    /// the first embedding in a process; a reload under `serve --watch`
    /// takes effect after a restart.
    #[serde(default = "default_embedding_threads")]
    pub embedding_threads: usize,

    /// Remote embedding server URL (OpenAI-compatible, e.g. http://host:8100).
    /// When set, local fastembed is bypassed and this endpoint is used instead.
    /// Overrideable via CODANNA_EMBED_URL env var.
    #[serde(default)]
    pub remote_url: Option<String>,

    /// Model name to send to the remote embedding server.
    /// Overrideable via CODANNA_EMBED_MODEL env var.
    #[serde(default)]
    pub remote_model: Option<String>,

    /// Output dimension of the remote embedding model.
    /// Required when remote_url is set. Overrideable via CODANNA_EMBED_DIM env var.
    #[serde(default)]
    pub remote_dim: Option<usize>,
    // API key: set CODANNA_EMBED_API_KEY environment variable.
    // Intentionally not a config field -- secrets must not live in shared config files.
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct FileWatchConfig {
    /// Enable automatic file watching for indexed files
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Debounce interval in milliseconds (default: 500ms)
    #[serde(default = "default_debounce_ms")]
    pub debounce_ms: u64,

    /// Force a full refresh when the OS watch event queue overflows
    /// (default: true)
    #[serde(default = "default_true")]
    pub refresh_on_overflow: bool,

    /// Opt-in: arm exactly one catch-up reindex at watcher startup, to
    /// re-converge with any changes made while the watcher was not running.
    /// Independent of `refresh_on_overflow` (which governs overflow of the
    /// live watch queue, not startup). A catch-up reindex is incremental: it
    /// clones the current generation (Tantivy segments are hardlinked; the
    /// semantic store files are hardlinked too, `index.meta` is byte-copied)
    /// and walks the registered indexed paths, re-parsing and re-embedding
    /// only files whose content hash changed and cleaning up symbols for
    /// files that vanished from disk while the watcher was down; unchanged
    /// files cost nothing. If a previously-indexed root was removed from
    /// `indexing.indexed_paths`, or its directory no longer exists, and at
    /// least one other configured root is still valid, the catch-up
    /// automatically falls back to a one-time fresh rebuild so that root's
    /// symbols don't linger; if *no* configured root remains valid, the
    /// catch-up skips entirely and stale symbols are left untouched --
    /// `codanna index --force` will also refuse in that case (no paths
    /// exist to rebuild from), so deregister the stale path with `codanna
    /// remove-dir <path>` or register a valid one with `codanna index
    /// <new-path>`. (default: false, opt-in)
    #[serde(default)]
    pub startup_catch_up: bool,

    /// Reserved: number of changes within the debounce window that would
    /// trigger a churn-based refresh. Not yet consumed by the watcher.
    /// (default: 0, disabled)
    #[serde(default)]
    pub churn_threshold: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallerClassificationConfig {
    /// Glob-style patterns used to classify a caller's source path as a test
    #[serde(default = "default_test_path_patterns")]
    pub test_path_patterns: Vec<String>,
}

impl Default for CallerClassificationConfig {
    fn default() -> Self {
        Self {
            test_path_patterns: default_test_path_patterns(),
        }
    }
}

/// Upper bound, in milliseconds, clamped onto `ServerConfig::spawn_timeout_ms`
/// and `ServerConfig::spawn_max_wait_ms` at load time (see
/// `Settings::normalize_loaded`). Both values feed `Duration::from_millis`
/// and `Instant::now() + duration` in `serve_discovery`'s wait loops, and
/// `Instant` addition panics on overflow; an unreasonably large configured
/// value (e.g. a typo adding extra zeros) is clamped here rather than left to
/// panic deep in a wait loop. One hour comfortably exceeds any legitimate
/// cold-start wait.
const MAX_SPAWN_WAIT_MS: u64 = 3_600_000;

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ServerConfig {
    /// Default server mode: "stdio" or "http"
    #[serde(default = "default_server_mode")]
    pub mode: String,

    /// HTTP server bind address
    #[serde(default = "default_bind_address")]
    pub bind: String,

    /// Watch interval for stdio mode (seconds)
    #[serde(default = "default_watch_interval")]
    pub watch_interval: u64,

    /// Whether the proxy mode auto-spawns a backing server process
    #[serde(default = "default_auto_spawn")]
    pub auto_spawn: bool,

    /// Timeout for spawning the backing server, in milliseconds
    #[serde(default = "default_spawn_timeout_ms")]
    pub spawn_timeout_ms: u64,

    /// Hard ceiling on waiting for a spawn that is still alive past
    /// `spawn_timeout_ms` (a slow cold start), in milliseconds
    #[serde(default = "default_spawn_max_wait_ms")]
    pub spawn_max_wait_ms: u64,

    /// Poll interval while waiting for the backing server to become healthy, in milliseconds
    #[serde(default = "default_health_poll_ms")]
    pub health_poll_ms: u64,

    /// Idle shutdown timeout for the backing server, in minutes.
    /// Defaults to 240 (4 hours); 0 disables idle shutdown.
    #[serde(default = "default_idle_shutdown_minutes")]
    pub idle_shutdown_minutes: u64,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct LoggingConfig {
    /// Default log level for all modules
    /// Valid values: "error", "warn", "info", "debug", "trace"
    #[serde(default = "default_log_level")]
    pub default: String,

    /// Per-module log level overrides (IndexMap preserves insertion order)
    /// Example: { "tantivy" = "warn", "watcher" = "debug" }
    #[serde(default)]
    pub modules: IndexMap<String, String>,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            default: default_log_level(),
            modules: default_logging_modules(),
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct GuidanceConfig {
    /// Enable AI guidance system
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Templates for specific tools
    #[serde(default)]
    pub templates: IndexMap<String, GuidanceTemplate>,

    /// Global template variables
    #[serde(default)]
    pub variables: IndexMap<String, String>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct GuidanceTemplate {
    /// Template for no results
    #[serde(skip_serializing_if = "Option::is_none")]
    pub no_results: Option<String>,

    /// Template for single result
    #[serde(skip_serializing_if = "Option::is_none")]
    pub single_result: Option<String>,

    /// Template for multiple results
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multiple_results: Option<String>,

    /// Custom templates for specific count ranges
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom: Vec<GuidanceRange>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct GuidanceRange {
    /// Minimum count (inclusive)
    pub min: usize,
    /// Maximum count (inclusive, None = unbounded)
    pub max: Option<usize>,
    /// Template to use
    pub template: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: default_version(),
            index_path: default_index_path(),
            workspace_root: None,
            indexing: IndexingConfig::default(),
            indexed_paths_cache: Vec::new(),
            config_workspace: None,
            languages: generate_language_defaults(), // Now uses registry
            mcp: McpConfig::default(),
            semantic_search: SemanticSearchConfig::default(),
            file_watch: FileWatchConfig::default(),
            server: ServerConfig::default(),
            logging: LoggingConfig::default(),
            guidance: GuidanceConfig::default(),
            documents: crate::documents::DocumentsConfig::default(),
            caller_classification: CallerClassificationConfig::default(),
        }
    }
}

impl Default for IndexingConfig {
    fn default() -> Self {
        Self {
            parallelism: default_parallelism(),
            tantivy_heap_mb: default_tantivy_heap_mb(),
            max_retry_attempts: default_max_retry_attempts(),
            previous_generation_max_age_hours: default_previous_generation_max_age_hours(),
            previous_generation_max_count: default_previous_generation_max_count(),
            // No default patterns: `target/**`, `node_modules/**`, `.git/**`,
            // and `*.generated.*` are already excluded by the default
            // `.codannaignore` shipped by `codanna init`, so duplicating
            // them here is redundant now that `ignore_patterns` is live.
            ignore_patterns: Vec::new(),
            indexed_paths: Vec::new(),
            batch_size: default_batch_size(),
            batches_per_commit: default_batches_per_commit(),
            pipeline_tracing: false,
            show_progress: true,
            follow_links: false,
        }
    }
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            max_context_size: default_max_context_size(),
            allowed_hosts: None,
            allowed_origins: None,
        }
    }
}

impl Default for SemanticSearchConfig {
    fn default() -> Self {
        Self {
            enabled: true, // Enabled by default for better code intelligence
            model: default_embedding_model(),
            threshold: default_similarity_threshold(),
            embedding_threads: default_embedding_threads(),
            remote_url: None,
            remote_model: None,
            remote_dim: None,
        }
    }
}

impl Default for FileWatchConfig {
    fn default() -> Self {
        Self {
            enabled: true, // Default to enabled for better user experience
            debounce_ms: default_debounce_ms(),
            refresh_on_overflow: default_true(),
            startup_catch_up: false,
            churn_threshold: 0,
        }
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            mode: default_server_mode(),
            bind: default_bind_address(),
            watch_interval: default_watch_interval(),
            auto_spawn: default_auto_spawn(),
            spawn_timeout_ms: default_spawn_timeout_ms(),
            spawn_max_wait_ms: default_spawn_max_wait_ms(),
            health_poll_ms: default_health_poll_ms(),
            idle_shutdown_minutes: default_idle_shutdown_minutes(),
        }
    }
}

impl Default for GuidanceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            templates: default_guidance_templates(),
            variables: default_guidance_variables(),
        }
    }
}

impl Settings {
    /// Create settings specifically for init_config_file
    /// This populates all dynamic fields based on the current environment
    pub fn for_init(root: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        // The recorded root must be canonical (see normalize_loaded).
        let settings = Self {
            workspace_root: Some(root.canonicalize().unwrap_or_else(|_| root.to_path_buf())),
            // All other fields use defaults (including registry languages)
            ..Self::default()
        };

        Ok(settings)
    }

    /// Load configuration from all sources
    pub fn load() -> Result<Self, Box<figment::Error>> {
        // Try to find the workspace root by looking for config directory
        let found_config = Self::find_workspace_config();

        // Defaults, then the workspace config file if there is one
        file_layers(found_config.as_deref())
            // Layer in environment variables with CI_ prefix
            // Use double underscore (__) to separate nested levels
            // Single underscore (_) remains as is within field names
            .merge(env_overrides())
            // Extract into Settings struct
            .extract()
            .map_err(Box::new)
            .map(|mut settings: Settings| {
                // If workspace_root is not set in config, detect it
                if settings.workspace_root.is_none() {
                    settings.workspace_root = Self::workspace_root();
                }
                let settings = settings.normalize_loaded(found_config.as_deref());

                // `churn_threshold` is reserved for a future churn-based
                // refresh trigger and is not yet consumed by the watcher;
                // warn so a user who configures it isn't met with silent
                // no-op behavior.
                if settings.file_watch.churn_threshold != 0 {
                    tracing::warn!(
                        "file_watch.churn_threshold is set to {} but is not yet consumed by the watcher; it has no effect",
                        settings.file_watch.churn_threshold
                    );
                }

                settings
            })
    }

    /// Recorded paths are compared (`starts_with` / `strip_prefix`) against
    /// canonicalized file paths downstream; a symlink component in a recorded
    /// path silently kills those comparisons. Canonicalize at the load
    /// boundary; nonexistent paths stay verbatim.
    fn normalize_loaded(mut self, config_path: Option<&Path>) -> Self {
        if let Some(root) = self.workspace_root.take() {
            self.workspace_root = Some(root.canonicalize().unwrap_or(root));
        }
        self.server.spawn_timeout_ms = self.server.spawn_timeout_ms.min(MAX_SPAWN_WAIT_MS);
        self.server.spawn_max_wait_ms = self.server.spawn_max_wait_ms.min(MAX_SPAWN_WAIT_MS);
        self.sync_indexed_path_cache(config_path);
        self
    }

    /// The `settings.toml` path of the current directory's workspace, found
    /// as [`Settings::workspace_root`] does. The file itself may not exist.
    pub fn find_workspace_config() -> Option<PathBuf> {
        Self::workspace_root().map(|root| {
            root.join(crate::init::local_dir_name())
                .join("settings.toml")
        })
    }

    /// Check if configuration is properly initialized
    pub fn check_init() -> Result<(), String> {
        // Try to find workspace config
        let config_path = if let Some(path) = Self::find_workspace_config() {
            path
        } else {
            // No workspace found, check current directory
            PathBuf::from(".codanna/settings.toml")
        };

        // Check if settings.toml exists
        if !config_path.exists() {
            return Err(
                "No configuration file found. Run `codanna init`, or pass `--config` \
                 to use a parent workspace"
                    .to_string(),
            );
        }

        // Try to parse the config file to check if it's valid
        match std::fs::read_to_string(&config_path) {
            Ok(content) => {
                if let Err(e) = toml::from_str::<Settings>(&content) {
                    return Err(format!(
                        "Configuration file is corrupted: {e}\nRun 'codanna init --force' to regenerate."
                    ));
                }
            }
            Err(e) => {
                return Err(format!("Cannot read configuration file: {e}"));
            }
        }

        Ok(())
    }

    /// Get the workspace root directory (where config directory is located):
    /// the nearest one at or above the current directory, within its repository.
    pub fn workspace_root() -> Option<PathBuf> {
        let current = std::env::current_dir().ok()?;
        find_workspace_dir(&current, dirs::home_dir().as_deref())
    }

    /// Load configuration from a specific file
    pub fn load_from(path: impl AsRef<std::path::Path>) -> Result<Self, Box<figment::Error>> {
        let path = path.as_ref();
        file_layers(Some(path))
            .merge(env_overrides())
            .extract()
            .map(|settings: Settings| settings.normalize_loaded(Some(path)))
            .map_err(Box::new)
    }

    /// For `--config`: records the workspace owning a file directly inside a
    /// local config directory that sets no `workspace_root`.
    ///
    /// `workspace_root` itself stays unset. It decides the form of the paths
    /// stored in the index, so filling it in would leave the rows of an
    /// existing index unmatched: duplicated on update, never removed.
    pub fn adopt_config_workspace(&mut self, config_path: &Path) {
        if self.workspace_root.is_none() && config_path.is_file() {
            self.config_workspace = workspace_of_config(config_path);
        }
    }

    /// The root for server discovery and path containment: `workspace_root`,
    /// else the workspace owning the `--config` file.
    pub(crate) fn effective_root(&self) -> Option<&Path> {
        self.workspace_root
            .as_deref()
            .or(self.config_workspace.as_deref())
    }

    /// Settings as `path` holds them, without env overrides, for callers that
    /// save them back. A file about to be created inside a local config
    /// directory records its workspace, as `codanna init` does.
    pub(crate) fn load_for_edit(path: impl AsRef<Path>) -> Result<Self, Box<figment::Error>> {
        let path = path.as_ref();
        file_layers(Some(path))
            .extract()
            .map(|mut settings: Settings| {
                if !path.is_file() && settings.workspace_root.is_none() {
                    settings.workspace_root = workspace_of_config(path);
                }
                settings.normalize_loaded(Some(path))
            })
            .map_err(Box::new)
    }

    /// Save current configuration to file
    pub fn save(
        &self,
        path: impl AsRef<std::path::Path>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let parent = path.as_ref().parent().ok_or("Invalid path")?;
        std::fs::create_dir_all(parent)?;

        let toml_string = toml::to_string_pretty(self)?;
        let toml_with_comments = Self::add_config_comments(toml_string);
        std::fs::write(path, toml_with_comments)?;

        Ok(())
    }
}

/// Defaults overlaid with exactly `path`; a missing file adds nothing.
fn file_layers(path: Option<&Path>) -> Figment {
    let figment = Figment::new().merge(Serialized::defaults(Settings::default()));
    // `Toml::file` searches parent directories for a relative path, and
    // `file_exact` errors on a missing file, so guard the exact provider.
    match path {
        Some(path) if path.is_file() => figment.merge(Toml::file_exact(path)),
        _ => figment,
    }
}

/// The workspace a config file directly inside a local config directory
/// belongs to; `None` for a file anywhere else.
fn workspace_of_config(path: &Path) -> Option<PathBuf> {
    let path = absolutize(path);
    if path.parent()?.file_name()? != crate::init::local_dir_name() {
        return None;
    }
    let root = crate::init::config_anchor_dir(&path)?;
    Some(root.canonicalize().unwrap_or(root))
}

/// `CI_` overrides; `__` separates nested levels.
///
/// A non-table value for a whole table (`CI_SERVER=yes`, as CI runners set it)
/// is not an override and is ignored, because it would fail the load. An inline
/// table (`CI_SERVER={mode="http"}`) applies.
fn env_overrides() -> Env {
    let defaults = toml::Table::try_from(Settings::default())
        .expect("default settings serialize to a TOML table");
    let env = Env::prefixed("CI_");
    let ignored: Vec<String> = env
        .iter()
        .filter(|(key, value)| {
            defaults
                .get(key.as_str())
                .is_some_and(toml::Value::is_table)
                && !matches!(value.parse(), Ok(figment::value::Value::Dict(..)))
        })
        .map(|(key, _)| key.as_str().to_owned())
        .collect();
    env.filter(move |key| !ignored.iter().any(|name| *key == name.as_str()))
        .split("__")
}

/// The nearest workspace directory at or above `start`, bounded by the
/// repository. At each directory, walking upward:
///
/// 1. A local config directory makes it the workspace. HOME's counts only if
///    it holds a `settings.toml` and no submodule or linked worktree was
///    passed on the way up, because HOME otherwise carries just the global
///    data directory; a rejected one stops the walk.
/// 2. A `.git` file pointing into another repository's git directory marks a
///    linked worktree or submodule: the walk notes it and continues (see
///    [`is_linked_checkout`]).
/// 3. Any other `.git` entry marks a standalone repository: the walk stops.
///
/// A linked checkout does not stop the walk because it is part of another
/// repository, so the workspace enclosing it may legitimately own it.
/// HOME is compared canonically; the result keeps the form of `start`.
fn find_workspace_dir(start: &Path, home: Option<&Path>) -> Option<PathBuf> {
    let canonical = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let home = home.map(canonical);
    let local_dir = crate::init::local_dir_name();
    let mut passed_git = false;

    for dir in start.ancestors() {
        let config_dir = dir.join(local_dir);
        if config_dir.is_dir() {
            let is_home = home.as_deref() == Some(canonical(dir).as_path());
            if !is_home || (!passed_git && config_dir.join("settings.toml").is_file()) {
                return Some(dir.to_path_buf());
            }
            break;
        }

        let git = dir.join(".git");
        // `symlink_metadata` also sees a dangling symlink.
        if git.symlink_metadata().is_ok() {
            if !is_linked_checkout(&git) {
                break;
            }
            passed_git = true;
        }
    }

    None
}

/// Whether `git` is a `gitdir:` file of a linked worktree or submodule. A
/// `--separate-git-dir` checkout has such a file too, but its target is neither
/// `worktrees/<name>` nor under the `modules` of a git directory.
///
/// Limit: a submodule of a repository whose git directory is not named `*.git`
/// counts as standalone.
fn is_linked_checkout(git: &Path) -> bool {
    // A `.git` that is not a readable file (a directory, a dangling symlink)
    // is not a linked checkout.
    let Ok(content) = std::fs::read_to_string(git) else {
        return false;
    };
    let Some(target) = content.strip_prefix("gitdir:") else {
        return false;
    };
    let parts: Vec<_> = Path::new(target.trim())
        .components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect();
    let worktree = matches!(parts.as_slice(), [.., dir, _] if dir == "worktrees");
    let submodule = parts.iter().enumerate().any(|(at, part)| {
        part == "modules"
            && (at >= 1 && parts[at - 1].ends_with(".git")
                || at >= 2 && parts[at - 2] == "worktrees")
    });
    worktree || submodule
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn test_guidance_templates_serialize_in_insertion_order() {
        let settings = Settings::default();
        let toml_string = toml::to_string_pretty(&settings).unwrap();

        let expected_order = [
            "semantic_search_docs",
            "find_symbol",
            "get_calls",
            "find_callers",
            "analyze_impact",
            "search_symbols",
            "semantic_search_with_context",
            "get_index_info",
        ];

        let positions: Vec<usize> = expected_order
            .iter()
            .map(|name| {
                let header = format!("[guidance.templates.{name}]");
                toml_string
                    .find(&header)
                    .unwrap_or_else(|| panic!("missing table header {header}"))
            })
            .collect();

        assert!(
            positions.windows(2).all(|w| w[0] < w[1]),
            "guidance templates serialized out of insertion order: {positions:?}"
        );
    }

    #[test]
    fn test_default_settings() {
        let settings = Settings::default();
        assert_eq!(settings.version, 1);
        // Use the correct local dir name for test mode
        let expected_index_path = PathBuf::from(format!("{}/index", crate::init::local_dir_name()));
        assert_eq!(settings.index_path, expected_index_path);
        assert!(settings.indexing.parallelism > 0);
        assert!(settings.languages.contains_key("rust"));
    }

    #[test]
    fn test_load_from_missing_file_uses_defaults() {
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("absent").join("settings.toml");

        let settings = Settings::load_from(&config_path).unwrap();

        assert_eq!(settings.version, Settings::default().version);
        assert_eq!(settings.index_path, Settings::default().index_path);
    }

    /// Filling in `workspace_root` would change the form of stored paths and
    /// leave an existing index's rows unmatched.
    #[test]
    fn test_adopt_config_workspace_leaves_workspace_root_unset() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().canonicalize().unwrap();
        make_configured(&root);
        let config_path = root
            .join(crate::init::local_dir_name())
            .join("settings.toml");

        let mut settings = Settings::load_from(&config_path).unwrap();
        settings.adopt_config_workspace(&config_path);
        assert_eq!(settings.workspace_root, None);
        assert_eq!(settings.effective_root(), Some(root.as_path()));

        let configured = root.join("configured");
        settings.workspace_root = Some(configured.clone());
        settings.adopt_config_workspace(&config_path);
        assert_eq!(settings.effective_root(), Some(configured.as_path()));
    }

    #[test]
    fn test_load_for_edit_reads_only_the_file() {
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("settings.toml");
        fs::write(&config_path, "version = 2\n[indexing]\nparallelism = 3\n").unwrap();

        let settings = Settings::load_for_edit(&config_path).unwrap();
        assert_eq!(settings.version, 2);
        assert_eq!(settings.indexing.parallelism, 3);

        let missing = Settings::load_for_edit(temp_dir.path().join("absent.toml")).unwrap();
        assert_eq!(missing.version, Settings::default().version);
        assert_eq!(missing.index_path, Settings::default().index_path);
    }

    #[test]
    fn test_load_from_toml() {
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("settings.toml");

        // ignore_patterns and include_tests are stale keys (the former
        // was removed as a dead knob); loading must tolerate them.
        let toml_content = r#"
version = 2

[indexing]
parallelism = 4
ignore_patterns = ["custom/**"]
include_tests = false

[mcp]
max_context_size = 200000

[languages.rust]
enabled = false
"#;

        fs::write(&config_path, toml_content).unwrap();

        let settings = Settings::load_from(&config_path).unwrap();
        assert_eq!(settings.version, 2);
        assert_eq!(settings.indexing.parallelism, 4);
        assert_eq!(settings.mcp.max_context_size, 200000);
        assert!(!settings.languages["rust"].enabled);
    }

    /// Both fields feed `Duration::from_millis` and `Instant::now() + dur` in
    /// `serve_discovery`'s wait loops; `Instant` addition panics on overflow,
    /// so a configured value larger than [`MAX_SPAWN_WAIT_MS`] must be
    /// clamped at load time rather than left to panic in a wait loop.
    #[test]
    fn load_from_clamps_oversized_spawn_wait_fields() {
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("settings.toml");

        fs::write(
            &config_path,
            format!(
                "[server]\nspawn_timeout_ms = {}\nspawn_max_wait_ms = {}\n",
                i64::MAX,
                MAX_SPAWN_WAIT_MS + 1
            ),
        )
        .unwrap();

        let settings = Settings::load_from(&config_path).unwrap();
        assert_eq!(settings.server.spawn_timeout_ms, MAX_SPAWN_WAIT_MS);
        assert_eq!(settings.server.spawn_max_wait_ms, MAX_SPAWN_WAIT_MS);
    }

    #[cfg(unix)]
    #[test]
    fn load_from_canonicalizes_symlinked_workspace_root() {
        let temp_dir = TempDir::new().unwrap();
        let real = temp_dir.path().join("real");
        fs::create_dir_all(&real).unwrap();
        let link = temp_dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let config_path = temp_dir.path().join("settings.toml");
        fs::write(
            &config_path,
            format!("workspace_root = \"{}\"\n", link.display()),
        )
        .unwrap();

        let settings = Settings::load_from(&config_path).unwrap();
        assert_eq!(
            settings.workspace_root,
            Some(real.canonicalize().unwrap()),
            "recorded root carrying a symlink component must load canonicalized"
        );
    }

    #[test]
    fn load_from_keeps_nonexistent_workspace_root_verbatim() {
        let temp_dir = TempDir::new().unwrap();
        let gone = temp_dir.path().join("no-such-dir");

        let config_path = temp_dir.path().join("settings.toml");
        // Serialize instead of hand-formatting: a raw Windows path in a TOML
        // basic string parses `\U` as a unicode escape and errors the load.
        let mut table = toml::value::Table::new();
        table.insert(
            "workspace_root".into(),
            toml::Value::String(gone.display().to_string()),
        );
        fs::write(
            &config_path,
            toml::to_string(&toml::Value::Table(table)).unwrap(),
        )
        .unwrap();

        let settings = Settings::load_from(&config_path)
            .expect("nonexistent recorded root must not error the load");
        assert_eq!(settings.workspace_root, Some(gone));
    }

    #[cfg(unix)]
    #[test]
    fn load_from_canonicalizes_indexed_paths_cache_only() {
        let temp_dir = TempDir::new().unwrap();
        let real = temp_dir.path().join("real");
        fs::create_dir_all(&real).unwrap();
        let link = temp_dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let config_path = temp_dir.path().join("settings.toml");
        fs::write(
            &config_path,
            format!("[indexing]\nindexed_paths = [\"{}\"]\n", link.display()),
        )
        .unwrap();

        let settings = Settings::load_from(&config_path).unwrap();
        assert_eq!(
            settings.indexed_paths_cache,
            vec![real.canonicalize().unwrap()],
            "comparison cache must hold canonical paths"
        );
        assert_eq!(
            settings.indexing.indexed_paths,
            vec![link],
            "serialized list must round-trip the user's file verbatim"
        );
    }

    fn write_settings(dir: &Path, name: &str, body: &str) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn load_from_resolves_relative_indexed_paths_against_workspace_not_cwd() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        let config = write_settings(
            &root.join(crate::init::local_dir_name()),
            "settings.toml",
            "[indexing]\nindexed_paths = [\".\", \"src\"]\n",
        );

        let settings = Settings::load_from(&config).unwrap();
        assert_eq!(
            settings.indexed_paths_cache,
            vec![root.clone(), root.join("src")]
        );
        assert_eq!(
            settings.indexing.indexed_paths,
            vec![PathBuf::from("."), PathBuf::from("src")]
        );
    }

    #[test]
    fn load_from_resolves_relative_paths_against_config_parent_outside_local_dir() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().canonicalize().unwrap();
        let config = write_settings(
            &root,
            "custom.toml",
            "[indexing]\nindexed_paths = [\".\"]\n",
        );

        let settings = Settings::load_from(&config).unwrap();
        assert_eq!(settings.indexed_paths_cache, vec![root]);
    }

    #[test]
    fn load_from_keeps_absolute_joined_path_for_missing_relative_root() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().canonicalize().unwrap();
        let config = write_settings(
            &root.join(crate::init::local_dir_name()),
            "settings.toml",
            "[indexing]\nindexed_paths = [\"missing\"]\n",
        );

        let settings = Settings::load_from(&config).unwrap();
        assert_eq!(settings.indexed_paths_cache, vec![root.join("missing")]);
    }

    #[test]
    fn load_from_ignores_stale_serialized_workspace_root_for_relative_paths() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().canonicalize().unwrap();
        let config = write_settings(
            &root.join(crate::init::local_dir_name()),
            "settings.toml",
            "workspace_root = \"/nonexistent/old\"\n[indexing]\nindexed_paths = [\".\"]\n",
        );

        let settings = Settings::load_from(&config).unwrap();
        assert_eq!(settings.indexed_paths_cache, vec![root]);
    }

    #[test]
    fn save_round_trips_relative_indexed_paths_verbatim() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().canonicalize().unwrap();
        let config = write_settings(
            &root.join(crate::init::local_dir_name()),
            "settings.toml",
            "[indexing]\nindexed_paths = [\".\"]\n",
        );

        let settings = Settings::load_from(&config).unwrap();
        let saved = root.join("saved.toml");
        settings.save(&saved).unwrap();
        let reloaded = Settings::load_from(&saved).unwrap();
        assert_eq!(reloaded.indexing.indexed_paths, vec![PathBuf::from(".")]);
    }

    #[test]
    fn test_server_config_minimal_toml_uses_proxy_defaults() {
        let toml_content = r#"
mode = "stdio"
"#;
        let server: ServerConfig = toml::from_str(toml_content).unwrap();
        assert_eq!(server.mode, "stdio");
        assert_eq!(server.bind, default_bind_address());
        assert_eq!(server.watch_interval, default_watch_interval());
        assert!(server.auto_spawn);
        assert_eq!(server.spawn_timeout_ms, 8000);
        assert_eq!(server.spawn_max_wait_ms, 120_000);
        assert_eq!(server.health_poll_ms, 100);
        assert_eq!(
            server.idle_shutdown_minutes,
            default_idle_shutdown_minutes()
        );
    }

    #[test]
    fn test_server_config_idle_shutdown_minutes_parses_explicit_value() {
        let toml_content = r#"
mode = "stdio"
idle_shutdown_minutes = 1
"#;
        let server: ServerConfig = toml::from_str(toml_content).unwrap();
        assert_eq!(server.idle_shutdown_minutes, 1);
    }

    #[test]
    fn test_server_config_proxy_mode_round_trips() {
        let toml_content = r#"
mode = "proxy"
"#;
        let server: ServerConfig = toml::from_str(toml_content).unwrap();
        assert_eq!(server.mode, "proxy");

        let serialized = toml::to_string(&server).unwrap();
        let round_tripped: ServerConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(round_tripped.mode, "proxy");
        assert_eq!(round_tripped.auto_spawn, server.auto_spawn);
        assert_eq!(round_tripped.spawn_timeout_ms, server.spawn_timeout_ms);
        assert_eq!(round_tripped.spawn_max_wait_ms, server.spawn_max_wait_ms);
        assert_eq!(round_tripped.health_poll_ms, server.health_poll_ms);
    }

    #[test]
    fn test_save_settings() {
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("settings.toml");

        let mut settings = Settings::default();
        settings.indexing.parallelism = 2;
        settings.mcp.max_context_size = 50000;

        settings.save(&config_path).unwrap();

        let loaded = Settings::load_from(&config_path).unwrap();
        assert_eq!(loaded.indexing.parallelism, 2);
        assert_eq!(loaded.mcp.max_context_size, 50000);
    }

    #[test]
    fn test_partial_config() {
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("settings.toml");

        // Only specify a few settings
        let toml_content = r#"
[indexing]
parallelism = 16

[languages.python]
enabled = true
"#;

        fs::write(&config_path, toml_content).unwrap();

        let settings = Settings::load_from(&config_path).unwrap();

        // Modified values
        assert_eq!(settings.indexing.parallelism, 16);
        assert!(settings.languages["python"].enabled);

        // Default values should still be present
        assert_eq!(settings.version, 1);
        assert_eq!(settings.mcp.max_context_size, 100_000);
        // Default ignore_patterns is empty; the four historically
        // hard-coded patterns are already covered by the default
        // `.codannaignore` shipped by `codanna init`.
        assert!(settings.indexing.ignore_patterns.is_empty());
    }

    #[test]
    #[ignore = "mutates process CWD via set_current_dir; races with subprocess tests under parallel execution; run via cargo test -- --ignored --test-threads=1"]
    fn test_layered_config() {
        let temp_dir = TempDir::new().unwrap();
        let original_dir = std::env::current_dir().unwrap();
        std::env::set_current_dir(&temp_dir).unwrap();

        // Create config directory using the correct test directory name
        let config_dir = temp_dir.path().join(crate::init::local_dir_name());
        fs::create_dir_all(&config_dir).unwrap();

        // Create a config file
        let toml_content = r#"
[indexing]
parallelism = 8
include_tests = true

[mcp]
max_context_size = 50000

[logging]
default = "info"
"#;
        fs::write(config_dir.join("settings.toml"), toml_content).unwrap();

        // Set environment variables that should override config file
        unsafe {
            std::env::set_var("CI_INDEXING__PARALLELISM", "16");
            std::env::set_var("CI_LOGGING__DEFAULT", "debug");
        }

        let settings = Settings::load().unwrap();

        // Environment variable should override config file
        assert_eq!(settings.indexing.parallelism, 16);
        // Config file value should be used when no env var
        assert_eq!(settings.mcp.max_context_size, 50000);
        // Env var overrides logging default
        assert_eq!(settings.logging.default, "debug");
        // Default ignore_patterns is empty (see test_partial_config)
        assert!(settings.indexing.ignore_patterns.is_empty());

        // Clean up
        unsafe {
            std::env::remove_var("CI_INDEXING__PARALLELISM");
            std::env::remove_var("CI_LOGGING__DEFAULT");
        }
        std::env::set_current_dir(original_dir).unwrap();
    }

    #[test]
    fn test_caller_classification_config_defaults() {
        println!("\n=== TEST: CallerClassificationConfig Defaults ===");

        let config = CallerClassificationConfig::default();
        assert_eq!(
            config.test_path_patterns,
            vec![
                "tests/".to_string(),
                "/test/".to_string(),
                "*_test.*".to_string(),
                "test_*.py".to_string(),
                "*.spec.*".to_string(),
                "__tests__/".to_string(),
            ]
        );

        println!(
            "  ✓ Default test_path_patterns: {:?}",
            config.test_path_patterns
        );
        println!("=== TEST PASSED ===");
    }

    #[test]
    fn test_caller_classification_config_from_toml() {
        println!("\n=== TEST: CallerClassificationConfig from TOML ===");

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("settings.toml");

        // Write a custom [caller_classification] table
        let config_content = r#"
[caller_classification]
test_path_patterns = ["spec/", "*_spec.rb"]
"#;
        fs::write(&config_path, config_content).unwrap();

        // Load config using Figment directly
        let settings: Settings = Figment::new()
            .merge(Serialized::defaults(Settings::default()))
            .merge(Toml::file(config_path))
            .extract()
            .unwrap();

        assert_eq!(
            settings.caller_classification.test_path_patterns,
            vec!["spec/".to_string(), "*_spec.rb".to_string()]
        );

        // Round-trip: serialize back to TOML and deserialize again
        let toml_str = toml::to_string(&settings).unwrap();
        let round_tripped: Settings = toml::from_str(&toml_str).unwrap();
        assert_eq!(
            round_tripped.caller_classification.test_path_patterns,
            settings.caller_classification.test_path_patterns
        );

        println!(
            "  ✓ Loaded and round-tripped custom patterns: {:?}",
            settings.caller_classification.test_path_patterns
        );
        println!("=== TEST PASSED ===");
    }

    #[test]
    fn test_file_watch_config_defaults() {
        println!("\n=== TEST: FileWatchConfig Defaults ===");

        let config = FileWatchConfig::default();
        assert!(config.enabled); // Now defaults to true
        assert_eq!(config.debounce_ms, 500);
        assert!(config.refresh_on_overflow);
        assert!(!config.startup_catch_up);
        assert_eq!(config.churn_threshold, 0);

        println!(
            "  ✓ Default config: enabled={}, debounce_ms={}, refresh_on_overflow={}, churn_threshold={}",
            config.enabled, config.debounce_ms, config.refresh_on_overflow, config.churn_threshold
        );
        println!("=== TEST PASSED ===");
    }

    #[test]
    fn test_file_watch_config_from_toml() {
        println!("\n=== TEST: FileWatchConfig from TOML ===");

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("settings.toml");

        // Write test config
        let config_content = r#"
[file_watch]
enabled = true
debounce_ms = 1000
refresh_on_overflow = false
startup_catch_up = true
"#;
        fs::write(&config_path, config_content).unwrap();
        println!("  Created test config: {}", config_path.display());

        // Load config using Figment directly
        let settings: Settings = Figment::new()
            .merge(Serialized::defaults(Settings::default()))
            .merge(Toml::file(config_path))
            .extract()
            .unwrap();

        assert!(settings.file_watch.enabled);
        assert_eq!(settings.file_watch.debounce_ms, 1000);
        assert!(!settings.file_watch.refresh_on_overflow);
        assert!(settings.file_watch.startup_catch_up);

        println!(
            "  ✓ Loaded config: enabled={}, debounce_ms={}, refresh_on_overflow={}, startup_catch_up={}",
            settings.file_watch.enabled,
            settings.file_watch.debounce_ms,
            settings.file_watch.refresh_on_overflow,
            settings.file_watch.startup_catch_up
        );
        println!("=== TEST PASSED ===");
    }

    #[test]
    fn file_watch_startup_catch_up_defaults_false_when_key_absent() {
        println!(
            "\n=== TEST: FileWatchConfig startup_catch_up defaults to false when key absent ==="
        );

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("settings.toml");

        // Deliberately omit startup_catch_up to verify backward-compat default.
        let config_content = r#"
[file_watch]
enabled = true
debounce_ms = 1000
refresh_on_overflow = true
"#;
        fs::write(&config_path, config_content).unwrap();
        println!("  Created test config: {}", config_path.display());

        let settings: Settings = Figment::new()
            .merge(Serialized::defaults(Settings::default()))
            .merge(Toml::file(config_path))
            .extract()
            .unwrap();

        assert!(!settings.file_watch.startup_catch_up);
        assert!(settings.file_watch.refresh_on_overflow);

        println!(
            "  ✓ startup_catch_up={} (absent key deserializes to false), refresh_on_overflow={}",
            settings.file_watch.startup_catch_up, settings.file_watch.refresh_on_overflow
        );
        println!("=== TEST PASSED ===");
    }

    #[test]
    fn test_file_watch_partial_config() {
        println!("\n=== TEST: FileWatchConfig Partial Configuration ===");

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("settings.toml");

        // Only specify enabled, debounce_ms should use default
        let config_content = r#"
[file_watch]
enabled = true
"#;
        fs::write(&config_path, config_content).unwrap();

        // Load config using Figment directly
        let settings: Settings = Figment::new()
            .merge(Serialized::defaults(Settings::default()))
            .merge(Toml::file(config_path))
            .extract()
            .unwrap();

        assert!(settings.file_watch.enabled);
        assert_eq!(settings.file_watch.debounce_ms, 500); // default value

        println!(
            "  ✓ Partial config works: enabled={}, debounce_ms={} (default)",
            settings.file_watch.enabled, settings.file_watch.debounce_ms
        );
        println!("=== TEST PASSED ===");
    }

    #[test]
    fn test_add_indexed_path() {
        let temp_dir = TempDir::new().unwrap();
        let test_folder = temp_dir.path().join("test_folder");
        fs::create_dir(&test_folder).unwrap();

        let mut settings = Settings::default();

        // Add a path
        assert!(settings.add_indexed_path(test_folder.clone()).is_ok());
        assert_eq!(settings.indexing.indexed_paths.len(), 1);

        // Try to add the same path again - should fail
        let result = settings.add_indexed_path(test_folder.clone());
        assert!(result.is_err());
        assert_eq!(settings.indexing.indexed_paths.len(), 1);
    }

    #[test]
    fn test_remove_indexed_path() {
        let temp_dir = TempDir::new().unwrap();
        let test_folder = temp_dir.path().join("test_folder");
        fs::create_dir(&test_folder).unwrap();

        let mut settings = Settings::default();

        // Add a path
        settings.add_indexed_path(test_folder.clone()).unwrap();
        assert_eq!(settings.indexing.indexed_paths.len(), 1);

        // Remove the path
        assert!(settings.remove_indexed_path(&test_folder).is_ok());
        assert_eq!(settings.indexing.indexed_paths.len(), 0);

        // Try to remove it again - should fail
        let result = settings.remove_indexed_path(&test_folder);
        assert!(result.is_err());
    }

    #[test]
    fn test_multiple_indexed_paths() {
        let temp_dir = TempDir::new().unwrap();
        let folder1 = temp_dir.path().join("folder1");
        let folder2 = temp_dir.path().join("folder2");
        let folder3 = temp_dir.path().join("folder3");

        fs::create_dir(&folder1).unwrap();
        fs::create_dir(&folder2).unwrap();
        fs::create_dir(&folder3).unwrap();

        let mut settings = Settings::default();

        // Add multiple paths
        settings.add_indexed_path(folder1.clone()).unwrap();
        settings.add_indexed_path(folder2.clone()).unwrap();
        settings.add_indexed_path(folder3.clone()).unwrap();

        assert_eq!(settings.indexing.indexed_paths.len(), 3);

        // Remove one path
        settings.remove_indexed_path(&folder2).unwrap();
        assert_eq!(settings.indexing.indexed_paths.len(), 2);

        // Verify the right paths remain
        let canonical_folder1 = folder1.canonicalize().unwrap();
        let canonical_folder3 = folder3.canonicalize().unwrap();

        let remaining_paths: Vec<_> = settings
            .indexing
            .indexed_paths
            .iter()
            .filter_map(|p| p.canonicalize().ok())
            .collect();

        assert!(remaining_paths.contains(&canonical_folder1));
        assert!(remaining_paths.contains(&canonical_folder3));
    }

    #[test]
    fn test_add_indexed_path_skips_child_when_parent_exists() {
        let temp_dir = TempDir::new().unwrap();
        let parent = temp_dir.path().join("parent");
        let child = parent.join("child");

        fs::create_dir_all(&child).unwrap();

        let mut settings = Settings::default();
        settings.add_indexed_path(parent.clone()).unwrap();
        assert_eq!(settings.indexing.indexed_paths.len(), 1);

        let result = settings.add_indexed_path(child.clone());
        assert!(result.is_err());
        assert_eq!(settings.indexing.indexed_paths.len(), 1);

        let error_message = result.unwrap_err();
        assert!(
            error_message.contains("already indexed"),
            "expected duplicate error, got: {error_message}"
        );
    }

    #[test]
    fn test_add_indexed_path_replaces_children_when_adding_parent() {
        let temp_dir = TempDir::new().unwrap();
        let parent = temp_dir.path().join("parent");
        let child = parent.join("child");

        fs::create_dir_all(&child).unwrap();

        let mut settings = Settings::default();
        settings.add_indexed_path(child.clone()).unwrap();
        assert_eq!(settings.indexing.indexed_paths.len(), 1);

        settings.add_indexed_path(parent.clone()).unwrap();
        assert_eq!(settings.indexing.indexed_paths.len(), 1);

        let stored = settings
            .indexing
            .indexed_paths
            .first()
            .expect("expected parent path");
        assert_eq!(stored, &parent.canonicalize().unwrap());
    }

    #[test]
    fn test_get_indexed_paths_with_default() {
        let settings = Settings::default();

        // Should return empty vector when no paths configured (backward compatible)
        let paths = settings.get_indexed_paths();
        assert_eq!(paths.len(), 0);
    }

    #[test]
    fn test_get_indexed_paths_with_configured_paths() {
        let temp_dir = TempDir::new().unwrap();
        let test_folder = temp_dir.path().join("test_folder");
        fs::create_dir(&test_folder).unwrap();

        let mut settings = Settings::default();
        settings.add_indexed_path(test_folder.clone()).unwrap();

        // Should return the configured paths
        let paths = settings.get_indexed_paths();
        assert_eq!(paths.len(), 1);

        let canonical_test = test_folder.canonicalize().unwrap();
        let canonical_returned = paths[0].canonicalize().unwrap();
        assert_eq!(canonical_returned, canonical_test);
    }

    #[test]
    fn test_indexed_paths_from_toml() {
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("settings.toml");
        let test_folder1 = temp_dir.path().join("src");
        let test_folder2 = temp_dir.path().join("lib");

        fs::create_dir(&test_folder1).unwrap();
        fs::create_dir(&test_folder2).unwrap();

        // Convert paths to strings with forward slashes for TOML compatibility
        let path1_str = test_folder1.display().to_string().replace('\\', "/");
        let path2_str = test_folder2.display().to_string().replace('\\', "/");

        let toml_content = format!(
            r#"
version = 1

[indexing]
indexed_paths = ["{path1_str}", "{path2_str}"]
"#
        );

        fs::write(&config_path, toml_content).unwrap();

        let settings = Settings::load_from(&config_path).unwrap();
        assert_eq!(settings.indexing.indexed_paths.len(), 2);
        assert_eq!(settings.indexing.indexed_paths[0], test_folder1);
        assert_eq!(settings.indexing.indexed_paths[1], test_folder2);
    }

    #[test]
    fn test_save_indexed_paths_to_toml() {
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("settings.toml");
        let test_folder = temp_dir.path().join("test_folder");

        fs::create_dir(&test_folder).unwrap();

        let mut settings = Settings::default();
        settings.add_indexed_path(test_folder.clone()).unwrap();

        // Save to file
        settings.save(&config_path).unwrap();

        // Load from file and verify
        let loaded_settings = Settings::load_from(&config_path).unwrap();
        assert_eq!(loaded_settings.indexing.indexed_paths.len(), 1);

        let canonical_test = test_folder.canonicalize().unwrap();
        let canonical_loaded = loaded_settings.indexing.indexed_paths[0]
            .canonicalize()
            .unwrap();
        assert_eq!(canonical_loaded, canonical_test);
    }

    #[test]
    fn test_documents_config_loading() {
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("settings.toml");

        let toml_content = r#"
[documents]
enabled = true

[documents.defaults]
min_chunk_chars = 300
max_chunk_chars = 2000
overlap_chars = 150

[documents.collections.project-docs]
paths = ["docs/", "README.md"]
patterns = ["**/*.md"]

[documents.collections.external-books]
paths = ["/path/to/books"]
max_chunk_chars = 2500
"#;

        fs::write(&config_path, toml_content).unwrap();

        let settings = Settings::load_from(&config_path).unwrap();

        // Check enabled
        assert!(settings.documents.enabled);

        // Check defaults
        assert_eq!(settings.documents.defaults.min_chunk_chars, 300);
        assert_eq!(settings.documents.defaults.max_chunk_chars, 2000);
        assert_eq!(settings.documents.defaults.overlap_chars, 150);

        // Check collections
        assert_eq!(settings.documents.collections.len(), 2);

        let project_docs = settings.documents.collections.get("project-docs").unwrap();
        assert_eq!(project_docs.paths.len(), 2);
        assert_eq!(project_docs.patterns, vec!["**/*.md"]);

        let external = settings
            .documents
            .collections
            .get("external-books")
            .unwrap();
        assert_eq!(external.max_chunk_chars, Some(2500));
    }

    #[test]
    fn test_documents_config_defaults() {
        // When no [documents] section exists, defaults should apply
        let settings = Settings::default();

        assert!(!settings.documents.enabled);
        assert_eq!(settings.documents.defaults.min_chunk_chars, 200);
        assert_eq!(settings.documents.defaults.max_chunk_chars, 1500);
        assert_eq!(settings.documents.defaults.overlap_chars, 100);
        assert!(settings.documents.collections.is_empty());
    }

    /// A temporary tree whose root is a repository, so no walk escapes it
    /// into whatever the system's temporary directory sits under.
    fn bounded_tree() -> TempDir {
        let temp = TempDir::new().unwrap();
        fs::create_dir(temp.path().join(".git")).unwrap();
        temp
    }

    fn make_local_dir(dir: &Path) {
        fs::create_dir_all(dir.join(crate::init::local_dir_name())).unwrap();
    }

    fn make_configured(dir: &Path) {
        make_local_dir(dir);
        fs::write(
            dir.join(crate::init::local_dir_name())
                .join("settings.toml"),
            "",
        )
        .unwrap();
    }

    fn make_repo(dir: &Path) {
        fs::create_dir_all(dir.join(".git")).unwrap();
    }

    fn make_linked_checkout(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(".git"), "gitdir: ../.git/worktrees/checkout\n").unwrap();
    }

    #[test]
    fn test_workspace_dir_stops_at_separate_git_dir() {
        let temp = bounded_tree();
        let parent = temp.path().join("parent");
        let repo = parent.join("repo");
        make_configured(&parent);
        fs::create_dir_all(&repo).unwrap();

        for content in ["gitdir: ../../store/repo.git\n", "not a gitdir file\n"] {
            fs::write(repo.join(".git"), content).unwrap();
            assert_eq!(find_workspace_dir(&repo, None), None, "{content:?}");
        }

        fs::write(repo.join(".git"), "gitdir: ../.git/modules/repo\n").unwrap();
        assert_eq!(find_workspace_dir(&repo, None), Some(parent));
    }

    #[test]
    fn test_workspace_dir_git_file_targets() {
        let temp = bounded_tree();
        let parent = temp.path().join("parent");
        let repo = parent.join("repo");
        make_configured(&parent);
        fs::create_dir_all(&repo).unwrap();
        let found = |target: &str| {
            fs::write(repo.join(".git"), format!("gitdir: {target}\n")).unwrap();
            find_workspace_dir(&repo, None).is_some()
        };

        // Ordinary directories that merely carry those names.
        assert!(!found("/srv/modules/repo.git"));
        assert!(!found("/srv/modules/store/repo"));
        assert!(!found("/srv/worktrees/store/repo.git"));

        assert!(found("/work/app/.git/worktrees/repo"));
        assert!(found("../.git/modules/libs/repo"));
        assert!(found("/work/app.git/modules/repo"));
        assert!(found("../.git/worktrees/wt/modules/repo"));
    }

    #[cfg(unix)]
    #[test]
    fn test_workspace_dir_stops_at_dangling_git_symlink() {
        let temp = bounded_tree();
        let parent = temp.path().join("parent");
        let repo = parent.join("repo");
        make_configured(&parent);
        fs::create_dir_all(&repo).unwrap();
        std::os::unix::fs::symlink(temp.path().join("gone"), repo.join(".git")).unwrap();

        assert_eq!(find_workspace_dir(&repo, None), None);
    }

    #[test]
    fn test_workspace_dir_stops_at_global_only_home() {
        let temp = bounded_tree();
        let above = temp.path().join("above");
        let home = above.join("home");
        let child = home.join("child");
        make_configured(&above);
        make_local_dir(&home);
        fs::create_dir_all(&child).unwrap();

        assert_eq!(find_workspace_dir(&home, Some(&home)), None);
        assert_eq!(find_workspace_dir(&child, Some(&home)), None);
    }

    #[test]
    fn test_workspace_dir_stops_at_standalone_repo() {
        let temp = bounded_tree();
        let parent = temp.path().join("parent");
        let repo = parent.join("repo");
        let sub = repo.join("sub");
        make_configured(&parent);
        make_repo(&repo);
        fs::create_dir_all(&sub).unwrap();

        assert_eq!(find_workspace_dir(&repo, None), None);
        assert_eq!(find_workspace_dir(&sub, None), None);
    }

    #[test]
    fn test_workspace_dir_prefers_repo_own_config() {
        let temp = bounded_tree();
        let parent = temp.path().join("parent");
        let repo = parent.join("repo");
        let sub = repo.join("sub");
        make_configured(&parent);
        make_repo(&repo);
        make_configured(&repo);
        fs::create_dir_all(&sub).unwrap();

        assert_eq!(find_workspace_dir(&repo, None), Some(repo.clone()));
        assert_eq!(find_workspace_dir(&sub, None), Some(repo));
    }

    #[test]
    fn test_workspace_dir_passes_linked_checkout() {
        let temp = bounded_tree();
        let home = temp.path().join("home");
        let parent = temp.path().join("parent");
        let checkout = parent.join("checkout");
        fs::create_dir_all(&home).unwrap();
        // No settings.toml: only HOME's directory needs one.
        make_local_dir(&parent);
        make_linked_checkout(&checkout);

        assert_eq!(find_workspace_dir(&checkout, Some(&home)), Some(parent));
    }

    #[test]
    fn test_workspace_dir_linked_checkout_skips_home() {
        let temp = bounded_tree();
        let home = temp.path().join("home");
        let checkout = home.join("checkout");
        let sub = checkout.join("sub");
        make_configured(&home);
        make_linked_checkout(&checkout);
        fs::create_dir_all(&sub).unwrap();

        assert_eq!(find_workspace_dir(&checkout, Some(&home)), None);
        assert_eq!(find_workspace_dir(&sub, Some(&home)), None);
    }

    #[test]
    fn test_workspace_dir_ignores_home_without_settings() {
        let temp = bounded_tree();
        let home = temp.path().join("home");
        let child = home.join("child");
        make_local_dir(&home);
        fs::create_dir_all(&child).unwrap();

        assert_eq!(find_workspace_dir(&home, Some(&home)), None);
        assert_eq!(find_workspace_dir(&child, Some(&home)), None);
    }

    #[test]
    fn test_workspace_dir_accepts_configured_home() {
        let temp = bounded_tree();
        let home = temp.path().join("home");
        let child = home.join("child");
        make_configured(&home);
        fs::create_dir_all(&child).unwrap();

        assert_eq!(find_workspace_dir(&home, Some(&home)), Some(home.clone()));
        assert_eq!(find_workspace_dir(&child, Some(&home)), Some(home.clone()));

        // HOME's own repository marker is not one passed on the way up.
        make_repo(&home);
        assert_eq!(find_workspace_dir(&home, Some(&home)), Some(home.clone()));
        assert_eq!(find_workspace_dir(&child, Some(&home)), Some(home.clone()));

        fs::remove_dir(home.join(".git")).unwrap();
        make_linked_checkout(&home);
        assert_eq!(find_workspace_dir(&home, Some(&home)), Some(home.clone()));
    }

    #[cfg(unix)]
    #[test]
    fn test_workspace_dir_home_symlink() {
        let temp = bounded_tree();
        let real = temp.path().join("real");
        let link = temp.path().join("link");
        make_local_dir(&real);
        fs::create_dir_all(real.join("child")).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        // HOME without settings.toml is rejected from either spelling.
        assert_eq!(find_workspace_dir(&real.join("child"), Some(&link)), None);
        assert_eq!(find_workspace_dir(&link.join("child"), Some(&real)), None);

        // A match keeps the spelling of the start path.
        make_configured(&real);
        assert_eq!(
            find_workspace_dir(&link.join("child"), Some(&real)),
            Some(link)
        );
    }
}
