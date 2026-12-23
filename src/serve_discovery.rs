//! Per-tree MCP serve discovery record.
//!
//! When an HTTP MCP server starts for a project tree, it writes a small
//! `.codanna/serve.json` record `{pid, port}` so other tools (e.g. the CLI
//! proxy) can discover a running server without guessing ports. The record
//! is written atomically (temp file + rename) and removed on graceful
//! shutdown. On Unix, permissions are tightened to mode 0600 as a
//! best-effort privacy measure before the file is made visible; this
//! tightening does not apply on non-Unix platforms.

use std::fs::OpenOptions;
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::config::Settings;
pub use crate::io::process::pid_is_alive;

/// Scheme of the backing MCP server named by a [`ServeRecord`].
///
/// Defaults to `Http` so that legacy `serve.json` records written before this
/// field existed (no `scheme` key at all) deserialize as `Http` via
/// `#[serde(default)]` on `ServeRecord::scheme`, rather than failing to parse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServeScheme {
    #[default]
    Http,
    Https,
}

impl ServeScheme {
    /// The scheme as used when building a URI (`"http"` / `"https"`).
    pub fn as_str(self) -> &'static str {
        match self {
            ServeScheme::Http => "http",
            ServeScheme::Https => "https",
        }
    }
}

/// Discovery record written to `.codanna/serve.json`.
///
/// `token` binds the record to the specific process launch that wrote it: a
/// fresh random value generated once at server startup (see
/// [`generate_launch_token`]) and echoed back verbatim by that same process's
/// `/health` endpoint. `check_health` compares the two, so a `serve.json`
/// naming a port that the real server never claimed -- written or raced into
/// place by an unrelated local process -- fails the probe even if that
/// process's cmdline and `/health` status both look plausible. `#[serde(default)]`
/// lets a record written before this field existed still deserialize (as
/// `None`), rather than erroring; `check_health` treats a missing token as an
/// automatic reject, never as "trust it anyway" (see the rejection site).
///
/// `workspace_dev`/`workspace_ino` identify the workspace root's filesystem
/// device and inode at the moment the record was written, so a running
/// server can detect that its workspace root was deleted (or replaced by an
/// unrelated directory reusing the same path) rather than merely renamed --
/// a rename preserves the inode, a delete-and-recreate does not. Populated on
/// Unix only (`std::os::unix::fs::MetadataExt`); always `None` on other
/// platforms, where only the plain path-existence check applies. Deliberately
/// plain `Option<u64>` (not `#[cfg(unix)]`-gated fields) so the on-disk JSON
/// shape and this type's `Deserialize` impl are identical on every platform.
/// `#[serde(default)]` lets a record written before these fields existed
/// still deserialize (as `None`), following the same compat precedent as
/// `scheme`/`token` above.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServeRecord {
    pub pid: u32,
    pub port: u16,
    #[serde(default)]
    pub scheme: ServeScheme,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub workspace_dev: Option<u64>,
    #[serde(default)]
    pub workspace_ino: Option<u64>,
}

/// Generate a fresh, unpredictable per-launch token for [`ServeRecord::token`].
///
/// Deliberately NOT derived from the pid, port, or anything else an observer
/// could predict or reproduce -- the whole point is that a record naming a
/// port this exact process launch did not open cannot also guess the token
/// that launch's `/health` endpoint will echo. Uses the `rand` crate (already
/// a dependency, see `src/init.rs`'s `ProjectId::new`) rather than adding a
/// new one; 16 random bytes (128 bits) hex-encoded, the same width `ProjectId`
/// uses.
pub fn generate_launch_token() -> String {
    use rand::RngExt;

    let mut rng = rand::rng();
    let random_bytes: [u8; 16] = rng.random();
    hex::encode(random_bytes)
}

/// Errors from reading/writing the serve discovery record.
#[derive(Error, Debug)]
pub enum DiscoveryError {
    #[error("failed to create directory '{path}': {source}")]
    CreateDir { path: PathBuf, source: io::Error },

    #[error("failed to write serve record '{path}': {source}")]
    Write { path: PathBuf, source: io::Error },

    #[error("failed to set permissions on '{path}': {source}")]
    Permissions { path: PathBuf, source: io::Error },

    #[error("failed to rename '{from}' to '{to}': {source}")]
    Rename {
        from: PathBuf,
        to: PathBuf,
        source: io::Error,
    },

    #[error("failed to serialize serve record: {0}")]
    Serialize(#[from] serde_json::Error),

    #[error(
        "failed to acquire spawn lock '{path}': {source}; if this persists, inspect '{path}' for a stale lock left by a crashed process"
    )]
    LockIo { path: PathBuf, source: io::Error },

    #[error(
        "failed to determine current executable path to spawn the backing 'codanna serve' process: {source}"
    )]
    CurrentExe { source: io::Error },

    #[error(
        "failed to spawn backing 'codanna serve' process: {source}; verify the codanna binary is on PATH and '{workspace_root}' is writable"
    )]
    Spawn {
        workspace_root: PathBuf,
        source: io::Error,
    },

    #[error(
        "backing 'codanna serve --http' did not become healthy within {timeout_ms}ms; inspect the spawn lock at '{lock_path}' and the discovery record at '{record_path}' for a stuck or crashed process"
    )]
    SpawnTimeout {
        timeout_ms: u64,
        lock_path: PathBuf,
        record_path: PathBuf,
    },

    #[error(
        "no codanna configuration found for '{workspace_root}' (expected '{config_path}'); refusing to spawn a backing server for an unconfigured tree -- run 'codanna init' in the intended project root first"
    )]
    NoConfiguration {
        workspace_root: PathBuf,
        config_path: PathBuf,
    },

    #[error(
        "no backing 'codanna serve --http' is running for '{workspace_root}' and auto-spawn is disabled ([server] auto_spawn = false in '{config_path}'); start one manually with 'codanna serve --http --watch', or set auto_spawn = true to let the proxy spawn it"
    )]
    AutoSpawnDisabled {
        workspace_root: PathBuf,
        config_path: PathBuf,
    },

    #[error(
        "spawned backing 'codanna serve --http' process exited (exit code: {code:?}) before becoming healthy; stderr tail:\n{stderr}"
    )]
    SpawnedProcessExited { code: Option<i32>, stderr: String },
}

pub type DiscoveryResult<T> = Result<T, DiscoveryError>;

/// Captured tail of a spawned backing server's stderr plus its exit status,
/// populated by `spawn_detached`'s reaper thread once the child process
/// exits. Lets a caller that only observes "the pid stopped being alive"
/// (e.g. a `discover_or_spawn` wait loop) also surface *why* -- the last
/// bytes the child wrote to stderr before dying -- instead of a bare
/// timeout with no diagnostic content.
#[derive(Debug, Clone)]
pub struct CapturedExit {
    /// The child's exit code, or `None` if it was killed by a signal rather
    /// than exiting normally (see `std::process::ExitStatus::code`).
    pub code: Option<i32>,
    /// A bounded tail of the child's stderr, read after `wait()` returns.
    pub stderr: String,
}

/// Shared slot `spawn_detached`'s reaper thread populates with a
/// [`CapturedExit`] once the spawned child exits. `None` until then (or
/// forever, for a server that never exits during this process's lifetime).
pub type SpawnExitSlot = Arc<Mutex<Option<CapturedExit>>>;

/// Resolve the workspace root to key discovery off of: prefer the already
/// -resolved `Settings::workspace_root`, falling back to the repository-bounded
/// walk up from the current directory for a `.codanna` directory.
///
/// The `.or_else(Settings::workspace_root)` fallback is load-bearing, not
/// defensive: `Settings::load_from` (the `--config` code path) does not
/// populate `workspace_root`, unlike `Settings::load`. A helper that reads
/// only `config.workspace_root` would introduce a divergence in exactly the
/// `--config` case, so both fields must be considered here.
pub(crate) fn resolve_workspace_root(config: &Settings) -> Option<PathBuf> {
    config
        .workspace_root
        .clone()
        .or_else(Settings::workspace_root)
}

/// Derive the `.codanna` discovery-record directory for `workspace_root`.
///
/// This is deliberately NOT `index_path.parent()`: `index_path` may be
/// absolute or resolved relative to a `--config` file's parent
/// (`init::resolve_index_path`), so its parent only coincides with
/// `.codanna` in the default, unconfigured case. Deriving from
/// `workspace_root` instead keeps `serve --http` and `discover_or_spawn`
/// agreeing on the same directory regardless of how `index_path` was
/// customized.
pub(crate) fn discovery_dir(workspace_root: &Path) -> PathBuf {
    workspace_root.join(crate::init::local_dir_name())
}

fn record_path(codanna_dir: &Path) -> PathBuf {
    codanna_dir.join("serve.json")
}

/// Write `record` to `<codanna_dir>/serve.json` atomically.
///
/// The record is first written to a sibling temp file; on Unix its
/// permissions are tightened to mode 0600 as a best-effort privacy measure
/// (not applied on non-Unix platforms), then it is renamed into place. This
/// mirrors the `PidLockGuard` acquire discipline: a partial write (e.g. a
/// crash mid-write) can never be observed as a corrupt `serve.json` because
/// the rename is the only operation that makes the file visible under its
/// final name.
pub fn write_record(codanna_dir: &Path, record: &ServeRecord) -> DiscoveryResult<()> {
    std::fs::create_dir_all(codanna_dir).map_err(|source| DiscoveryError::CreateDir {
        path: codanna_dir.to_path_buf(),
        source,
    })?;

    let final_path = record_path(codanna_dir);
    let tmp_path = codanna_dir.join(format!("serve.json.tmp.{}", std::process::id()));

    let json = serde_json::to_string(record)?;

    std::fs::write(&tmp_path, json.as_bytes()).map_err(|source| DiscoveryError::Write {
        path: tmp_path.clone(),
        source,
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600)).map_err(
            |source| DiscoveryError::Permissions {
                path: tmp_path.clone(),
                source,
            },
        )?;
    }

    std::fs::rename(&tmp_path, &final_path).map_err(|source| DiscoveryError::Rename {
        from: tmp_path.clone(),
        to: final_path.clone(),
        source,
    })?;

    Ok(())
}

/// Read the serve discovery record from `<codanna_dir>/serve.json`.
///
/// Returns `None` if the file is absent, unreadable, or fails to parse
/// (e.g. left over/corrupt from a previous crashed server) rather than
/// erroring, since discovery is best-effort.
pub fn read_record(codanna_dir: &Path) -> Option<ServeRecord> {
    let contents = std::fs::read_to_string(record_path(codanna_dir)).ok()?;
    serde_json::from_str(&contents).ok()
}

/// Remove the serve discovery record, if present. Best-effort: errors are
/// swallowed since this is used on shutdown paths where there is nothing
/// meaningful to do about a failed removal.
pub fn remove_record(codanna_dir: &Path) {
    let _ = std::fs::remove_file(record_path(codanna_dir));
}

/// Decision produced by inspecting the current discovery record: whether an
/// existing server can be reused as-is, or a new one must be spawned because
/// no record exists or the recorded PID is dead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Decision {
    Discover,
    Spawn,
}

/// Decide whether `record` describes a live, reusable server.
///
/// A `None` record (no `serve.json` yet) or a record whose PID is no longer
/// alive (crashed/killed server, stale leftover) both resolve to `Spawn`.
fn decide(record: Option<&ServeRecord>) -> Decision {
    match record {
        Some(r) if pid_is_alive(r.pid) && pid_looks_like_codanna_serve(r) => Decision::Discover,
        _ => Decision::Spawn,
    }
}

/// For both `Http` and `Https` records, verify the recorded PID's command
/// line looks like a codanna serve process before trusting it. A bare
/// PID-alive check has no binding between a `serve.json` record and the
/// process that actually wrote it -- a stale record naming a PID number that
/// the OS has since reused for an unrelated process would otherwise be
/// blindly trusted. This liveness/zombie guard is independent of the
/// pinned-certificate identity check used later in `check_health`/
/// `discover_live` for `Https` records (which skips the HTTP health probe
/// because the cert already establishes trust) -- that is a separate concern
/// from whether the recorded PID is still the process that wrote the record.
///
/// Deliberately does NOT require a literal `--http` token: `codanna serve`
/// can enter HTTP mode via `server.mode = "http"` in `settings.toml` with no
/// CLI flag at all (`resolve_server_mode` in `cli::commands::serve`), so a
/// legitimately-running HTTP server's cmdline may never contain `--http`.
/// The record's own `scheme` field already carries which mode was recorded;
/// this check only needs to confirm the PID is *some* codanna serve process.
fn pid_looks_like_codanna_serve(record: &ServeRecord) -> bool {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, UpdateKind};
    // An unreadable process table cannot disprove identity; the health probe
    // that follows a `Discover` decision still rejects a dead endpoint.
    let Some(mut sys) = crate::io::process::open_process_table() else {
        return true;
    };
    let pid = Pid::from_u32(record.pid);
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always),
    );
    let Some(process) = sys.process(pid) else {
        return false;
    };

    let cmdline = process
        .cmd()
        .iter()
        .map(|s| s.to_string_lossy().to_lowercase())
        .collect::<Vec<_>>()
        .join(" ");
    cmdline.contains("codanna") && cmdline.contains("serve")
}

/// PID lockfile guard shared by the stdio serve lock (`.codanna/index/serve.lock`,
/// used by `codanna serve`) and the spawn single-flight lock
/// (`.codanna/http.lock`, used by [`discover_or_spawn`]). These are two
/// distinct locks guarding two distinct races (one tantivy writer per index
/// vs. one spawn attempt per workspace); they must never share a filename or
/// a stdio serve and a proxy spawn could contend on the same lock.
///
/// `create_new`-first acquire: the lockfile is only ever removed after
/// `create_new` has failed with `AlreadyExists` AND the recorded PID is
/// verified dead. An unconditional pre-remove would delete a racing
/// process's live lock and let two callers share one guarded resource.
pub(crate) struct PidLockGuard {
    path: PathBuf,
}

#[derive(Debug)]
pub(crate) enum PidLockError {
    /// Another process currently holds the lock (recorded PID is alive).
    Held {
        pid: u32,
        lock_path: PathBuf,
    },
    Io(io::Error),
}

impl PidLockGuard {
    pub(crate) fn acquire(lock_path: &Path) -> Result<Self, PidLockError> {
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent).map_err(PidLockError::Io)?;
        }

        for _ in 0..3 {
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(lock_path)
            {
                Ok(mut f) => {
                    f.write_all(std::process::id().to_string().as_bytes())
                        .map_err(PidLockError::Io)?;
                    return Ok(Self {
                        path: lock_path.to_path_buf(),
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    match read_lock_pid(lock_path) {
                        Some(pid) if pid_is_alive(pid) => {
                            return Err(PidLockError::Held {
                                pid,
                                lock_path: lock_path.to_path_buf(),
                            });
                        }
                        Some(_) => {
                            // Recorded process is dead: reclaim and retry.
                            let _ = std::fs::remove_file(lock_path);
                        }
                        None => {
                            // No parseable PID. A racing process may have
                            // created the lock but not written its PID yet;
                            // re-read after a grace window before treating
                            // the file as a dead leftover (SIGKILL between
                            // create and write leaves an empty lock that
                            // must self-heal).
                            std::thread::sleep(Duration::from_millis(50));
                            match read_lock_pid(lock_path) {
                                Some(pid) if pid_is_alive(pid) => {
                                    return Err(PidLockError::Held {
                                        pid,
                                        lock_path: lock_path.to_path_buf(),
                                    });
                                }
                                _ => {
                                    let _ = std::fs::remove_file(lock_path);
                                }
                            }
                        }
                    }
                }
                Err(e) => return Err(PidLockError::Io(e)),
            }
        }

        // Retries exhausted: another process keeps winning the create race.
        let pid = read_lock_pid(lock_path).unwrap_or(0);
        Err(PidLockError::Held {
            pid,
            lock_path: lock_path.to_path_buf(),
        })
    }
}

fn read_lock_pid(lock_path: &Path) -> Option<u32> {
    std::fs::read_to_string(lock_path)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
}

impl Drop for PidLockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Best-effort HTTP health probe against `127.0.0.1:{port}/health`, gated on
/// the launch token echoed back in the response body matching
/// `expected_token` (see [`ServeRecord::token`]).
///
/// `expected_token: None` means `record.token` was absent -- either a legacy
/// pre-token record or one written by a process that omitted the field. Both
/// are rejected outright, with no network probe at all: accepting a tokenless
/// record here would defeat the token check entirely, since an attacker
/// wanting to bypass it would simply not write the field. Rejection is safe
/// because [`discover_or_spawn`] falls through to its existing spawn path on
/// an unhealthy record, bringing up a fresh backing server on a new port --
/// self-healing, not a breaking migration for anyone upgrading from a
/// pre-token `serve.json`.
///
/// Scheme-aware: an `Http` record is probed with a raw `TcpStream`, reading
/// the full response (status line, headers, and body) so the echoed token in
/// the body can be compared, not just the status line; an `Https` record is
/// probed through [`crate::serve_tls::pinned_client`], the SAME cert-pinning
/// client used by `mcp::proxy` -- this is deliberately not a second,
/// hand-rolled TLS path. Any connect/read/TLS failure, non-2xx status
/// (including the client being unavailable, e.g. `HttpsSupportNotCompiled`),
/// or a body that does not match `expected_token` is treated as "not yet
/// healthy" rather than an error, since this is called in a poll loop where
/// transient failures during server startup are expected.
async fn check_health(port: u16, scheme: ServeScheme, expected_token: Option<&str>) -> bool {
    let Some(expected_token) = expected_token else {
        // See the rejection-rationale doc comment above: a missing token is
        // rejected unconditionally, never treated as "trust it anyway".
        return false;
    };

    match scheme {
        ServeScheme::Http => {
            let addr = format!("127.0.0.1:{port}");
            let budget = Duration::from_millis(500);

            let Ok(Ok(mut stream)) =
                tokio::time::timeout(budget, tokio::net::TcpStream::connect(&addr)).await
            else {
                return false;
            };

            let request =
                format!("GET /health HTTP/1.0\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
            if tokio::time::timeout(budget, stream.write_all(request.as_bytes()))
                .await
                .is_err()
            {
                return false;
            }

            // Read the full response -- status line, headers, and the body
            // carrying the echoed token -- until the connection closes or the
            // timeout budget expires. The response is small (a status line, a
            // couple of headers, and a short hex token), so a bounded read
            // (4 KiB) comfortably covers it without risking an unbounded read
            // against a misbehaving peer.
            let mut buf = Vec::with_capacity(256);
            let read_response = async {
                let mut chunk = [0u8; 256];
                loop {
                    match stream.read(&mut chunk).await {
                        Ok(0) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            if buf.len() >= 4096 {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            };
            let _ = tokio::time::timeout(budget, read_response).await;

            let response = String::from_utf8_lossy(&buf);
            let status_ok =
                response.starts_with("HTTP/1.0 200") || response.starts_with("HTTP/1.1 200");
            if !status_ok {
                return false;
            }

            match response.split_once("\r\n\r\n") {
                Some((_, body)) => body.trim() == expected_token,
                None => false,
            }
        }
        ServeScheme::Https => {
            let Ok(client) = crate::serve_tls::pinned_client() else {
                return false;
            };
            let url = format!("https://127.0.0.1:{port}/health");
            match client.get(url).send().await {
                Ok(response) if response.status().is_success() => match response.text().await {
                    Ok(body) => body.trim() == expected_token,
                    Err(_) => false,
                },
                _ => false,
            }
        }
    }
}

/// Read the current discovery record and return it only if it names a
/// process this call can actually trust: a live, cmdline-plausible PID
/// (`decide`) AND -- for `Http`-scheme records only -- a `/health` probe that
/// echoes back the record's own launch token (`check_health`). `decide`
/// alone is not sufficient for `Http`: see [`check_health`]'s doc comment for
/// what a bare PID-and-cmdline check leaves open there -- a same-user process
/// racing a plausible-looking record into place with the right argv but no
/// way to reproduce the real server's per-launch token.
///
/// `Https`-scheme records deliberately skip the token probe and are trusted
/// on `decide` alone, exactly as before this identity gate existed. Their
/// identity is established out-of-band by the pinned certificate at the real
/// connection site (`mcp::proxy::Dialer::connect`'s `Https` arm via
/// `serve_tls::pinned_client`), matching the design already documented on
/// `pid_looks_like_codanna_serve`. Running the token probe here too would be
/// redundant at best -- and actively harmful at worst: `check_health`
/// treats a failed probe as "not live", so a record whose backing server
/// simply rotated its cert (a legitimate, non-malicious case the pinned
/// client is designed to fail closed on, not paper over) would fall through
/// to `spawn_detached`, which unconditionally spawns `--http` -- silently
/// downgrading a rejected HTTPS connection into a plaintext one instead of
/// surfacing the cert mismatch as the connection failure it should be.
///
/// Every "is there already a live server?" read in [`discover_or_spawn`]
/// goes through this one function: the initial fast path, and the lock
/// winner's post-acquire re-check. Both are re-entered on every `mcp::proxy`
/// revive (via `Dialer::connect`'s repeated calls to `discover_or_spawn`), so
/// re-verifying an `Http` record's token on every call -- not just once at
/// proxy startup -- is what actually closes the window a dead backing server
/// (or a malicious same-user process) would otherwise reopen on each revive.
///
/// Returns `None` on ANY failure to trust the record (no record, dead PID,
/// implausible cmdline, or -- for `Http` only -- an unreachable `/health` or
/// a token mismatch) so the caller always falls through to the guarded spawn
/// path -- never an error -- matching `check_health`'s
/// reject-tokenless-means-self-heal rationale.
async fn discover_live(codanna_dir: &Path) -> Option<ServeRecord> {
    // `read_record` and `decide` (which calls `pid_is_alive`/
    // `pid_looks_like_codanna_serve`, themselves procfs reads) are blocking
    // filesystem calls; run them via `block_in_place` for the same reason as
    // `wait_until_healthy`'s and `wait_on_spawning_pid`'s equivalent calls --
    // this function is polled in a loop by both, so a long wait must not
    // repeatedly block this tokio worker thread from servicing other tasks.
    let record = tokio::task::block_in_place(|| {
        let record = read_record(codanna_dir)?;
        (decide(Some(&record)) == Decision::Discover).then_some(record)
    })?;
    if record.scheme == ServeScheme::Http
        && !check_health(record.port, record.scheme, record.token.as_deref()).await
    {
        return None;
    }
    Some(record)
}

/// Poll `codanna_dir` for a discovery record whose PID is alive and whose
/// `/health` endpoint responds with the record's own launch token, up to
/// `timeout`. Used by both the lock winner (after spawning) and the lock
/// loser (waiting on the winner). The token check is what distinguishes the
/// server this record actually names from any other process that happens to
/// answer on that port -- see `check_health`.
///
/// `exit_slot` is `Some` only for the lock winner, which owns the `Child`
/// handle whose reaper thread populates it: if the spawned process has
/// already exited by the time a poll iteration runs, this returns
/// `Err(DiscoveryError::SpawnedProcessExited)` immediately instead of
/// continuing to poll until `timeout` -- surfacing the captured exit code and
/// stderr tail rather than a bare, less actionable `SpawnTimeout`. The lock
/// loser passes `None`: it never holds a `Child` handle for someone else's
/// spawn (see `wait_on_spawning_pid`), so it has no exit slot to check and
/// simply falls back to polling until `timeout`.
///
/// Past `timeout`, the wait continues up to `max_wait` for as long as
/// `in_flight()` reports the spawn still alive: a slow cold start is not a
/// failure, and giving up on it frees the workspace for a caller that spawns
/// a duplicate server against the same index.
async fn wait_until_healthy(
    codanna_dir: &Path,
    lock_path: &Path,
    timeout: Duration,
    max_wait: Duration,
    poll_interval: Duration,
    exit_slot: Option<&SpawnExitSlot>,
    in_flight: impl Fn() -> bool,
) -> DiscoveryResult<ServeRecord> {
    let start = Instant::now();
    let soft_deadline = start + timeout;
    let hard_deadline = start + max_wait;
    loop {
        // `read_record`/`pid_is_alive` are blocking filesystem/procfs calls;
        // run them via `block_in_place` so a long wait (up to `max_wait`,
        // e.g. 120s of ~100ms polling) doesn't repeatedly block this tokio
        // worker thread from servicing other tasks.
        let live_record = tokio::task::block_in_place(|| {
            read_record(codanna_dir)
                .filter(|record| pid_is_alive(record.pid) && pid_looks_like_codanna_serve(record))
        });
        if let Some(record) = live_record
            && check_health(record.port, record.scheme, record.token.as_deref()).await
        {
            return Ok(record);
        }

        if let Some(captured) = exit_slot.and_then(|slot| slot.lock().ok()?.clone()) {
            return Err(DiscoveryError::SpawnedProcessExited {
                code: captured.code,
                stderr: captured.stderr,
            });
        }

        let now = Instant::now();
        if now >= hard_deadline || (now >= soft_deadline && !in_flight()) {
            return Err(DiscoveryError::SpawnTimeout {
                timeout_ms: now.duration_since(start).as_millis() as u64,
                lock_path: lock_path.to_path_buf(),
                record_path: record_path(codanna_dir),
            });
        }

        let remaining = hard_deadline.saturating_duration_since(now);
        tokio::time::sleep(poll_interval.min(remaining).max(Duration::from_millis(1))).await;
    }
}

/// Current wall-clock time as unix seconds, for `RegistryEntry::start_time`.
/// Falls back to 0 only if the system clock is set before the epoch, which is
/// not a case worth failing a spawn attempt over. Mirrors
/// `mcp::http_server::unix_now_secs` (kept private to each module rather than
/// shared, since both are trivial one-liners with no other coupling).
fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Wait on `spawning_pid` -- a pid a peer's `discover_or_spawn` call already
/// published to the per-user server registry as `Spawning` -- instead of
/// racing a second `spawn_detached` for the same workspace. See Guard 3 in
/// `discover_or_spawn` for why this check exists.
///
/// Returns:
/// - `Some(Ok(record))` once the workspace's discovery record converges to
///   healthy within `timeout`.
/// - `Some(Err(DiscoveryError::SpawnTimeout))` if `spawning_pid` is still
///   alive after `max_wait`, the hard ceiling on this wait regardless of
///   `timeout`. The loop already returns `None` the moment the pid dies, so
///   waiting past `timeout` only ever happens while the spawn is alive.
/// - `None` if `spawning_pid` died before becoming healthy -- the caller
///   falls through to the normal spawn path in that case, since a dead pid
///   means the previous attempt genuinely failed rather than merely being
///   slow.
async fn wait_on_spawning_pid(
    codanna_dir: &Path,
    lock_path: &Path,
    spawning_pid: u32,
    max_wait: Duration,
    poll_interval: Duration,
) -> Option<DiscoveryResult<ServeRecord>> {
    let start = Instant::now();
    let deadline = start + max_wait;
    loop {
        // See `wait_until_healthy`'s equivalent comment: `pid_is_alive` is a
        // blocking procfs call, run via `block_in_place` for the same reason.
        // An unreadable process table reads as alive, so this fast exit
        // degrades to waiting out `max_wait` (`open_process_table` logs once).
        if !tokio::task::block_in_place(|| pid_is_alive(spawning_pid)) {
            return None;
        }
        if let Some(record) = discover_live(codanna_dir).await {
            return Some(Ok(record));
        }

        if Instant::now() >= deadline {
            return Some(Err(DiscoveryError::SpawnTimeout {
                timeout_ms: start.elapsed().as_millis() as u64,
                lock_path: lock_path.to_path_buf(),
                record_path: record_path(codanna_dir),
            }));
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        tokio::time::sleep(poll_interval.min(remaining).max(Duration::from_millis(1))).await;
    }
}

/// Test-only startup-delay hook, read once per `spawn_detached` call: when
/// set to a positive integer, the spawned child sleeps for this many
/// milliseconds before it starts running the real `codanna serve`
/// invocation, so tests can deterministically simulate a legitimately slow
/// cold start (e.g. a large index load or an embedding-model download)
/// without needing to actually reproduce one. Mirrors the
/// `CODANNA_TEST_IDLE_THRESHOLD_MS` precedent in `mcp::http_server` -- a
/// test-controllable timing hook gated behind an env var, inert in
/// production unless a test sets it. Any unset/unparseable/non-positive
/// value disables the hook, matching that precedent's fallback behavior.
/// Unix-only: see [`build_spawn_command`] for why the hook itself does not
/// apply on other platforms.
#[cfg(unix)]
fn test_spawn_delay_ms() -> Option<u64> {
    std::env::var("CODANNA_TEST_SPAWN_DELAY_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&ms| ms > 0)
}

/// Test-only fast-fail hook, read once per `spawn_detached` call: when set to
/// a valid `i32`, the spawned child never execs the real `codanna serve`
/// invocation at all -- instead it writes [`TEST_SPAWN_FAIL_MARKER`] to
/// stderr and exits immediately with this code, so tests can deterministically
/// exercise `wait_until_healthy`'s early `SpawnedProcessExited` detection (see
/// its doc comment) against a REAL spawned process, rather than only the
/// hermetic unit test that populates the exit slot directly. Mirrors
/// [`test_spawn_delay_ms`]'s env-var-gated, inert-unless-set precedent. Any
/// unset/unparseable value disables the hook. Unix-only: see
/// [`build_spawn_command`] for why the hook itself does not apply on other
/// platforms.
#[cfg(unix)]
fn test_spawn_fail_code() -> Option<i32> {
    std::env::var("CODANNA_TEST_SPAWN_FAIL_CODE")
        .ok()
        .and_then(|v| v.parse::<i32>().ok())
}

/// Fixed stderr marker [`test_spawn_fail_code`]'s wrapper script writes
/// before exiting, so a test asserting on the surfaced
/// `DiscoveryError::SpawnedProcessExited` message can confirm it captured
/// THIS process's stderr (not e.g. an empty tail from a race) in addition to
/// the exit code.
#[cfg(unix)]
const TEST_SPAWN_FAIL_MARKER: &str = "codanna-test-spawn-fail-marker";

/// Quote `path` as a single POSIX shell word, for the `sh -c` wrapper script
/// [`build_spawn_command`] builds under the [`test_spawn_delay_ms`] hook.
/// Escapes embedded single quotes rather than assuming a path never contains
/// one, even though every path this module actually passes here (the
/// current executable, a `--config` file under a temp workspace) is
/// controlled by this codebase's own tests.
#[cfg(unix)]
fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

/// Build the `Command` [`spawn_detached`] actually spawns: ordinarily a
/// direct `<exe> serve --http --watch --bind 127.0.0.1:0 [--config
/// <config_path>]` invocation, or -- ONLY when one of two test-only env hooks
/// is set -- something else entirely. [`test_spawn_fail_code`], checked
/// first, replaces the invocation with `sh -c 'echo <marker> >&2; exit
/// <code>'`: it never execs `codanna` at all, so tests can deterministically
/// drive the "spawned process exits before becoming healthy" path (fast,
/// with a known stderr marker and exit code) instead of racing a real
/// startup failure. Otherwise, when [`test_spawn_delay_ms`] returns `Some`,
/// the plain invocation is wrapped in a `sh -c 'sleep ... && exec ...'`
/// script. `exec` (not `&&`-then-exit) is load-bearing there: it replaces the
/// shell process image in place, so the eventual `codanna serve --http`
/// process keeps the SAME pid the wrapping shell was spawned with -- exactly
/// the pid `spawn_detached`'s caller publishes as `Spawning` and the started
/// server later republishes as `Healthy` under. Both hooks are Unix-only
/// (mirrors this module's other `#[cfg(unix)]`-gated behavior, e.g.
/// `process_group`); on non-Unix platforms both are inert and this always
/// returns the plain invocation, since `cmd.exe` has no equivalent
/// process-image-replacement primitive and wrapping there would spawn the
/// real server under a DIFFERENT pid than the wrapper -- silently breaking
/// this exact invariant instead of merely not testing it.
fn build_spawn_command(exe: &Path, config_path: Option<&Path>) -> Command {
    #[cfg(unix)]
    if let Some(code) = test_spawn_fail_code() {
        let mut shell = Command::new("sh");
        shell
            .arg("-c")
            .arg(format!("echo {TEST_SPAWN_FAIL_MARKER} >&2; exit {code}"));
        return shell;
    }

    #[cfg(unix)]
    if let Some(delay_ms) = test_spawn_delay_ms() {
        let mut invocation = format!(
            "{} serve --http --watch --bind 127.0.0.1:0",
            shell_quote(exe)
        );
        if let Some(config_path) = config_path {
            invocation.push_str(&format!(" --config {}", shell_quote(config_path)));
        }

        let mut shell = Command::new("sh");
        shell.arg("-c").arg(format!(
            "sleep {:.3} && exec {invocation}",
            delay_ms as f64 / 1000.0
        ));
        return shell;
    }

    let mut cmd = Command::new(exe);
    cmd.args(["serve", "--http", "--watch", "--bind", "127.0.0.1:0"]);
    if let Some(config_path) = config_path {
        cmd.arg("--config").arg(config_path);
    }
    cmd
}

/// Spawn a detached `codanna serve --http --watch --bind 127.0.0.1:0` process
/// rooted at `workspace_root`. The child's stdio is severed and it is placed
/// in its own process group (Unix) / detached process group (Windows) so it
/// outlives the spawning process. Readiness is observed exclusively through
/// the discovery record and `/health`, matching the record+lock discipline
/// this module relies on instead of a `ss`/`lsof`/`pgrep` process scan
/// (deliberately dropped: record+lock alone make duplicate servers
/// unarisable). The child handle itself is reaped on a detached background
/// thread (see below) purely to avoid a `<defunct>` zombie once the detached
/// server exits -- the spawning process never blocks on it.
///
/// `config_path`, when set, is forwarded as `--config <path>` so the spawned
/// server loads the same configuration file that started the proxy, rather
/// than falling back to config discovery from `workspace_root`.
///
/// Bound applied to the stderr tail read by the reaper thread below: enough
/// to carry a panic message or a handful of error-log lines without risking
/// an unbounded read against a runaway child that wrote gigabytes of noise.
const SPAWN_STDERR_TAIL_BYTES: u64 = 16 * 1024;

/// Best-effort read of the last [`SPAWN_STDERR_TAIL_BYTES`] of `path`. Never
/// panics: any failure to open, seek, or read the file yields an empty (or
/// partial) string, since a missing diagnostic tail is not worth failing the
/// reaper thread over.
///
/// The read itself is bounded via [`Read::take`] regardless of the seek
/// outcome: if the end-seek fails, or the file is concurrently extended
/// after `metadata().len()` is sampled, an unbounded `read_to_end` would
/// still slurp the whole (possibly much larger) file, defeating
/// [`SPAWN_STDERR_TAIL_BYTES`].
fn read_stderr_tail(path: &Path) -> String {
    let Ok(mut file) = std::fs::File::open(path) else {
        return String::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if len > SPAWN_STDERR_TAIL_BYTES {
        let offset = -(SPAWN_STDERR_TAIL_BYTES as i64);
        let _ = file.seek(std::io::SeekFrom::End(offset));
    }
    let mut buf = Vec::new();
    let _ = file.take(SPAWN_STDERR_TAIL_BYTES).read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

/// Create the uniquely-named temp file the spawned child's stderr is
/// redirected to, opened with `create_new(true)` so a pre-existing path (a
/// regular file or a symlink planted by another user in a world-writable
/// temp dir) is never followed or truncated. Retries once with a fresh
/// random filename on `AlreadyExists` before giving up.
fn create_unique_stderr_file(workspace_root: &Path) -> DiscoveryResult<(PathBuf, std::fs::File)> {
    for _ in 0..2 {
        let stderr_path = std::env::temp_dir().join(format!(
            "codanna-spawn-stderr-{}.log",
            generate_launch_token()
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&stderr_path)
        {
            Ok(file) => return Ok((stderr_path, file)),
            Err(source) if source.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                return Err(DiscoveryError::Spawn {
                    workspace_root: workspace_root.to_path_buf(),
                    source,
                });
            }
        }
    }
    Err(DiscoveryError::Spawn {
        workspace_root: workspace_root.to_path_buf(),
        source: io::Error::new(
            io::ErrorKind::AlreadyExists,
            "failed to create a unique spawn-stderr temp file after retry",
        ),
    })
}

/// Returns the child's pid so the caller can publish it to the per-user
/// server registry (`crate::serve_registry`) as a `Spawning` entry -- the
/// same real pid the spawned server later republishes as `Healthy` once it
/// finishes starting up (see `discover_or_spawn`'s winner branch) -- plus a
/// [`SpawnExitSlot`] the reaper thread below populates with the child's exit
/// code and a stderr tail once it exits, so a caller polling for health can
/// also surface why a spawn attempt died instead of only a bare timeout.
fn spawn_detached(
    workspace_root: &Path,
    config_path: Option<&Path>,
) -> DiscoveryResult<(u32, SpawnExitSlot)> {
    let exe = std::env::current_exe().map_err(|source| DiscoveryError::CurrentExe { source })?;

    // The child's stderr is redirected to a uniquely-named temp file, NOT a
    // pipe: a pipe's read end lives in this (spawning) process, and once
    // this process exits -- which it does, since the whole point of a
    // detached spawn is that the backing server outlives it -- the read end
    // closes and the next write the long-lived child makes to a closed pipe
    // raises SIGPIPE/EPIPE. A plain file has no such reader to lose.
    //
    // Opened with `create_new(true)` rather than `File::create` (which
    // follows symlinks and truncates any pre-existing file at the path): in
    // a world-writable temp directory an attacker could pre-create the path
    // -- as a regular file or a symlink to one of ours -- and have
    // `File::create` clobber it. `create_new` instead fails with
    // `AlreadyExists` if anything is already there; retry once with a fresh
    // random filename (the same 128-bit token source used for the path
    // itself) rather than falling back to the unsafe `File::create`.
    let (stderr_path, stderr_file) = create_unique_stderr_file(workspace_root)?;

    let mut cmd = build_spawn_command(&exe, config_path);
    cmd.current_dir(workspace_root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file));

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Detach into its own process group so it is not killed alongside
        // the spawning process's terminal/session.
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }

    // The detached server is meant to outlive this call, so its exit is not
    // waited on here inline. But the `Child` handle still must be reaped
    // eventually or an exited backing server becomes a `<defunct>` zombie
    // under this (long-lived) spawning process. Reap it on a plain
    // background thread rather than blocking `spawn_detached` itself --
    // this function is sync and has no ambient async runtime to lean on, so
    // `tokio::task::spawn_blocking` would be the wrong tool here.
    //
    // Best-effort throughout: `wait()` failing, the exit-slot lock being
    // poisoned, or the temp file failing to remove are all discarded rather
    // than unwrapped -- there is nothing actionable to do with any of those
    // errors on a detached background thread.
    let child = cmd.spawn().map_err(|source| {
        // No reaper thread starts on this path, so nothing else ever removes
        // the stderr temp file just created above -- clean it up here rather
        // than leaking it.
        let _ = std::fs::remove_file(&stderr_path);
        DiscoveryError::Spawn {
            workspace_root: workspace_root.to_path_buf(),
            source,
        }
    })?;
    let child_pid = child.id();
    let exit_slot: SpawnExitSlot = Arc::new(Mutex::new(None));
    let reaper_slot = exit_slot.clone();
    let reaper_stderr_path = stderr_path.clone();
    std::thread::spawn(move || {
        let mut child = child;
        let status = child.wait();
        let code = status.ok().and_then(|s| s.code());
        let stderr = read_stderr_tail(&reaper_stderr_path);
        if let Ok(mut slot) = reaper_slot.lock() {
            *slot = Some(CapturedExit { code, stderr });
        }
        let _ = std::fs::remove_file(&reaper_stderr_path);
    });

    Ok((child_pid, exit_slot))
}

/// Discover a live HTTP MCP server for `workspace_root`, spawning one if none
/// is running.
///
/// 1. If `<workspace_root>/.codanna/serve.json` names a live PID, return it
///    immediately without spawning anything.
/// 2. Otherwise, race for a single-flight lock at
///    `<workspace_root>/.codanna/http.lock` (create_new-first, dead-PID
///    reclaim -- see `PidLockGuard`). The winner spawns a detached
///    `codanna serve --http --watch --bind 127.0.0.1:0` and polls the
///    discovery record + `/health` until it is healthy or
///    `settings.server.spawn_timeout_ms` elapses. The loser skips spawning
///    and polls the same way, waiting on the winner's record.
///
/// Spawning is guarded. A server is only ever *created* for a tree that holds a
/// real `.codanna/settings.toml` and that has `[server] auto_spawn = true`;
/// otherwise this returns [`DiscoveryError::NoConfiguration`] or
/// [`DiscoveryError::AutoSpawnDisabled`]. Discovering an *already-live* server is
/// not subject to either guard -- they gate creating a server, not using one.
///
/// This function never shells out to `ss`/`lsof`/`pgrep`, and there is no
/// reaper for duplicate processes: the record file plus the O_EXCL lock make
/// duplicate spawns structurally unarisable, so there is nothing to reap.
///
/// Note: exercising the real detached-spawn path end-to-end (spawning an
/// actual `codanna serve` child and observing it become healthy) is a
/// manual/integration validation step, not covered by the unit tests in this
/// module.
pub async fn discover_or_spawn(
    workspace_root: &Path,
    settings: &Settings,
    original_config_path: Option<&Path>,
) -> DiscoveryResult<ServeRecord> {
    let codanna_dir = discovery_dir(workspace_root);
    let lock_path = codanna_dir.join("http.lock");
    let timeout = Duration::from_millis(settings.server.spawn_timeout_ms);
    let max_wait = Duration::from_millis(settings.server.spawn_max_wait_ms);
    let poll_interval = Duration::from_millis(settings.server.health_poll_ms);

    // Fast path: an already-live server, no lock needed.
    //
    // Discovery is deliberately permissive about WHICH server to attach to:
    // if a server is already serving this tree we use it regardless of the
    // creation guards below -- those gate the decision to *create* a server,
    // not the decision to *use* one, and that stays true here.
    //
    // It is NOT permissive about IDENTITY for `Http`-scheme records.
    // `discover_live` requires an `Http` record to pass the token-gated
    // `check_health` probe (see its doc comment), not just `decide`'s
    // live-PID-and-plausible-cmdline check, before this process ever attaches
    // to it. Attaching to a server that proves -- via the probe -- that it is
    // the exact launch which wrote the record is still "using", not
    // "creating"; the probe is an identity check layered on top of the
    // permissive-use policy, not a new creation guard. This runs on every
    // call to `discover_or_spawn`, including every `mcp::proxy` revive via
    // `Dialer::connect`, so an `Http` `serve.json` naming a port this exact
    // launch never claimed is never silently trusted no matter how many
    // times or how long after startup it is re-read. An `Http` record that
    // fails the probe (bad token, tokenless, or simply unreachable) is
    // treated exactly like "no live server" and falls through to the guarded
    // spawn path below -- self-healing rather than an error, matching
    // `check_health`'s reject-tokenless rationale.
    //
    // `Https`-scheme records deliberately skip this probe -- see
    // `discover_live`'s doc comment for why folding them in here would
    // silently downgrade a legitimate cert-mismatch/rotation into a
    // plaintext `--http` respawn instead of the TLS connection failure it
    // should surface as.
    //
    // For `Http` records the probe is a loopback round trip within the same
    // 500ms budget `check_health` already uses, so it adds real (if small)
    // latency to every proxy startup and every revive, not just to the
    // spawn-wait loop it originally guarded -- accepted here as the cost of
    // actually closing the identity gap, not an oversight.
    if let Some(record) = discover_live(&codanna_dir).await {
        return Ok(record);
    }

    // From here on the only way forward is to spawn (or to wait on a peer that
    // is spawning). Both guards below therefore run *before* we take the lock:
    // if this tree must never get a server, there is no point contending for the
    // right to create one.
    //
    // Guard 1: never spawn into an unconfigured tree. `Settings::workspace_root`
    // walks up, within the repository, for a `.codanna` *directory* and (HOME
    // aside) does not require it to hold a `settings.toml`, so a bare or
    // leftover `.codanna/` would otherwise resolve as a workspace root and get
    // a server (and an index) it never asked for. Require a real config before
    // creating anything.
    let config_path = codanna_dir.join("settings.toml");
    if !config_path.is_file() {
        return Err(DiscoveryError::NoConfiguration {
            workspace_root: workspace_root.to_path_buf(),
            config_path,
        });
    }

    // Guard 2: honour `[server] auto_spawn`. No live server was found above, so
    // with auto-spawn off there is nothing to attach to and nothing we may
    // create: fail with an actionable message rather than spawning anyway.
    if !settings.server.auto_spawn {
        return Err(DiscoveryError::AutoSpawnDisabled {
            workspace_root: workspace_root.to_path_buf(),
            config_path,
        });
    }

    // Guard 3: an in-flight spawn attempt for this workspace may already
    // exist even though `http.lock` above is free -- specifically, a PEER's
    // earlier `discover_or_spawn` call that won the lock, called
    // `spawn_detached`, then hit `SpawnTimeout` and returned (dropping its
    // `_guard`, freeing the lock) WITHOUT the spawned child having failed: a
    // cold index build or embedding-model download can legitimately outlive
    // `spawn_timeout_ms`. Racing a second `spawn_detached` here would create
    // the exact duplicate this check exists to prevent, so consult the
    // per-user server registry (`crate::serve_registry`) BEFORE contending
    // for the lock: if it names a still-live `Spawning` entry for this
    // workspace, wait on THAT pid instead. `find_spawning_for` already
    // filters out a dead pid (a genuine startup failure, not merely slow),
    // so `None` here means it is safe to proceed with a normal spawn.
    if let Some(spawning) =
        tokio::task::block_in_place(|| crate::serve_registry::find_spawning_for(workspace_root))
        && let Some(outcome) = wait_on_spawning_pid(
            &codanna_dir,
            &lock_path,
            spawning.pid,
            max_wait,
            poll_interval,
        )
        .await
    {
        return outcome;
    }
    // `spawning.pid` died before becoming healthy while we were about to
    // wait on it -- the previous attempt genuinely failed, not merely
    // slow. Fall through to the normal spawn path below.

    match PidLockGuard::acquire(&lock_path) {
        Ok(_guard) => {
            // WINNER. Re-check: another process may have finished spawning
            // between our fast-path read and winning the lock. Same identity
            // gate as the fast path above (`discover_live`, not bare
            // `decide`) -- see that comment for why.
            if let Some(record) = discover_live(&codanna_dir).await {
                return Ok(record);
            }

            let (child_pid, exit_slot) = spawn_detached(workspace_root, original_config_path)?;

            // Publish this attempt to the per-user server registry under the
            // REAL child pid, before waiting on it, so a peer's later
            // `discover_or_spawn` call (Guard 3 above) can find it via
            // `find_spawning_for` and wait on this same child instead of
            // racing a second `spawn_detached` if OUR wait below times out.
            // The spawned server itself overwrites this exact pid's entry
            // with `status = Healthy` once it finishes starting up
            // (`http_server.rs`'s startup registry write) -- same process,
            // same pid, is what makes that overwrite the promotion signal
            // `find_spawning_for` relies on. Best-effort: a failed write
            // here does not block spawning; the worst case is a peer falling
            // back to the (still safe, just slower) lock-contention path.
            let spawning_entry = crate::serve_registry::RegistryEntry {
                pid: child_pid,
                port: 0,
                scheme: ServeScheme::Http,
                workspace_root: workspace_root.to_path_buf(),
                start_time: unix_now_secs(),
                status: crate::serve_registry::ServerStatus::Spawning,
                role: crate::serve_registry::ServerRole::Server,
                // Transient value: this Spawning entry is overwritten by the
                // child's own Healthy entry (see the comment above) once it
                // finishes starting up, so a version mismatch here is not
                // itself a signal of anything.
                version: env!("CARGO_PKG_VERSION").to_string(),
            };
            if let Err(e) = crate::serve_registry::write_entry(&spawning_entry) {
                tracing::warn!(
                    target: "discovery",
                    "failed to write Spawning registry entry for pid {child_pid}: {e}"
                );
            }

            // The reaper fills `exit_slot` when the child exits, so an empty
            // slot means our spawn is still alive.
            wait_until_healthy(
                &codanna_dir,
                &lock_path,
                timeout,
                max_wait,
                poll_interval,
                Some(&exit_slot),
                || exit_slot.lock().is_ok_and(|slot| slot.is_none()),
            )
            .await
            // `_guard` drops here, releasing the lock once the winner's
            // spawn attempt has succeeded, timed out, or errored. Holding
            // the guard across the `.await` above is fine: it is a file
            // lock, not a mutex guard.
            //
            // On `SpawnTimeout`, `child_pid` is deliberately NOT killed and
            // the `Spawning` registry entry written above is deliberately
            // left in place -- a legitimately slow cold start is not a
            // failure to correct by killing, and removing the entry would
            // reopen the exact duplicate-spawn window Guard 3 above closes
            // for the next caller. A dead-pid `Spawning` entry left behind by
            // a genuine startup failure is simply ignored by
            // `find_spawning_for`'s liveness check and left for `codanna
            // serve --reap` to clean up later -- no TTL/cleanup is needed
            // here.
        }
        Err(PidLockError::Held { lock_path, .. }) => {
            // LOSER. Someone else is spawning (or just finished); wait on
            // their record instead of racing a second spawn.
            // No `Child` handle here; the winner's `Spawning` registry
            // entry is the liveness signal for its spawn.
            wait_until_healthy(
                &codanna_dir,
                &lock_path,
                timeout,
                max_wait,
                poll_interval,
                None,
                // `find_spawning_for` scans every entry in the per-user
                // server registry (blocking `read_dir` + a `read_to_string`
                // per file), not just this workspace's. Run it via
                // `block_in_place` so polling this once per iteration for up
                // to `max_wait` doesn't repeatedly block this tokio worker
                // thread on registry-wide filesystem I/O.
                || {
                    tokio::task::block_in_place(|| {
                        crate::serve_registry::find_spawning_for(workspace_root).is_some()
                    })
                },
            )
            .await
        }
        Err(PidLockError::Io(source)) => Err(DiscoveryError::LockIo {
            path: lock_path,
            source,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use tempfile::TempDir;

    /// Spawns a background thread serving `/health` on an OS-assigned
    /// loopback port, answering every accepted connection with a plaintext
    /// 200 whose body is `token`. Returns the bound port.
    ///
    /// Established by `http_health_probe_rejects_token_mismatch` and reused
    /// here by every `discover_or_spawn` fast-path test that needs a REAL
    /// listener behind the recorded port -- not just a live PID -- now that
    /// the fast path runs the token-gated `check_health` probe. The thread is
    /// deliberately not joined: it keeps accepting connections for the life
    /// of the test process, and the OS reclaims the socket on exit.
    fn spawn_health_listener(token: &str) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = token.to_string();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                let body = token.as_bytes();
                let header = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(body);
            }
        });
        port
    }

    /// Spawns a short-lived process whose cmdline contains "codanna", "serve"
    /// and "--http" tokens, satisfying `pid_looks_like_codanna_serve` without
    /// actually being a real codanna server. Used by tests that assert an
    /// `Http`-scheme record naming a live, matching-cmdline PID is trusted.
    ///
    /// The marker tokens are passed as arguments to the shell's `:` no-op
    /// builtin (never executed as a command) rather than as a literal
    /// `codanna serve --http` invocation, so this cannot accidentally launch
    /// a real `codanna` binary that happens to be on the test runner's PATH.
    /// The trailing `sleep 30 & wait` keeps the shell itself alive (rather
    /// than exec-replacing into `sleep`), so `cmd()` for this PID still
    /// reflects the marker arguments for the life of the process. The caller
    /// is responsible for killing the returned child.
    #[cfg(unix)]
    fn spawn_fake_http_serve_process() -> std::process::Child {
        std::process::Command::new("sh")
            .arg("-c")
            .arg(": codanna serve --http; sleep 30 & wait")
            .spawn()
            .expect("failed to spawn fake codanna serve process for test")
    }

    #[cfg(windows)]
    fn spawn_fake_http_serve_process() -> std::process::Child {
        std::process::Command::new("cmd")
            .args(["/C", "rem codanna serve --http & timeout /T 30"])
            .spawn()
            .expect("failed to spawn fake codanna serve process for test")
    }

    /// Same as [`spawn_fake_http_serve_process`], but with a cmdline
    /// containing only "codanna" and "serve" -- no "--http" token. Models a
    /// `codanna serve` process that entered HTTP mode via
    /// `server.mode = "http"` in `settings.toml` rather than a CLI flag
    /// (`resolve_server_mode` in `cli::commands::serve`, case 4), which never
    /// has "--http" on its cmdline.
    #[cfg(unix)]
    fn spawn_fake_bare_serve_process() -> std::process::Child {
        std::process::Command::new("sh")
            .arg("-c")
            .arg(": codanna serve; sleep 30 & wait")
            .spawn()
            .expect("failed to spawn fake codanna serve process for test")
    }

    #[cfg(windows)]
    fn spawn_fake_bare_serve_process() -> std::process::Child {
        std::process::Command::new("cmd")
            .args(["/C", "rem codanna serve & timeout /T 30"])
            .spawn()
            .expect("failed to spawn fake codanna serve process for test")
    }

    /// Spawns a short-lived, genuinely live process whose cmdline contains
    /// neither "codanna" nor "serve". Used to prove `pid_looks_like_codanna_serve`
    /// rejects a live-but-unrelated PID for `Https` records just as it does
    /// for `Http` -- the cmdline check must not be bypassed for either scheme.
    #[cfg(unix)]
    fn spawn_fake_non_codanna_process() -> std::process::Child {
        std::process::Command::new("sh")
            .arg("-c")
            .arg("sleep 30")
            .spawn()
            .expect("failed to spawn unrelated live process for test")
    }

    #[cfg(windows)]
    fn spawn_fake_non_codanna_process() -> std::process::Child {
        std::process::Command::new("cmd")
            .args(["/C", "timeout /T 30"])
            .spawn()
            .expect("failed to spawn unrelated live process for test")
    }

    /// `pid_looks_like_codanna_serve` must apply the same cmdline scrutiny to
    /// `Https` records as it does to `Http` records: a live PID whose
    /// cmdline does not look like a codanna serve process must not be
    /// trusted just because the record's scheme is `Https`. The
    /// pinned-certificate identity check used later in `check_health` for
    /// `Https` is a separate, unrelated concern from this liveness guard.
    #[test]
    fn https_record_with_live_non_codanna_pid_is_not_trusted() {
        let mut fake_process = spawn_fake_non_codanna_process();
        let record = ServeRecord {
            pid: fake_process.id(),
            port: 8443,
            scheme: ServeScheme::Https,
            token: None,
            workspace_dev: None,
            workspace_ino: None,
        };

        assert!(!pid_looks_like_codanna_serve(&record));

        let _ = fake_process.kill();
        let _ = fake_process.wait();
    }

    /// `pid_looks_like_codanna_serve` must not unconditionally trust `Https`
    /// records: a record naming a dead PID must be rejected the same way an
    /// `Http` record would be.
    #[test]
    fn https_record_with_dead_pid_is_not_trusted() {
        let record = ServeRecord {
            pid: 0,
            port: 8443,
            scheme: ServeScheme::Https,
            token: None,
            workspace_dev: None,
            workspace_ino: None,
        };
        assert!(!pid_is_alive(0), "PID 0 must read as dead for this test");

        assert!(!pid_looks_like_codanna_serve(&record));
    }

    /// Polls `decide(Some(record))` until it reports `Discover`, or a bounded
    /// timeout elapses.
    ///
    /// On a loaded CI runner there is a brief window right after
    /// `Command::spawn()` returns where the child is not yet visible to a
    /// fresh `sysinfo::System` refresh (or its `/proc/<pid>/cmdline` is not
    /// yet readable), so `decide` can transiently report `Spawn` for a
    /// process that is in fact starting up fine. This helper waits for the
    /// process to become observable by the same predicates `decide` uses
    /// before the caller's real assertion runs. It does not itself assert:
    /// if the timeout elapses without success, it simply returns and lets
    /// the caller's `assert_eq!` fail, so a genuine regression is still
    /// caught.
    fn wait_until_decide_ready(record: &ServeRecord) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if decide(Some(record)) == Decision::Discover {
                return;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    #[test]
    fn write_then_read_round_trips() {
        let dir = TempDir::new().unwrap();
        let record = ServeRecord {
            pid: std::process::id(),
            port: 8080,
            scheme: ServeScheme::Http,
            token: None,
            workspace_dev: None,
            workspace_ino: None,
        };

        write_record(dir.path(), &record).expect("write_record should succeed");
        let read_back = read_record(dir.path()).expect("read_record should find the record");

        assert_eq!(read_back.pid, record.pid);
        assert_eq!(read_back.port, record.port);
    }

    #[test]
    #[cfg(unix)]
    fn written_record_has_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let record = ServeRecord {
            pid: std::process::id(),
            port: 9090,
            scheme: ServeScheme::Http,
            token: None,
            workspace_dev: None,
            workspace_ino: None,
        };

        write_record(dir.path(), &record).expect("write_record should succeed");

        let path = dir.path().join("serve.json");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "serve.json must be mode 0600");
    }

    #[test]
    fn read_record_returns_none_when_file_is_absent() {
        let dir = TempDir::new().unwrap();
        assert!(read_record(dir.path()).is_none());
    }

    #[test]
    fn read_record_returns_none_for_corrupt_file() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("serve.json"), b"not valid json{{{").unwrap();
        assert!(read_record(dir.path()).is_none());
    }

    #[test]
    fn pid_zero_is_never_alive() {
        assert!(!pid_is_alive(0));
    }

    /// `wait_until_healthy` must check `exit_slot` before it ever consults
    /// the timeout: if the spawned child has already exited, the caller
    /// wants `DiscoveryError::SpawnedProcessExited` with the captured code
    /// and stderr immediately, not a `SpawnTimeout` after waiting out the
    /// full duration. Hermetic -- no process is spawned; the slot is
    /// populated directly, exactly as the reaper thread in `spawn_detached`
    /// would populate it after a real exit.
    ///
    /// `multi_thread` flavor: `wait_until_healthy`'s loop body uses
    /// `tokio::task::block_in_place`, which panics ("can call blocking only
    /// when running on the multi-threaded runtime") under the default
    /// single-threaded test runtime. Same for the other `wait_until_healthy`
    /// tests below.
    #[tokio::test(flavor = "multi_thread")]
    async fn wait_until_healthy_returns_captured_exit_without_waiting_out_timeout() {
        let workspace = TempDir::new().unwrap();
        let codanna_dir = workspace.path().join(crate::init::local_dir_name());
        let lock_path = codanna_dir.join("http.lock");
        let slot: SpawnExitSlot = Arc::new(Mutex::new(Some(CapturedExit {
            code: Some(3),
            stderr: "boom".to_string(),
        })));

        let start = Instant::now();
        let result = wait_until_healthy(
            &codanna_dir,
            &lock_path,
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_millis(10),
            Some(&slot),
            || true,
        )
        .await;
        let elapsed = start.elapsed();

        match result {
            Err(DiscoveryError::SpawnedProcessExited { code, stderr }) => {
                assert_eq!(code, Some(3));
                assert!(
                    stderr.contains("boom"),
                    "expected stderr to contain 'boom', got: {stderr}"
                );
            }
            other => panic!("expected SpawnedProcessExited, got: {other:?}"),
        }
        assert!(
            elapsed < Duration::from_millis(500),
            "wait_until_healthy should return as soon as the exit slot is populated, \
             not wait out the 5s timeout; elapsed = {elapsed:?}"
        );
    }

    /// A spawn still in flight at `timeout` keeps the wait going up to
    /// `max_wait` rather than failing: giving up on a slow cold start frees
    /// the workspace for a caller that spawns a duplicate server.
    #[tokio::test(flavor = "multi_thread")]
    async fn wait_until_healthy_extends_past_timeout_while_spawn_in_flight() {
        let workspace = TempDir::new().unwrap();
        let codanna_dir = workspace.path().join(crate::init::local_dir_name());
        let lock_path = codanna_dir.join("http.lock");

        let start = Instant::now();
        let result = wait_until_healthy(
            &codanna_dir,
            &lock_path,
            Duration::from_millis(50),
            Duration::from_millis(400),
            Duration::from_millis(10),
            None,
            || true,
        )
        .await;
        let elapsed = start.elapsed();

        assert!(
            matches!(result, Err(DiscoveryError::SpawnTimeout { .. })),
            "a spawn that never becomes healthy still times out at max_wait, got: {result:?}"
        );
        assert!(
            elapsed >= Duration::from_millis(400),
            "an in-flight spawn must be waited on until max_wait, not timeout; elapsed = {elapsed:?}"
        );
    }

    /// With no spawn in flight, `timeout` still applies: `max_wait` only
    /// extends a wait on a live spawn.
    #[tokio::test(flavor = "multi_thread")]
    async fn wait_until_healthy_stops_at_timeout_when_nothing_in_flight() {
        let workspace = TempDir::new().unwrap();
        let codanna_dir = workspace.path().join(crate::init::local_dir_name());
        let lock_path = codanna_dir.join("http.lock");

        let start = Instant::now();
        let result = wait_until_healthy(
            &codanna_dir,
            &lock_path,
            Duration::from_millis(50),
            Duration::from_secs(5),
            Duration::from_millis(10),
            None,
            || false,
        )
        .await;
        let elapsed = start.elapsed();

        assert!(
            matches!(result, Err(DiscoveryError::SpawnTimeout { .. })),
            "expected SpawnTimeout, got: {result:?}"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "no in-flight spawn means the wait ends at timeout, not max_wait; elapsed = {elapsed:?}"
        );
    }

    /// `spawn_max_wait_ms` is documented (see `config::defaults::default_spawn_max_wait_ms`)
    /// as a hard ceiling on this wait -- it must bound the wait even when a
    /// misconfigured `spawn_timeout_ms` is larger than it, not the other way
    /// around (the regression `deadline = start + timeout.max(max_wait)`
    /// produced: a larger `timeout` silently overrode the ceiling).
    #[tokio::test(flavor = "multi_thread")]
    async fn wait_until_healthy_hard_deadline_is_capped_by_max_wait_even_when_timeout_is_larger() {
        let workspace = TempDir::new().unwrap();
        let codanna_dir = workspace.path().join(crate::init::local_dir_name());
        let lock_path = codanna_dir.join("http.lock");

        let start = Instant::now();
        let result = wait_until_healthy(
            &codanna_dir,
            &lock_path,
            Duration::from_secs(5),
            Duration::from_millis(100),
            Duration::from_millis(10),
            None,
            || true,
        )
        .await;
        let elapsed = start.elapsed();

        assert!(
            matches!(result, Err(DiscoveryError::SpawnTimeout { .. })),
            "expected SpawnTimeout, got: {result:?}"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "max_wait must be the true ceiling even when timeout is larger; elapsed = {elapsed:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn discover_or_spawn_returns_live_record_without_spawning() {
        // Given a workspace with a serve.json whose PID is a live process
        // whose cmdline matches a codanna HTTP serve process AND whose
        // recorded port answers `/health` with the record's own token,
        // discover_or_spawn must return it directly. If it instead fell
        // through to spawning, this test would hang (or fail) trying to
        // launch a real `codanna serve` child, since `current_exe()` in a
        // test binary is the test harness, not the CLI.
        let mut fake_server = spawn_fake_http_serve_process();
        let workspace = TempDir::new().unwrap();
        let codanna_dir = workspace.path().join(crate::init::local_dir_name());
        let token = "fast-path-token-1";
        let port = spawn_health_listener(token);
        let record = ServeRecord {
            pid: fake_server.id(),
            port,
            scheme: ServeScheme::Http,
            token: Some(token.to_string()),
            workspace_dev: None,
            workspace_ino: None,
        };
        write_record(&codanna_dir, &record).expect("write_record should succeed");
        wait_until_decide_ready(&record);

        let settings = Settings::default();
        let discovered = discover_or_spawn(workspace.path(), &settings, None)
            .await
            .expect("live record should short-circuit discovery");

        assert_eq!(discovered.pid, record.pid);
        assert_eq!(discovered.port, record.port);
        // No lock should have been created on the fast path.
        assert!(!codanna_dir.join("http.lock").exists());
        let _ = fake_server.kill();
        let _ = fake_server.wait();
    }

    /// THE FAST-PATH REGRESSION TEST FOR THE REPORTED VULNERABILITY.
    ///
    /// A `serve.json` naming a live, cmdline-plausible PID is NOT enough for
    /// `discover_or_spawn`'s fast path to trust it: the recorded port must
    /// also answer `/health` with the record's own token. This models a
    /// same-user process racing a plausible-looking record into place --
    /// argv containing "codanna" and "serve", a live PID -- but unable to
    /// reproduce the real server's per-launch secret. Before `check_health`
    /// was wired into the fast path (as opposed to only `wait_until_healthy`)
    /// this record would have been returned as-is, no probe at all.
    ///
    /// `auto_spawn = false` on a genuinely configured tree isolates the
    /// assertion: if the fast path wrongly trusted the mismatched-token
    /// record, this returns `Ok(record)`; if it correctly falls through, the
    /// auto_spawn guard fires with an actionable error instead of attempting
    /// to spawn a real `codanna` binary the test harness does not have.
    #[tokio::test(flavor = "multi_thread")]
    async fn fast_path_rejects_live_record_with_wrong_token() {
        let mut fake_server = spawn_fake_http_serve_process();
        let workspace = TempDir::new().unwrap();
        let codanna_dir = workspace.path().join(crate::init::local_dir_name());
        std::fs::create_dir_all(&codanna_dir).unwrap();
        std::fs::write(codanna_dir.join("settings.toml"), "").unwrap();

        let real_port = spawn_health_listener("real-launch-token");
        let record = ServeRecord {
            pid: fake_server.id(),
            port: real_port,
            scheme: ServeScheme::Http,
            token: Some("attacker-guessed-wrong".to_string()),
            workspace_dev: None,
            workspace_ino: None,
        };
        write_record(&codanna_dir, &record).expect("write_record should succeed");
        wait_until_decide_ready(&record);

        let mut settings = Settings::default();
        settings.server.auto_spawn = false;

        let err = discover_or_spawn(workspace.path(), &settings, None)
            .await
            .expect_err(
                "a record whose token does not match what /health echoes must never be \
                 returned by the fast path",
            );

        match err {
            DiscoveryError::AutoSpawnDisabled { .. } => {}
            other => panic!(
                "expected AutoSpawnDisabled (proving the fast path correctly fell through \
                 instead of trusting the mismatched-token record), got: {other:?}"
            ),
        }

        let _ = fake_server.kill();
        let _ = fake_server.wait();
    }

    /// A `.codanna/` directory that holds no `settings.toml` is NOT a configured
    /// tree. `Settings::workspace_root` walks up for the *directory* only, so
    /// without this guard a bare or leftover `.codanna/` anywhere up the tree
    /// would silently receive a spawned server and an index it never asked for.
    #[tokio::test(flavor = "multi_thread")]
    async fn refuses_to_spawn_when_tree_has_no_settings_toml() {
        let workspace = TempDir::new().unwrap();
        let codanna_dir = workspace.path().join(crate::init::local_dir_name());
        // A bare .codanna dir: exists, but carries no configuration.
        std::fs::create_dir_all(&codanna_dir).unwrap();

        let settings = Settings::default();
        let err = discover_or_spawn(workspace.path(), &settings, None)
            .await
            .expect_err("an unconfigured tree must not get a spawned server");

        match err {
            DiscoveryError::NoConfiguration { config_path, .. } => {
                assert_eq!(config_path, codanna_dir.join("settings.toml"));
            }
            other => panic!("expected NoConfiguration, got: {other:?}"),
        }
        // Nothing was created: no lock, no record.
        assert!(!codanna_dir.join("http.lock").exists());
        assert!(!codanna_dir.join("serve.json").exists());
    }

    /// `[server] auto_spawn = false` must actually be honoured. With no live
    /// server to attach to there is nothing to use and nothing we may create.
    #[tokio::test(flavor = "multi_thread")]
    async fn refuses_to_spawn_when_auto_spawn_is_disabled() {
        let workspace = TempDir::new().unwrap();
        let codanna_dir = workspace.path().join(crate::init::local_dir_name());
        std::fs::create_dir_all(&codanna_dir).unwrap();
        // A genuinely configured tree -- so this test isolates the auto_spawn
        // guard rather than tripping the NoConfiguration one.
        std::fs::write(codanna_dir.join("settings.toml"), "").unwrap();

        let mut settings = Settings::default();
        settings.server.auto_spawn = false;

        let err = discover_or_spawn(workspace.path(), &settings, None)
            .await
            .expect_err("auto_spawn = false must not spawn a server");

        match err {
            DiscoveryError::AutoSpawnDisabled { .. } => {}
            other => panic!("expected AutoSpawnDisabled, got: {other:?}"),
        }
        assert!(!codanna_dir.join("http.lock").exists());
    }

    /// The guards gate *creating* a server, never *using* one. A live server is
    /// attached to even when this process would not have been allowed to spawn
    /// it (auto_spawn off, and no settings.toml on disk).
    #[tokio::test(flavor = "multi_thread")]
    async fn discovers_live_server_even_when_spawning_would_be_refused() {
        let mut fake_server = spawn_fake_http_serve_process();
        let workspace = TempDir::new().unwrap();
        let codanna_dir = workspace.path().join(crate::init::local_dir_name());
        let token = "fast-path-token-2";
        let port = spawn_health_listener(token);
        let record = ServeRecord {
            pid: fake_server.id(),
            port,
            scheme: ServeScheme::Http,
            token: Some(token.to_string()),
            workspace_dev: None,
            workspace_ino: None,
        };
        write_record(&codanna_dir, &record).expect("write_record should succeed");
        wait_until_decide_ready(&record);

        let mut settings = Settings::default();
        settings.server.auto_spawn = false;

        let discovered = discover_or_spawn(workspace.path(), &settings, None)
            .await
            .expect("a live server must be discovered regardless of the spawn guards");

        assert_eq!(discovered.pid, record.pid);
        assert_eq!(discovered.port, record.port);
        let _ = fake_server.kill();
        let _ = fake_server.wait();
    }

    #[test]
    fn spawn_lock_single_flight_yields_one_winner() {
        // Two threads race to create the same lock file via create_new
        // (O_EXCL). Exactly one must win; the other must observe Held.
        // This is exercised directly against PidLockGuard rather than
        // discover_or_spawn end-to-end, so the test stays hermetic and never
        // spawns a real server process.
        let dir = TempDir::new().unwrap();
        let lock_path = dir.path().join("test.lock");

        // A successful guard is intentionally leaked (not dropped) inside
        // each racing thread: if the winner's guard dropped immediately
        // after `acquire` returns, it would remove the lockfile before the
        // losing thread's `create_new` attempt lands, letting both threads
        // observe an empty slot and both "win" -- a timing-dependent false
        // pass. Leaking keeps the lock held for the duration of the race;
        // the TempDir is removed wholesale when the test ends regardless.
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let lock_path_a = lock_path.clone();
        let barrier_a = barrier.clone();
        let handle_a = std::thread::spawn(move || {
            barrier_a.wait();
            match PidLockGuard::acquire(&lock_path_a) {
                Ok(guard) => {
                    std::mem::forget(guard);
                    true
                }
                Err(_) => false,
            }
        });

        let lock_path_b = lock_path.clone();
        let barrier_b = barrier.clone();
        let handle_b = std::thread::spawn(move || {
            barrier_b.wait();
            match PidLockGuard::acquire(&lock_path_b) {
                Ok(guard) => {
                    std::mem::forget(guard);
                    true
                }
                Err(_) => false,
            }
        });

        let won_a = handle_a.join().expect("thread a should not panic");
        let won_b = handle_b.join().expect("thread b should not panic");

        assert_ne!(
            won_a, won_b,
            "exactly one racing thread must win the single-flight lock"
        );
    }

    #[test]
    fn acquire_writes_pid_and_drop_removes_lock() {
        let dir = TempDir::new().unwrap();
        let lock_path = dir.path().join("test.lock");

        {
            let _guard = PidLockGuard::acquire(&lock_path).expect("first acquire");
            let contents = std::fs::read_to_string(&lock_path).unwrap();
            assert_eq!(contents.trim(), std::process::id().to_string());
        }

        assert!(
            !lock_path.exists(),
            "lockfile should be removed when guard drops"
        );
    }

    /// B3: contention is signalled as `Held`, and the payload carries the
    /// *live* PID holding the lock (not a placeholder). Before the two guards
    /// were unified this payload was only exercised via the old
    /// `ServeLockError::AlreadyRunning`; `PidLockError::Held` is now the single
    /// carrier for both the stdio-serve and proxy-spawn paths.
    #[test]
    fn second_acquire_blocks_when_first_is_alive() {
        let dir = TempDir::new().unwrap();
        let lock_path = dir.path().join("test.lock");
        let _first = PidLockGuard::acquire(&lock_path).expect("first acquire");

        match PidLockGuard::acquire(&lock_path) {
            Err(PidLockError::Held { pid, .. }) => {
                assert_eq!(pid, std::process::id());
            }
            Ok(_) => panic!("second acquire should have failed"),
            Err(other) => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn unparseable_lock_is_reclaimed_after_grace_window() {
        let dir = TempDir::new().unwrap();
        let lock_path = dir.path().join("test.lock");

        // SIGKILL between create and PID write leaves an empty lock; it must
        // self-heal instead of blocking serve forever.
        std::fs::write(&lock_path, "").unwrap();

        let guard = PidLockGuard::acquire(&lock_path).expect("empty lock should be reclaimed");
        let contents = std::fs::read_to_string(&lock_path).unwrap();
        assert_eq!(contents.trim(), std::process::id().to_string());
        drop(guard);
        assert!(!lock_path.exists());
    }

    #[test]
    fn stale_lock_with_dead_pid_is_overwritten() {
        let dir = TempDir::new().unwrap();
        let lock_path = dir.path().join("test.lock");

        // PID 0 never refers to a normal process on Unix; sysinfo also
        // reports it as absent. Use it as a synthetic stale entry.
        std::fs::write(&lock_path, "0").unwrap();
        assert!(!pid_is_alive(0), "PID 0 must read as dead for this test");

        let guard = PidLockGuard::acquire(&lock_path).expect("stale lock should be reclaimed");
        let contents = std::fs::read_to_string(&lock_path).unwrap();
        assert_eq!(contents.trim(), std::process::id().to_string());
        drop(guard);
        assert!(!lock_path.exists());
    }

    #[test]
    fn decide_returns_spawn_when_recorded_pid_is_dead() {
        // PID 0 never refers to a live process on Unix and sysinfo reports
        // it as absent too; use it as a synthetic dead/stale record.
        let stale = ServeRecord {
            pid: 0,
            port: 8080,
            scheme: ServeScheme::Http,
            token: None,
            workspace_dev: None,
            workspace_ino: None,
        };
        assert!(!pid_is_alive(0), "PID 0 must read as dead for this test");

        assert_eq!(decide(Some(&stale)), Decision::Spawn);
        assert_eq!(decide(None), Decision::Spawn);
    }

    #[test]
    fn decide_returns_discover_when_recorded_pid_is_alive() {
        let mut fake_server = spawn_fake_http_serve_process();
        let live = ServeRecord {
            pid: fake_server.id(),
            port: 8080,
            scheme: ServeScheme::Http,
            token: None,
            workspace_dev: None,
            workspace_ino: None,
        };
        wait_until_decide_ready(&live);
        assert_eq!(decide(Some(&live)), Decision::Discover);
        let _ = fake_server.kill();
        let _ = fake_server.wait();
    }

    /// `codanna serve` entering HTTP mode via `server.mode = "http"` in
    /// `settings.toml` (no `--http` CLI flag) must still be discoverable.
    /// `pid_looks_like_codanna_serve` must not require a literal `--http`
    /// token on the cmdline -- only that the process is some codanna serve
    /// process; the record's own `scheme` field already carries which mode
    /// was recorded.
    #[test]
    fn decide_returns_discover_for_bare_serve_cmdline_without_http_flag() {
        let mut fake_server = spawn_fake_bare_serve_process();
        let live = ServeRecord {
            pid: fake_server.id(),
            port: 8080,
            scheme: ServeScheme::Http,
            token: None,
            workspace_dev: None,
            workspace_ino: None,
        };
        wait_until_decide_ready(&live);
        assert_eq!(decide(Some(&live)), Decision::Discover);
        let _ = fake_server.kill();
        let _ = fake_server.wait();
    }

    /// THE LOAD-BEARING REGRESSION TEST.
    ///
    /// `discovery_dir` must be derived from `workspace_root` alone, never from
    /// `index_path`. Before this fix, `serve --http` derived the discovery
    /// record dir from `index_path.parent()` while `discover_or_spawn` used
    /// `workspace_root/.codanna`; under a custom `index_path` the two
    /// diverged, burning the proxy's spawn timeout and leaking an orphan
    /// process. This test fails if anyone ever reintroduces an
    /// index_path-derived discovery dir.
    #[test]
    fn discovery_dir_ignores_custom_index_path() {
        let workspace = TempDir::new().unwrap();
        // A second, unrelated tempdir stands in for a custom index_path that
        // is NOT under `workspace/.codanna`.
        let custom_index = TempDir::new().unwrap();

        let settings = Settings {
            workspace_root: Some(workspace.path().to_path_buf()),
            index_path: custom_index.path().join("some-other-index"),
            ..Settings::default()
        };

        let resolved_root = resolve_workspace_root(&settings)
            .expect("workspace_root was explicitly set and must resolve");
        let dir = discovery_dir(&resolved_root);

        assert_eq!(
            dir,
            workspace.path().join(crate::init::local_dir_name()),
            "discovery_dir must key off workspace_root, not index_path -- \
             if this assertion fails, an index_path-derived discovery dir \
             has been reintroduced and serve --http / discover_or_spawn will \
             diverge again under a custom index_path"
        );
    }

    #[test]
    fn resolve_workspace_root_prefers_explicit_setting() {
        // Deliberately does not rely on the CWD walk-up fallback: tests share
        // a process CWD, so relying on that fallback here would make this
        // test order-dependent and flaky against other tests in the suite.
        let workspace = TempDir::new().unwrap();
        let settings = Settings {
            workspace_root: Some(workspace.path().to_path_buf()),
            ..Settings::default()
        };

        assert_eq!(
            resolve_workspace_root(&settings),
            Some(workspace.path().to_path_buf())
        );
    }

    /// Proves the writer (`write_record` via `discovery_dir`) and the reader
    /// (`discover_or_spawn`'s fast path) agree on exactly one directory.
    #[tokio::test(flavor = "multi_thread")]
    async fn discovery_dir_matches_discover_or_spawn_fast_path() {
        let mut fake_server = spawn_fake_http_serve_process();
        let workspace = TempDir::new().unwrap();
        let settings = Settings {
            workspace_root: Some(workspace.path().to_path_buf()),
            ..Settings::default()
        };

        let resolved_root = resolve_workspace_root(&settings).unwrap();
        let codanna_dir = discovery_dir(&resolved_root);

        let token = "fast-path-token-3";
        let port = spawn_health_listener(token);
        let record = ServeRecord {
            pid: fake_server.id(),
            port,
            scheme: ServeScheme::Http,
            token: Some(token.to_string()),
            workspace_dev: None,
            workspace_ino: None,
        };
        write_record(&codanna_dir, &record).expect("write_record should succeed");
        wait_until_decide_ready(&record);

        let discovered = discover_or_spawn(workspace.path(), &settings, None)
            .await
            .expect("live record at discovery_dir(&workspace_root) should short-circuit discovery");

        assert_eq!(discovered.pid, record.pid);
        assert_eq!(discovered.port, record.port);
        // No lock should have been created on the fast path.
        assert!(!codanna_dir.join("http.lock").exists());
        let _ = fake_server.kill();
        let _ = fake_server.wait();
    }

    /// THE LOAD-BEARING COMPAT TEST.
    ///
    /// A `serve.json` written before `scheme` existed carries no `scheme`
    /// key at all. `#[serde(default)]` must let this still parse (as
    /// `ServeScheme::Http`); if it instead failed to parse, `read_record`
    /// would silently return `None`, `decide` would resolve to `Spawn`, and
    /// a live server left over from before an upgrade would get a duplicate
    /// spawned alongside it.
    #[test]
    fn legacy_record_without_scheme_reads_as_http() {
        let dir = TempDir::new().unwrap();
        let pid = std::process::id();
        std::fs::write(
            dir.path().join("serve.json"),
            format!(r#"{{"pid":{pid},"port":8080}}"#),
        )
        .unwrap();

        let record = read_record(dir.path());
        assert!(
            record.is_some(),
            "a legacy serve.json without a scheme key must still parse; \
             otherwise read_record returns None, decide() resolves to Spawn, \
             and a duplicate server gets spawned alongside the live legacy one"
        );
        assert_eq!(record.unwrap().scheme, ServeScheme::Http);
    }

    /// Same compat guarantee as `legacy_record_without_scheme_reads_as_http`,
    /// but for `workspace_dev`/`workspace_ino`: a `serve.json` written before
    /// these fields existed carries neither key, and must still parse (with
    /// both defaulting to `None`) rather than failing to deserialize.
    #[test]
    fn legacy_record_without_workspace_identity_reads_as_none() {
        let dir = TempDir::new().unwrap();
        let pid = std::process::id();
        std::fs::write(
            dir.path().join("serve.json"),
            format!(r#"{{"pid":{pid},"port":8080}}"#),
        )
        .unwrap();

        let record = read_record(dir.path());
        assert!(
            record.is_some(),
            "a legacy serve.json without workspace_dev/workspace_ino keys must \
             still parse; otherwise read_record returns None, decide() resolves \
             to Spawn, and a duplicate server gets spawned alongside the live \
             legacy one"
        );
        let record = record.unwrap();
        assert_eq!(record.workspace_dev, None);
        assert_eq!(record.workspace_ino, None);
    }

    #[test]
    fn https_record_round_trips() {
        let dir = TempDir::new().unwrap();
        let record = ServeRecord {
            pid: std::process::id(),
            port: 8443,
            scheme: ServeScheme::Https,
            token: None,
            workspace_dev: None,
            workspace_ino: None,
        };

        write_record(dir.path(), &record).expect("write_record should succeed");

        let raw = std::fs::read_to_string(dir.path().join("serve.json")).unwrap();
        assert!(
            raw.contains(r#""scheme":"https""#),
            "on-disk JSON must literally contain the lowercase scheme value, got: {raw}"
        );

        let read_back = read_record(dir.path()).expect("read_record should find the record");
        assert_eq!(read_back.scheme, ServeScheme::Https);
    }

    /// THE ANTI-RELOCATION CHECK.
    ///
    /// Probing a plaintext listener through the `Https` arm must never report
    /// healthy -- whether because there is no persisted cert to pin
    /// (`pinned_client` fails closed) or, when one is present, because the
    /// TLS handshake itself fails against a plaintext peer. This guards
    /// against a future change accidentally treating a bare TCP response (or
    /// a connection error swallowed the wrong way) as a valid HTTPS health
    /// check.
    #[tokio::test]
    async fn https_health_probe_rejects_plaintext_listener() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        // The listener must serve a genuine plaintext 200 carrying the
        // expected token in its body -- the same shape
        // `http_health_probe_still_succeeds` relies on. A listener that merely
        // accepted and dropped the connection would make this test vacuous:
        // the plaintext probe would report unhealthy against it too, so the
        // assertion below would hold even if the `Https` arm were wired back
        // to the plaintext probe. Answering 200 with a matching body is what
        // gives it teeth -- the plaintext probe reports *healthy* here, so
        // only a real TLS handshake (which a plaintext peer cannot complete)
        // yields the expected `false`.
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\ntoken");
            }
        });

        assert!(!check_health(port, ServeScheme::Https, Some("token")).await);
    }

    /// Guards the untouched `Http` arm: a plaintext 200 response whose body
    /// echoes the expected token must still be recognized as healthy after
    /// the scheme-aware, token-checking, async conversion.
    #[tokio::test]
    async fn http_health_probe_still_succeeds() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nsecret-42");
            }
        });

        assert!(check_health(port, ServeScheme::Http, Some("secret-42")).await);
    }

    /// A record whose token does not match what `/health` actually echoes
    /// must be rejected -- this is the core of the fix: a plausible-looking
    /// listener that cannot reproduce the real server's per-launch token
    /// fails the probe even though it answers 200 promptly.
    #[tokio::test]
    async fn http_health_probe_rejects_token_mismatch() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nattackers");
            }
        });

        assert!(!check_health(port, ServeScheme::Http, Some("secret-42")).await);
    }

    /// A tokenless (legacy pre-token, or deliberately omitted) record is
    /// rejected unconditionally -- see the rejection-rationale doc comment on
    /// `check_health`. No listener is bound: rejection must happen before any
    /// network probe, so this test would hang/fail on a real connection
    /// attempt if that guard regressed.
    #[tokio::test]
    async fn tokenless_record_is_rejected_without_probing() {
        assert!(!check_health(0, ServeScheme::Http, None).await);
        assert!(!check_health(0, ServeScheme::Https, None).await);
    }
}
