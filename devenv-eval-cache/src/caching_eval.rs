//! Caching service for FFI-based Nix evaluation.
//!
//! This module provides transparent caching for `NixCBackend.eval()` operations.
//! When an eval request is made, the service checks if a valid cached result exists
//! (with unchanged file and env inputs). If so, it returns the cached JSON.
//! Otherwise, the caller performs the actual evaluation and stores the result.
//!
//! ## Transparent Caching Interface
//!
//! The [`CachedEval`] struct provides a transparent caching wrapper that automatically:
//! - Checks cache before evaluation
//! - Collects inputs during evaluation
//! - Stores results after evaluation
//!
//! Callers don't need to know whether caching is enabled - the interface is identical
//! in both cases.

use futures::future::join_all;
use serde::{Serialize, de::DeserializeOwned};
use sqlx::SqlitePool;
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::SystemTime;
use tracing::{debug, trace, warn};

use crate::db::{self, EnvInputRow, EvalRow, FileInputRow, empty_to_none};
use crate::eval_inputs::{
    EnvInputDesc, FileInputDesc, FileState, Input, check_env_state, check_file_state,
};
use crate::ffi_cache::{CachingConfig, EvalCacheKey, EvalInputTracker};
use crate::resource_manager::{EvalResourceRegistry, EvalResourceSpec};
use devenv_activity::Activity;
use devenv_core::nix_log_bridge::NixLogBridge;

/// Result of a cache lookup.
#[derive(Debug)]
pub struct CachedEvalResult {
    /// The cached JSON output.
    pub json_output: String,
    /// The eval row ID (for updating timestamps).
    pub eval_id: i64,
    /// File/env observations validated for this cache hit.
    pub inputs: Vec<Input>,
}

/// Cache-layer failures (DB, IO, serde, cached-state restoration). Evaluation failures
/// from caller-supplied closures live on [`Error::Eval`] instead, so this
/// crate stays agnostic of the caller's error type.
#[derive(Debug, thiserror::Error)]
pub enum CacheError {
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("IO error: {0}")]
    Io(#[from] io::Error),
    #[error("Cached evaluation state could not be restored: {0}")]
    CachedStateRestore(String),
    #[error("Serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
}

/// Outcome of a cached evaluation: either the caller-supplied evaluator
/// failed, or the cache layer did. The eval error type is generic so callers
/// pick their own (e.g. `miette::Error`).
#[derive(Debug, thiserror::Error)]
pub enum Error<E> {
    #[error("{0}")]
    Eval(E),
    #[error(transparent)]
    Internal(#[from] CacheError),
}

/// Service for caching eval results.
///
/// This service provides transparent caching for Nix evaluation operations.
/// It validates cached results by checking if input files and environment
/// variables have changed since the result was cached.
pub struct CachingEvalService {
    pool: Arc<std::sync::RwLock<SqlitePool>>,
    db_path: Option<PathBuf>,
    generation: Arc<AtomicU64>,
    recover_lock: Arc<tokio::sync::Mutex<()>>,
    recovery_failure_warned: Arc<AtomicBool>,
    config: CachingConfig,
}

impl CachingEvalService {
    /// Create a new caching service with the given database pool.
    pub fn new(pool: SqlitePool) -> Self {
        Self::with_config(pool, CachingConfig::default())
    }

    /// Create a new caching service with custom configuration.
    pub fn with_config(pool: SqlitePool, config: CachingConfig) -> Self {
        Self {
            pool: Arc::new(std::sync::RwLock::new(pool)),
            db_path: None,
            generation: Arc::new(AtomicU64::new(0)),
            recover_lock: Arc::new(tokio::sync::Mutex::new(())),
            recovery_failure_warned: Arc::new(AtomicBool::new(false)),
            config,
        }
    }

    /// Create a new caching service backed by a shared pool handle and database path.
    ///
    /// When SQLite reports corruption (`SQLITE_CORRUPT` / `SQLITE_NOTADB`), the
    /// service recreates the database at `db_path` and updates `pool` so other
    /// holders (such as the file watcher) see the healthy pool.
    pub fn with_shared_pool(
        pool: Arc<std::sync::RwLock<SqlitePool>>,
        db_path: PathBuf,
        config: CachingConfig,
    ) -> Self {
        Self {
            pool,
            db_path: Some(db_path),
            generation: Arc::new(AtomicU64::new(0)),
            recover_lock: Arc::new(tokio::sync::Mutex::new(())),
            recovery_failure_warned: Arc::new(AtomicBool::new(false)),
            config,
        }
    }

    /// Get a cloned handle to the current database pool.
    pub fn pool(&self) -> SqlitePool {
        self.pool.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn current_pool(&self) -> (SqlitePool, u64) {
        let generation = self.generation.load(Ordering::Acquire);
        let pool = self.pool();
        (pool, generation)
    }

    /// Recreate the eval cache database when SQLite reports corruption.
    ///
    /// Returns `true` if the pool was replaced with a healthy database (either
    /// by this call or by a concurrent task that already recovered it).
    async fn recover_from_corruption(&self, failed_gen: u64, err: &sqlx::Error) -> bool {
        let Some(db_path) = &self.db_path else {
            return false;
        };

        let _guard = self.recover_lock.lock().await;
        if self.generation.load(Ordering::Acquire) != failed_gen {
            return true;
        }

        match devenv_cache_core::db::Database::recreate_if_corrupt(
            db_path.clone(),
            &crate::db::MIGRATIONS,
        )
        .await
        {
            Ok(new_db) => {
                let old_pool = {
                    let mut guard = self.pool.write().unwrap_or_else(|e| e.into_inner());
                    std::mem::replace(&mut *guard, new_db.pool().clone())
                };
                self.generation.fetch_add(1, Ordering::Release);
                old_pool.close().await;

                devenv_activity::message(
                    devenv_activity::ActivityLevel::Warn,
                    format!(
                        "Eval cache database {} was corrupt ({err}); recreated it. This run will re-evaluate and repopulate the cache.",
                        db_path.display()
                    ),
                );
                true
            }
            Err(recreate_err) => {
                warn!(
                    error = %recreate_err,
                    path = %db_path.display(),
                    "Failed to recreate corrupt eval cache database"
                );
                if !self.recovery_failure_warned.swap(true, Ordering::AcqRel) {
                    devenv_activity::message(
                        devenv_activity::ActivityLevel::Warn,
                        format!(
                            "Eval cache database {} is corrupt ({err}) and could not be recreated ({recreate_err}); delete it manually to restore caching.",
                            db_path.display()
                        ),
                    );
                }
                false
            }
        }
    }

    /// Check for a valid cached result.
    ///
    /// Returns `Some(CachedEvalResult)` if a valid cached result exists,
    /// or `None` if the cache is empty or stale.
    pub async fn get_cached(
        &self,
        key: &EvalCacheKey,
    ) -> Result<Option<CachedEvalResult>, CacheError> {
        // Force refresh bypasses cache
        if self.config.force_refresh {
            debug!(key_hash = %key.key_hash, "force refresh enabled, skipping cache");
            return Ok(None);
        }

        let (pool, generation) = self.current_pool();
        match self.get_cached_with_pool(&pool, key).await {
            Ok(result) => Ok(result),
            Err(CacheError::Database(e)) if devenv_cache_core::is_corruption_error(&e) => {
                if self.recover_from_corruption(generation, &e).await {
                    Ok(None)
                } else {
                    Err(CacheError::Database(e))
                }
            }
            Err(e) => Err(e),
        }
    }

    async fn get_cached_with_pool(
        &self,
        pool: &SqlitePool,
        key: &EvalCacheKey,
    ) -> Result<Option<CachedEvalResult>, CacheError> {
        // Look up the cached eval
        let Some(eval_row) = db::get_eval_by_key_hash(pool, &key.key_hash).await? else {
            debug!(key_hash = %key.key_hash, "eval not found in cache");
            return Ok(None);
        };

        // Load file and env inputs
        let file_rows = db::get_files_by_eval_id(pool, eval_row.id).await?;
        let env_rows = db::get_envs_by_eval_id(pool, eval_row.id).await?;

        // Validate inputs
        if !self
            .validate_inputs(&eval_row, &file_rows, &env_rows)
            .await?
        {
            debug!(
                key_hash = %key.key_hash,
                attr_name = %key.attr_name,
                "cached eval invalidated due to input changes"
            );
            return Ok(None);
        }

        // Update timestamp
        db::update_eval_updated_at(pool, eval_row.id).await?;

        debug!(
            key_hash = %key.key_hash,
            attr_name = %key.attr_name,
            "cache hit"
        );

        Ok(Some(CachedEvalResult {
            json_output: eval_row.json_output,
            eval_id: eval_row.id,
            inputs: file_rows
                .into_iter()
                .map(Into::into)
                .chain(env_rows.into_iter().map(Into::into))
                .collect(),
        }))
    }

    /// Store a new eval result with its inputs.
    ///
    /// Returns the eval_id of the stored result, which can be used to
    /// store associated resource specs.
    pub async fn store(
        &self,
        key: &EvalCacheKey,
        json_output: &str,
        inputs: Vec<Input>,
    ) -> Result<i64, CacheError> {
        let input_hash = Input::compute_input_hash(&inputs);
        let (pool, generation) = self.current_pool();

        let (eval_id, _, _) = match db::insert_eval_with_inputs(
            &pool,
            &key.key_hash,
            &key.attr_name,
            &input_hash,
            json_output,
            &inputs,
        )
        .await
        {
            Ok(res) => res,
            Err(e) if devenv_cache_core::is_corruption_error(&e) => {
                if self.recover_from_corruption(generation, &e).await {
                    let (new_pool, _) = self.current_pool();
                    db::insert_eval_with_inputs(
                        &new_pool,
                        &key.key_hash,
                        &key.attr_name,
                        &input_hash,
                        json_output,
                        &inputs,
                    )
                    .await?
                } else {
                    return Err(CacheError::Database(e));
                }
            }
            Err(e) => return Err(CacheError::Database(e)),
        };

        debug!(
            key_hash = %key.key_hash,
            attr_name = %key.attr_name,
            num_inputs = inputs.len(),
            eval_id = eval_id,
            "stored eval result in cache"
        );

        Ok(eval_id)
    }

    /// Remove a cached eval entry by key.
    ///
    /// Used when the caller detects that the cached result is no longer
    /// usable (e.g. referenced store paths have been garbage collected)
    /// and wants the next lookup to miss and re-evaluate. A no-op if the
    /// key is not present.
    pub async fn invalidate(&self, key: &EvalCacheKey) -> Result<(), CacheError> {
        let (pool, generation) = self.current_pool();
        match db::delete_eval(&pool, &key.key_hash).await {
            Ok(_) => Ok(()),
            Err(e) if devenv_cache_core::is_corruption_error(&e) => {
                if self.recover_from_corruption(generation, &e).await {
                    Ok(())
                } else {
                    Err(CacheError::Database(e))
                }
            }
            Err(e) => Err(CacheError::Database(e)),
        }
    }

    /// Remove all cached eval entries that have associated extension state.
    ///
    /// Used when restoring a resource or validating an input fails: one bad
    /// entry may make extension state across attrs inconsistent, so every
    /// state-dependent entry must be
    /// purged together. Returns the number of
    /// rows deleted.
    pub async fn invalidate_cached_state_dependent(&self) -> Result<u64, CacheError> {
        let (pool, generation) = self.current_pool();
        match db::delete_evals_with_resource_specs(&pool).await {
            Ok(count) => Ok(count),
            Err(e) if devenv_cache_core::is_corruption_error(&e) => {
                if self.recover_from_corruption(generation, &e).await {
                    Ok(0)
                } else {
                    Err(CacheError::Database(e))
                }
            }
            Err(e) => Err(CacheError::Database(e)),
        }
    }

    /// Get the file input paths for a cached eval by key.
    ///
    /// Returns the list of file paths that were tracked during evaluation.
    /// Directories are filtered out since direnv's watch_file only works with files.
    /// Returns an empty vec if the key is not found.
    pub async fn get_file_inputs(
        &self,
        key: &EvalCacheKey,
    ) -> Result<Vec<std::path::PathBuf>, CacheError> {
        let (pool, generation) = self.current_pool();
        let eval_row = match db::get_eval_by_key_hash(&pool, &key.key_hash).await {
            Ok(Some(row)) => row,
            Ok(None) => return Ok(Vec::new()),
            Err(e) if devenv_cache_core::is_corruption_error(&e) => {
                if self.recover_from_corruption(generation, &e).await {
                    return Ok(Vec::new());
                }
                return Err(CacheError::Database(e));
            }
            Err(e) => return Err(CacheError::Database(e)),
        };

        let file_rows = match db::get_files_by_eval_id(&pool, eval_row.id).await {
            Ok(rows) => rows,
            Err(e) if devenv_cache_core::is_corruption_error(&e) => {
                if self.recover_from_corruption(generation, &e).await {
                    return Ok(Vec::new());
                }
                return Err(CacheError::Database(e));
            }
            Err(e) => return Err(CacheError::Database(e)),
        };
        // Filter out directories - direnv watch_file only works with files
        Ok(file_rows
            .into_iter()
            .filter(|r| !r.is_directory)
            .map(|r| r.path)
            .collect())
    }

    /// Validate that cached inputs haven't changed.
    async fn validate_inputs(
        &self,
        eval_row: &EvalRow,
        file_rows: &[FileInputRow],
        env_rows: &[EnvInputRow],
    ) -> Result<bool, CacheError> {
        // Convert rows to input descriptors
        let file_inputs: Vec<Input> = file_rows.iter().map(|r| r.clone().into()).collect();
        let env_inputs: Vec<Input> = env_rows.iter().map(|r| r.clone().into()).collect();

        let mut all_inputs: Vec<Input> = file_inputs;
        all_inputs.extend(env_inputs);

        // Add extra watch paths
        let fallback_time = SystemTime::now();
        for path in &self.config.extra_watch_paths {
            if let Ok(desc) = FileInputDesc::new(path.clone(), fallback_time, true) {
                all_inputs.push(Input::File(desc));
            }
        }

        // Sort and deduplicate
        all_inputs.sort();
        all_inputs.dedup_by(Input::dedup);

        // Compute new input hash
        let new_input_hash = Input::compute_input_hash(&all_inputs);
        if new_input_hash != eval_row.input_hash {
            debug!(
                cached_hash = %eval_row.input_hash,
                new_hash = %new_input_hash,
                "input hash mismatch"
            );
            return Ok(false);
        }

        // Check individual file states in parallel
        let file_checks = file_rows
            .iter()
            .map(|row| {
                let desc: FileInputDesc = row.clone().into();
                tokio::task::spawn_blocking(move || check_file_state(&desc))
            })
            .collect::<Vec<_>>();

        let file_results = join_all(file_checks).await;
        for (row, result) in file_rows.iter().zip(file_results) {
            match result {
                Ok(Ok(state)) => match state {
                    FileState::Unchanged | FileState::MetadataModified { .. } => {
                        // File is still valid
                    }
                    FileState::Modified { .. } | FileState::Removed => {
                        debug!(
                            "file '{}' modified or removed, cache invalid",
                            row.path.display()
                        );
                        return Ok(false);
                    }
                },
                Ok(Err(e)) => {
                    trace!(error = %e, "error checking file state");
                    return Ok(false);
                }
                Err(e) => {
                    trace!(error = %e, "task join error");
                    return Ok(false);
                }
            }
        }

        // Check env states
        for row in env_rows {
            // Handle empty string to None normalization (empty string in DB means unset)
            let desc = EnvInputDesc {
                name: row.name.clone(),
                content_hash: empty_to_none(row.content_hash.clone()),
            };
            match check_env_state(&desc) {
                Ok(FileState::Unchanged) => {}
                Ok(FileState::Modified { .. } | FileState::Removed) => {
                    debug!("env var '{}' modified or removed, cache invalid", row.name);
                    return Ok(false);
                }
                Ok(FileState::MetadataModified { .. }) => {
                    // Env vars don't have metadata, this shouldn't happen
                }
                Err(e) => {
                    trace!(error = %e, "error checking env state");
                    return Ok(false);
                }
            }
        }

        Ok(true)
    }
}

/// Transparent caching wrapper for Nix evaluation.
///
/// This struct provides a unified interface for evaluation that works identically
/// whether caching is enabled or not. Callers simply call `eval()` or `eval_typed()`
/// and the caching layer handles everything transparently:
///
/// - When caching is enabled: checks cache, collects inputs, stores results
/// - When caching is disabled: passes through to evaluation directly
///
/// # Example
///
/// ```ignore
/// // Create with caching
/// let cached_eval = CachedEval::with_cache(service, log_bridge, config);
///
/// // Or without caching (passthrough mode)
/// let cached_eval = CachedEval::without_cache(log_bridge);
///
/// // Same interface either way - caller doesn't need to know
/// let (result, cache_hit) = cached_eval.eval(&key, || async {
///     // Actual evaluation logic
///     Ok(json_string)
/// }).await?;
/// ```
pub struct CachedEval {
    service: Option<CachingEvalService>,
    log_bridge: Arc<NixLogBridge>,
    /// Long-lived observer that accumulates every op seen on the bridge since
    /// the last `clear()`. Snapshotted at each cache-miss `store` so every
    /// stored row records the full transitive input set of the session.
    eval_inputs: Arc<EvalInputTracker>,
    resources: Option<Arc<EvalResourceRegistry>>,
    on_cached_state_invalidation: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl CachedEval {
    /// Create a caching evaluator with caching enabled.
    ///
    /// Evaluation results will be cached and retrieved from the database.
    pub fn with_cache(
        service: CachingEvalService,
        log_bridge: Arc<NixLogBridge>,
        config: CachingConfig,
    ) -> Self {
        Self::with_cache_and_inputs(service, log_bridge, config, EvalInputTracker::new())
    }

    pub fn with_cache_and_inputs(
        service: CachingEvalService,
        log_bridge: Arc<NixLogBridge>,
        config: CachingConfig,
        eval_inputs: Arc<EvalInputTracker>,
    ) -> Self {
        eval_inputs.set_config(config.clone());
        log_bridge.add_observer(eval_inputs.clone());
        Self {
            service: Some(service),
            log_bridge,
            eval_inputs,
            resources: None,
            on_cached_state_invalidation: None,
        }
    }

    /// Create a caching evaluator without caching (passthrough mode).
    ///
    /// Evaluation will always run, results won't be cached.
    /// Useful for testing or when caching should be disabled.
    pub fn without_cache(log_bridge: Arc<NixLogBridge>) -> Self {
        Self::without_cache_and_inputs(log_bridge, EvalInputTracker::new())
    }

    pub fn without_cache_and_inputs(
        log_bridge: Arc<NixLogBridge>,
        eval_inputs: Arc<EvalInputTracker>,
    ) -> Self {
        log_bridge.add_observer(eval_inputs.clone());
        Self {
            service: None,
            log_bridge,
            eval_inputs,
            resources: None,
            on_cached_state_invalidation: None,
        }
    }

    /// Set the resource registry for replaying side effects and input state across cache hits.
    ///
    /// When set, on cache miss: snapshots resource allocations (e.g., ports) and
    /// stores them alongside the cached eval result.
    /// On cache hit: replays resource allocations. If replay fails (e.g., port
    /// is now occupied), the cache entry is invalidated and evaluation re-runs.
    pub fn with_resources(mut self, resources: Arc<EvalResourceRegistry>) -> Self {
        self.resources = Some(resources);
        self
    }

    /// Set a callback invoked when cached resources or inputs cannot be restored
    /// and all state-dependent cache entries are purged. Use this to clear any
    /// in-memory cached Nix values so re-evaluation starts from a clean state.
    pub fn with_on_cached_state_invalidation(mut self, f: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.on_cached_state_invalidation = Some(f);
        self
    }

    /// Check if caching is enabled.
    pub fn is_caching_enabled(&self) -> bool {
        self.service.is_some()
    }

    /// Get a reference to the underlying caching service, if available.
    pub fn service(&self) -> Option<&CachingEvalService> {
        self.service.as_ref()
    }

    /// Get a reference to the log bridge.
    pub fn log_bridge(&self) -> &Arc<NixLogBridge> {
        &self.log_bridge
    }

    /// Get the persistent unified eval-input tracker.
    ///
    /// Call `eval_inputs().clear()` when the underlying `EvalState` is
    /// invalidated (e.g. hot-reload) so the next session starts with a fresh
    /// input set.
    pub fn eval_inputs(&self) -> &Arc<EvalInputTracker> {
        &self.eval_inputs
    }

    /// Replay resource allocations from a cached eval entry (public API).
    ///
    /// Call this when using a custom cache hit path that bypasses `eval()`/`eval_typed()`,
    /// such as `dev_env()`'s store-path existence check. This ensures resource
    /// state is replayed even when the normal caching flow is skipped.
    ///
    /// Returns Ok(()) if replay succeeded or no resources were stored.
    /// Returns Err if replay failed (caller should re-evaluate).
    pub async fn try_restore_cached_state(
        &self,
        cached: &CachedEvalResult,
    ) -> Result<(), CacheError> {
        if let Err(error) = self.validate_cached_inputs(
            cached,
            "evaluation inputs changed while restoring a cache hit",
        ) {
            if let Some(service) = &self.service {
                self.handle_restore_failure(service, &error).await;
            }
            return Err(error);
        }
        if let Some(service) = &self.service {
            if let Err(error) = self.restore_cached_state(service, cached.eval_id).await {
                self.handle_restore_failure(service, &error).await;
                return Err(error);
            }
        }
        if let Err(error) = self.validate_cached_inputs(
            cached,
            "evaluation inputs changed during cached-state replay",
        ) {
            if let Some(service) = &self.service {
                self.handle_restore_failure(service, &error).await;
            }
            return Err(error);
        }
        self.eval_inputs.restore_inputs(&cached.inputs);
        Ok(())
    }

    fn validate_cached_inputs(
        &self,
        cached: &CachedEvalResult,
        changed_message: &str,
    ) -> Result<(), CacheError> {
        if self.eval_inputs.inputs_changed(&cached.inputs)? {
            return Err(CacheError::CachedStateRestore(changed_message.to_owned()));
        }
        Ok(())
    }

    /// Clear all resource allocations (public API).
    ///
    /// Call this after a replay failure before re-evaluating, to ensure
    /// the resource registry starts fresh.
    pub fn clear_cached_state(&self) {
        if let Some(ref resources) = self.resources {
            resources.clear_all();
        }
        self.eval_inputs.clear();
    }

    /// Clear inputs observed by the current evaluation session.
    pub fn clear_eval_inputs(&self) {
        self.eval_inputs.clear();
    }

    /// Handle a cached-state restore failure by purging state-dependent cache
    /// entries, resetting live state, and invoking the invalidation callback.
    async fn handle_restore_failure(&self, service: &CachingEvalService, error: &CacheError) {
        warn!(error = %error, "Cached evaluation state restore failed, invalidating all state-dependent cache entries");

        if let Err(db_err) = service.invalidate_cached_state_dependent().await {
            warn!(error = %db_err, "Failed to delete state-dependent cache entries");
        }

        self.clear_cached_state();

        if let Some(ref cb) = self.on_cached_state_invalidation {
            cb();
        }
    }

    /// Replay resource allocations from a cached eval entry.
    ///
    /// Loads resource specs from the database and replays them through the
    /// resource registry. Returns Ok(()) if all resources were successfully
    /// re-acquired, or Err if any resource failed to replay.
    async fn restore_cached_state(
        &self,
        service: &CachingEvalService,
        eval_id: i64,
    ) -> Result<(), CacheError> {
        let (pool, generation) = service.current_pool();
        let spec_rows = match db::get_resource_specs_by_eval_id(&pool, eval_id).await {
            Ok(rows) => rows,
            Err(e) if devenv_cache_core::is_corruption_error(&e) => {
                let _ = service.recover_from_corruption(generation, &e).await;
                return Err(CacheError::Database(e));
            }
            Err(e) => return Err(CacheError::Database(e)),
        };

        let specs: Vec<EvalResourceSpec> = spec_rows
            .into_iter()
            .map(|row| {
                let data: serde_json::Value = serde_json::from_str(&row.spec)?;
                Ok(EvalResourceSpec {
                    type_id: row.type_id,
                    data,
                })
            })
            .collect::<Result<Vec<_>, serde_json::Error>>()?;

        debug!(
            eval_id = eval_id,
            num_specs = specs.len(),
            "restoring evaluation state from cache"
        );

        let mut resource_specs = Vec::new();
        for spec in specs {
            if self
                .resources
                .as_ref()
                .is_some_and(|resources| resources.handles(&spec.type_id))
            {
                resource_specs.push(spec);
            } else {
                return Err(CacheError::CachedStateRestore(format!(
                    "unknown cached evaluation state type: {}",
                    spec.type_id
                )));
            }
        }

        if let Some(resources) = &self.resources {
            resources
                .replay_all(&resource_specs)
                .map_err(|error| CacheError::CachedStateRestore(error.to_string()))?;
        }
        Ok(())
    }

    /// Snapshot and store resource allocations after a cache miss evaluation.
    async fn store_cached_state(
        &self,
        service: &CachingEvalService,
        eval_id: i64,
    ) -> Result<(), CacheError> {
        let specs = self
            .resources
            .as_ref()
            .map(|resources| resources.snapshot_all())
            .transpose()
            .map_err(|error| CacheError::CachedStateRestore(error.to_string()))?
            .unwrap_or_default();
        if !specs.is_empty() {
            debug!(
                eval_id = eval_id,
                num_specs = specs.len(),
                "storing resource allocations in cache"
            );
            let (pool, generation) = service.current_pool();
            if let Err(e) = db::insert_resource_specs(&pool, eval_id, &specs).await {
                if devenv_cache_core::is_corruption_error(&e) {
                    service.recover_from_corruption(generation, &e).await;
                }
                return Err(CacheError::Database(e));
            }
        }
        Ok(())
    }

    /// Look up `key` in the cache, replaying any associated resources.
    ///
    /// Returns `Some(json)` on a usable hit, `None` on miss or when replay fails
    /// (in which case the caller should re-evaluate).
    async fn try_cache_hit(
        &self,
        service: &CachingEvalService,
        key: &EvalCacheKey,
        activity: &Activity,
    ) -> Option<String> {
        let cached = match service.get_cached(key).await {
            Ok(Some(c)) => c,
            Ok(None) => return None,
            Err(e) => {
                warn!(error = %e, "Cache lookup failed, proceeding with evaluation");
                return None;
            }
        };

        if self.try_restore_cached_state(&cached).await.is_err() {
            return None;
        }

        activity.cached();
        Some(cached.json_output)
    }

    /// Store a fresh eval result alongside any resource allocations.
    async fn store_eval(
        &self,
        service: &CachingEvalService,
        key: &EvalCacheKey,
        json: &str,
        inputs: Vec<Input>,
    ) {
        match service.store(key, json, inputs).await {
            Ok(eval_id) => {
                if let Err(error) = self.store_cached_state(service, eval_id).await {
                    warn!(error = %error, "failed to store cached evaluation state");
                    if let Err(invalidate_error) = service.invalidate(key).await {
                        warn!(error = %invalidate_error, "failed to remove eval with incomplete cached state");
                    }
                }
            }
            Err(e) => {
                warn!(error = %e, "Failed to store result in cache");
            }
        }
    }

    /// Persist a cache miss, refusing to store if any tracked input file was
    /// modified after `eval_start`.
    ///
    /// When a file changes mid-evaluation, the snapshot hash can describe the
    /// new contents while the result still reflects the old contents. Storing
    /// that pair would let a later lookup validate against the new hash and
    /// return the stale result.
    ///
    /// We deliberately do not invalidate any pre-existing row on the skip
    /// path: an inherited stale row will be rejected by validation on the
    /// next lookup (its stored hash no longer matches disk), and a
    /// concurrent process may have just written a valid entry under the same
    /// key which we must not erase. The normal store path replaces by key
    /// atomically inside `insert_eval_with_inputs`.
    async fn finalize_store(
        &self,
        service: &CachingEvalService,
        key: &EvalCacheKey,
        json: &str,
        inputs: Vec<Input>,
        eval_start: SystemTime,
    ) {
        match self.eval_inputs.observed_inputs_changed() {
            Ok(false) => {}
            Ok(true) => {
                debug!(
                    key_hash = %key.key_hash,
                    attr_name = %key.attr_name,
                    "precisely observed input changed after it was consumed; refusing to cache stale result"
                );
                if let Some(callback) = &self.on_cached_state_invalidation {
                    callback();
                }
                self.eval_inputs.clear_observed_input_states();
                return;
            }
            Err(error) => {
                debug!(
                    key_hash = %key.key_hash,
                    attr_name = %key.attr_name,
                    error = %error,
                    "failed to validate precisely observed input; refusing to cache result"
                );
                if let Some(callback) = &self.on_cached_state_invalidation {
                    callback();
                }
                self.eval_inputs.clear_observed_input_states();
                return;
            }
        }
        if any_input_modified_after(&inputs, eval_start).await {
            debug!(
                key_hash = %key.key_hash,
                attr_name = %key.attr_name,
                "tracked input modified during evaluation; refusing to cache stale result"
            );
            return;
        }
        self.store_eval(service, key, json, inputs).await;
    }

    /// Evaluate with transparent caching, returning a JSON string.
    ///
    /// The `eval_fn` closure is only called on cache miss. It should perform
    /// the actual Nix evaluation and return the result as a JSON string.
    ///
    /// Activity tracking is handled automatically - the caching layer creates
    /// the activity upfront and runs eval_fn under it on cache miss.
    ///
    /// Returns `(result, cache_hit)` where `cache_hit` indicates whether the
    /// result came from cache.
    ///
    /// # Errors
    ///
    /// Returns `Error::Eval` if the evaluation function fails, or
    /// `Error::Cache` for any database/IO/serde failure in the cache layer.
    pub async fn eval<E, F, Fut>(
        &self,
        key: &EvalCacheKey,
        activity: &Activity,
        eval_fn: F,
    ) -> Result<(String, bool), Error<E>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<String, E>>,
    {
        let run_eval = || async { eval_fn().await.map_err(Error::Eval) };

        let Some(service) = &self.service else {
            return Ok((run_eval().await?, false));
        };

        if let Some(json) = self.try_cache_hit(service, key, activity).await {
            return Ok((json, true));
        }

        let eval_start = SystemTime::now();
        let result = run_eval().await?;
        let inputs = self.eval_inputs.snapshot_inputs();
        self.finalize_store(service, key, &result, inputs, eval_start)
            .await;
        Ok((result, false))
    }

    /// Evaluate with transparent caching, deserializing the result to a typed value.
    ///
    /// Similar to `eval()`, but the evaluation function returns a typed value `T`
    /// which is serialized to JSON for caching. On cache hit, the cached JSON
    /// is deserialized back to `T`.
    ///
    /// Activity tracking is handled automatically - the caching layer creates
    /// the activity upfront and runs eval_fn under it on cache miss.
    ///
    /// Returns `(result, cache_hit)` where `cache_hit` indicates whether the
    /// result came from cache.
    ///
    /// # Type Parameters
    ///
    /// - `T`: The result type, must implement `Serialize` and `DeserializeOwned`
    pub async fn eval_typed<T, E, F, Fut>(
        &self,
        key: &EvalCacheKey,
        activity: &Activity,
        eval_fn: F,
    ) -> Result<(T, bool), Error<E>>
    where
        T: Serialize + DeserializeOwned,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        let run_eval = || async { eval_fn().await.map_err(Error::Eval) };

        let Some(service) = &self.service else {
            return Ok((run_eval().await?, false));
        };

        if let Some(json) = self.try_cache_hit(service, key, activity).await {
            let value = serde_json::from_str(&json).map_err(CacheError::from)?;
            return Ok((value, true));
        }

        let eval_start = SystemTime::now();
        let result = run_eval().await?;
        let inputs = self.eval_inputs.snapshot_inputs();
        let json = serde_json::to_string(&result).map_err(CacheError::from)?;
        self.finalize_store(service, key, &json, inputs, eval_start)
            .await;
        Ok((result, false))
    }
}

/// Returns true if any file in `inputs` has an on-disk mtime strictly newer
/// than `threshold`.
///
/// Re-stats each file rather than reading the snapshot's `modified_at`, which
/// is truncated to second precision; we want sub-second precision to catch
/// fast writes within the same wall-clock second as eval start.
async fn any_input_modified_after(inputs: &[Input], threshold: SystemTime) -> bool {
    let paths: Vec<PathBuf> = inputs
        .iter()
        .filter_map(|input| match input {
            Input::File(desc) => Some(desc.path.clone()),
            Input::Env(_) => None,
        })
        .collect();

    if paths.is_empty() {
        return false;
    }

    let result = tokio::task::spawn_blocking(move || {
        paths.iter().any(
            |path| match std::fs::metadata(path).and_then(|m| m.modified()) {
                Ok(mtime) => mtime > threshold,
                Err(_) => false,
            },
        )
    })
    .await;

    match result {
        Ok(modified) => modified,
        Err(e) => {
            // Without the stats we can't rule out a mid-eval write, and skipping
            // a store is cheaper than caching a stale result.
            trace!(error = %e, "task join error");
            true
        }
    }
}

// =============================================================================
// CachingEvalState Wrapper
// =============================================================================

/// Reason for bypassing the caching layer.
///
/// When accessing `EvalState` directly through `uncached()`, callers must
/// provide a reason. This documents legitimate bypass cases and helps
/// prevent accidental bypasses.
#[derive(Debug, Clone, Copy)]
pub enum UncachedReason {
    /// Lock file validation must check fresh state
    LockValidation,
    /// Interactive REPL has no meaningful caching
    Repl,
    /// Update operation explicitly modifies state
    Update,
    /// Search results are large/dynamic and not worth caching
    Search,
}

/// Wrapper around `EvalState` that enforces caching for all operations.
///
/// This wrapper prevents direct access to `EvalState` methods that could
/// bypass the caching layer. All evaluation paths must go through either:
/// - `eval_to_json()` for cached evaluation
/// - `uncached(reason)` for explicit bypass with documented justification
///
/// The wrapper stores a pre-computed hash of NixArgs for efficient cache
/// key generation during evaluation.
pub struct CachingEvalState<E> {
    /// The underlying eval state (private - not directly accessible)
    eval_state: E,
    /// The caching wrapper
    cached_eval: CachedEval,
    /// Pre-computed serialized NixArgs string for cache key generation
    nix_args_str: String,
}

impl<E> CachingEvalState<E> {
    /// Create a new caching eval state wrapper.
    ///
    /// # Arguments
    /// * `eval_state` - The underlying evaluation state to wrap
    /// * `cached_eval` - The caching service wrapper
    /// * `nix_args_str` - Pre-serialized NixArgs string for cache key generation
    pub fn new(eval_state: E, cached_eval: CachedEval, nix_args_str: String) -> Self {
        Self {
            eval_state,
            cached_eval,
            nix_args_str,
        }
    }

    /// Get a reference to the caching service.
    pub fn cached_eval(&self) -> &CachedEval {
        &self.cached_eval
    }

    /// Get the pre-computed NixArgs string for cache key generation.
    pub fn nix_args_str(&self) -> &str {
        &self.nix_args_str
    }

    /// Create a cache key for the given attribute name.
    pub fn cache_key(&self, attr_name: &str) -> crate::ffi_cache::EvalCacheKey {
        crate::ffi_cache::EvalCacheKey::from_nix_args_str(&self.nix_args_str, attr_name)
    }

    /// Get uncached access for operations that must bypass caching.
    ///
    /// This requires explicitly stating why caching is being bypassed,
    /// preventing accidental bypass of the caching layer.
    ///
    /// # Arguments
    /// * `reason` - Why caching is being bypassed (for documentation/logging)
    ///
    /// # Returns
    /// An `UncachedEvalState` that provides access to the underlying eval state.
    pub fn uncached(&self, reason: UncachedReason) -> UncachedEvalState<'_, E> {
        tracing::debug!(?reason, "bypassing eval cache");
        UncachedEvalState {
            eval_state: &self.eval_state,
            _reason: reason,
        }
    }

    /// Consume the wrapper and return the underlying eval state.
    ///
    /// This is useful when the wrapper is no longer needed and the
    /// eval state should be used directly.
    pub fn into_inner(self) -> E {
        self.eval_state
    }
}

/// Temporary uncached access to EvalState.
///
/// This is returned by `CachingEvalState::uncached()` and provides
/// limited access to the underlying EvalState for operations that
/// genuinely cannot be cached.
pub struct UncachedEvalState<'a, E> {
    eval_state: &'a E,
    _reason: UncachedReason,
}

impl<'a, E> UncachedEvalState<'a, E> {
    /// Get a reference to the underlying eval state.
    pub fn inner(&self) -> &E {
        self.eval_state
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval_inputs::FileInputDesc;
    use crate::ffi_cache::EvalCacheKey;
    use std::time::SystemTime;
    use tempfile::TempDir;

    fn evaluated_file_effect(bridge: &NixLogBridge, source: impl AsRef<str>) {
        bridge.process_eval_effect("evaluated-file", source.as_ref(), Some("uncached"));
    }

    #[test]
    fn test_caching_config_default() {
        let config = CachingConfig::default();
        assert!(!config.force_refresh);
        assert!(config.extra_watch_paths.is_empty());
        assert!(config.excluded_paths.is_empty());
    }

    #[sqlx::test]
    async fn test_cache_miss_then_hit(pool: SqlitePool) {
        let service = CachingEvalService::new(pool);
        let key = EvalCacheKey::from_test_string("(import /test {})", "config.shell");

        // First lookup should be a miss
        let result = service.get_cached(&key).await.unwrap();
        assert!(result.is_none());

        // Create a real temp file for the test
        let temp_dir = TempDir::new().unwrap();
        let temp_file = temp_dir.path().join("devenv.nix");
        std::fs::write(&temp_file, "{ }").unwrap();

        // Store a result with the real file
        let json_output = r#"{"shell":"/nix/store/abc-shell"}"#;
        let inputs = vec![Input::File(
            FileInputDesc::new(temp_file, SystemTime::now(), false).unwrap(),
        )];
        service.store(&key, json_output, inputs).await.unwrap();

        // Second lookup should be a hit
        let result = service.get_cached(&key).await.unwrap();
        assert!(result.is_some());
        let cached = result.unwrap();
        assert_eq!(cached.json_output, json_output);
    }

    #[sqlx::test]
    async fn test_force_refresh_bypasses_cache(pool: SqlitePool) {
        let config = CachingConfig {
            force_refresh: true,
            ..Default::default()
        };
        let service = CachingEvalService::with_config(pool, config);
        let key = EvalCacheKey::from_test_string("(import /test {})", "config.packages");

        // Store a result (no inputs needed for this test)
        let json_output = r#"["pkg1"]"#;
        service.store(&key, json_output, vec![]).await.unwrap();

        // Lookup should still be a miss due to force_refresh
        let result = service.get_cached(&key).await.unwrap();
        assert!(result.is_none());
    }

    #[sqlx::test]
    async fn test_cache_with_no_inputs(pool: SqlitePool) {
        let service = CachingEvalService::new(pool);
        let key = EvalCacheKey::from_test_string("(import /test {})", "config.simple");

        // Store with no inputs (simpler test case)
        let json_output = r#"{"value":42}"#;
        service.store(&key, json_output, vec![]).await.unwrap();

        // Should be able to retrieve
        let result = service.get_cached(&key).await.unwrap();
        assert!(result.is_some());
        assert_eq!(result.unwrap().json_output, json_output);
    }

    #[sqlx::test]
    async fn test_cache_update_replaces_previous(pool: SqlitePool) {
        let service = CachingEvalService::new(pool);
        let key = EvalCacheKey::from_test_string("(import /test {})", "config.test");

        // Store first result
        service.store(&key, r#"{"v":1}"#, vec![]).await.unwrap();

        // Store second result with same key
        service.store(&key, r#"{"v":2}"#, vec![]).await.unwrap();

        // Should get the second result
        let result = service.get_cached(&key).await.unwrap().unwrap();
        assert_eq!(result.json_output, r#"{"v":2}"#);
    }

    #[sqlx::test]
    async fn test_cache_invalidated_when_file_removed(pool: SqlitePool) {
        let service = CachingEvalService::new(pool);
        let key = EvalCacheKey::from_test_string("(import /test {})", "config.file");

        // Create a temp file
        let temp_dir = TempDir::new().unwrap();
        let temp_file = temp_dir.path().join("test.nix");
        std::fs::write(&temp_file, "original content").unwrap();

        // Store with the file as input
        let json_output = r#"{"result":"original"}"#;
        let inputs = vec![Input::File(
            FileInputDesc::new(temp_file.clone(), SystemTime::now(), false).unwrap(),
        )];
        service.store(&key, json_output, inputs).await.unwrap();

        // Cache should be valid
        let result = service.get_cached(&key).await.unwrap();
        assert!(result.is_some());

        // Remove the file
        std::fs::remove_file(&temp_file).unwrap();

        // Cache should now be invalid
        let result = service.get_cached(&key).await.unwrap();
        assert!(result.is_none());
    }

    #[sqlx::test]
    async fn test_cache_invalidated_when_file_content_changes(pool: SqlitePool) {
        let service = CachingEvalService::new(pool);
        let key = EvalCacheKey::from_test_string("(import /test {})", "config.readfile");

        // Create a temp file
        let temp_dir = TempDir::new().unwrap();
        let temp_file = temp_dir.path().join("data.txt");
        std::fs::write(&temp_file, "original content").unwrap();

        // Store with the file as input
        let json_output = r#"{"content":"original content"}"#;
        let inputs = vec![Input::File(
            FileInputDesc::new(temp_file.clone(), SystemTime::now(), false).unwrap(),
        )];
        service.store(&key, json_output, inputs).await.unwrap();

        // Cache should be valid
        let result = service.get_cached(&key).await.unwrap();
        assert!(result.is_some());

        // Modify file content
        std::fs::write(&temp_file, "modified content").unwrap();

        // Set mtime to ensure it's different
        let new_time = SystemTime::now() + std::time::Duration::from_secs(2);
        std::fs::File::open(&temp_file)
            .unwrap()
            .set_modified(new_time)
            .unwrap();

        // Cache should now be invalid due to content change
        let result = service.get_cached(&key).await.unwrap();
        assert!(result.is_none());
    }

    #[sqlx::test]
    async fn test_cache_valid_when_file_metadata_changes_but_content_unchanged(pool: SqlitePool) {
        let service = CachingEvalService::new(pool);
        let key = EvalCacheKey::from_test_string("(import /test {})", "config.metadata");

        // Create a temp file
        let temp_dir = TempDir::new().unwrap();
        let temp_file = temp_dir.path().join("stable.txt");
        std::fs::write(&temp_file, "stable content").unwrap();

        // Store with the file as input
        let json_output = r#"{"content":"stable content"}"#;
        let inputs = vec![Input::File(
            FileInputDesc::new(temp_file.clone(), SystemTime::now(), false).unwrap(),
        )];
        service.store(&key, json_output, inputs).await.unwrap();

        // Cache should be valid
        let result = service.get_cached(&key).await.unwrap();
        assert!(result.is_some());

        // Touch file (change mtime but not content)
        let new_time = SystemTime::now() + std::time::Duration::from_secs(2);
        std::fs::File::open(&temp_file)
            .unwrap()
            .set_modified(new_time)
            .unwrap();

        // Cache should still be valid (content hash unchanged)
        let result = service.get_cached(&key).await.unwrap();
        assert!(result.is_some());
    }

    #[sqlx::test]
    async fn test_cache_with_multiple_file_inputs(pool: SqlitePool) {
        let service = CachingEvalService::new(pool);
        let key = EvalCacheKey::from_test_string("(import /test {})", "config.complex");

        // Create multiple temp files
        let temp_dir = TempDir::new().unwrap();
        let file1 = temp_dir.path().join("config.json");
        let file2 = temp_dir.path().join("data.txt");
        std::fs::write(&file1, r#"{"version": "1.0"}"#).unwrap();
        std::fs::write(&file2, "important data").unwrap();

        // Store with multiple file inputs
        let json_output = r#"{"config":{"version":"1.0"},"data":"important data"}"#;
        let inputs = vec![
            Input::File(FileInputDesc::new(file1.clone(), SystemTime::now(), false).unwrap()),
            Input::File(FileInputDesc::new(file2.clone(), SystemTime::now(), false).unwrap()),
        ];
        service.store(&key, json_output, inputs).await.unwrap();

        // Cache should be valid
        let result = service.get_cached(&key).await.unwrap();
        assert!(result.is_some());

        // Modify only one file
        std::fs::write(&file1, r#"{"version": "2.0"}"#).unwrap();
        let new_time = SystemTime::now() + std::time::Duration::from_secs(2);
        std::fs::File::open(&file1)
            .unwrap()
            .set_modified(new_time)
            .unwrap();

        // Cache should be invalid
        let result = service.get_cached(&key).await.unwrap();
        assert!(result.is_none());
    }

    #[sqlx::test]
    async fn test_cache_with_env_input(pool: SqlitePool) {
        use crate::eval_inputs::EnvInputDesc;

        let service = CachingEvalService::new(pool);
        let key = EvalCacheKey::from_test_string("(import /test {})", "config.env");

        // Set an environment variable
        let env_name = "TEST_CACHE_ENV_VAR_12345";
        unsafe {
            std::env::set_var(env_name, "test_value");
        }

        // Store with env input
        let json_output = r#"{"env":"test_value"}"#;
        let inputs = vec![Input::Env(EnvInputDesc::new(env_name.to_string()).unwrap())];
        service.store(&key, json_output, inputs).await.unwrap();

        // Cache should be valid
        let result = service.get_cached(&key).await.unwrap();
        assert!(result.is_some());

        // Change env var
        unsafe {
            std::env::set_var(env_name, "changed_value");
        }

        // Cache should be invalid
        let result = service.get_cached(&key).await.unwrap();
        assert!(result.is_none());

        // Clean up
        unsafe {
            std::env::remove_var(env_name);
        }
    }

    #[sqlx::test]
    async fn test_cache_invalidated_when_env_removed(pool: SqlitePool) {
        use crate::eval_inputs::EnvInputDesc;

        let service = CachingEvalService::new(pool);
        let key = EvalCacheKey::from_test_string("(import /test {})", "config.envremove");

        // Set an environment variable
        let env_name = "TEST_CACHE_ENV_REMOVE_12345";
        unsafe {
            std::env::set_var(env_name, "value_to_remove");
        }

        // Store with env input
        let json_output = r#"{"env":"value_to_remove"}"#;
        let inputs = vec![Input::Env(EnvInputDesc::new(env_name.to_string()).unwrap())];
        service.store(&key, json_output, inputs).await.unwrap();

        // Cache should be valid
        let result = service.get_cached(&key).await.unwrap();
        assert!(result.is_some());

        // Remove env var
        unsafe {
            std::env::remove_var(env_name);
        }

        // Cache should be invalid
        let result = service.get_cached(&key).await.unwrap();
        assert!(result.is_none());
    }

    #[sqlx::test]
    async fn test_cache_with_mixed_file_and_env_inputs(pool: SqlitePool) {
        use crate::eval_inputs::EnvInputDesc;

        let service = CachingEvalService::new(pool);
        let key = EvalCacheKey::from_test_string("(import /test {})", "config.mixed");

        // Create file and set env var
        let temp_dir = TempDir::new().unwrap();
        let temp_file = temp_dir.path().join("mixed.txt");
        std::fs::write(&temp_file, "file content").unwrap();

        let env_name = "TEST_CACHE_MIXED_12345";
        unsafe {
            std::env::set_var(env_name, "env_value");
        }

        // Store with both file and env inputs
        let json_output = r#"{"file":"file content","env":"env_value"}"#;
        let inputs = vec![
            Input::File(FileInputDesc::new(temp_file.clone(), SystemTime::now(), false).unwrap()),
            Input::Env(EnvInputDesc::new(env_name.to_string()).unwrap()),
        ];
        service.store(&key, json_output, inputs).await.unwrap();

        // Cache should be valid
        let result = service.get_cached(&key).await.unwrap();
        assert!(result.is_some());

        // Change only the env var
        unsafe {
            std::env::set_var(env_name, "changed_env_value");
        }

        // Cache should be invalid
        let result = service.get_cached(&key).await.unwrap();
        assert!(result.is_none());

        // Clean up
        unsafe {
            std::env::remove_var(env_name);
        }
    }

    #[sqlx::test]
    async fn test_different_keys_have_separate_caches(pool: SqlitePool) {
        let service = CachingEvalService::new(pool);

        let key1 = EvalCacheKey::from_test_string("(import /test {})", "config.attr1");
        let key2 = EvalCacheKey::from_test_string("(import /test {})", "config.attr2");

        // Store different results for different keys
        service
            .store(&key1, r#"{"attr":"attr1"}"#, vec![])
            .await
            .unwrap();
        service
            .store(&key2, r#"{"attr":"attr2"}"#, vec![])
            .await
            .unwrap();

        // Each key should return its own cached result
        let result1 = service.get_cached(&key1).await.unwrap().unwrap();
        let result2 = service.get_cached(&key2).await.unwrap().unwrap();

        assert_eq!(result1.json_output, r#"{"attr":"attr1"}"#);
        assert_eq!(result2.json_output, r#"{"attr":"attr2"}"#);
    }

    #[sqlx::test]
    async fn test_cache_persistence_across_service_instances(pool: SqlitePool) {
        let key = EvalCacheKey::from_test_string("(import /test {})", "config.persist");

        // Create a temp file for the test
        let temp_dir = TempDir::new().unwrap();
        let temp_file = temp_dir.path().join("persist.txt");
        std::fs::write(&temp_file, "persistent content").unwrap();

        // First service instance stores the result
        {
            let service = CachingEvalService::new(pool.clone());
            let json_output = r#"{"persistent":true}"#;
            let inputs = vec![Input::File(
                FileInputDesc::new(temp_file.clone(), SystemTime::now(), false).unwrap(),
            )];
            service.store(&key, json_output, inputs).await.unwrap();
        }

        // Second service instance should find the cached result
        {
            let service = CachingEvalService::new(pool);
            let result = service.get_cached(&key).await.unwrap();
            assert!(result.is_some());
            assert_eq!(result.unwrap().json_output, r#"{"persistent":true}"#);
        }
    }

    #[sqlx::test]
    async fn test_replay_failure_invalidates_all_port_dependent_entries(pool: SqlitePool) {
        use std::sync::atomic::{AtomicBool, Ordering};

        let log_bridge = devenv_core::nix_log_bridge::NixLogBridge::new();

        // Create a port allocator and register it as an eval resource.
        let allocator = Arc::new(devenv_core::ports::PortAllocator::new());
        allocator.set_enabled(true);
        let mut resources = EvalResourceRegistry::new();
        resources.register(allocator.clone());
        let resources = Arc::new(resources);

        // Track whether the invalidation callback fires
        let callback_fired = Arc::new(AtomicBool::new(false));
        let callback_flag = callback_fired.clone();

        // Build CachedEval with caching, resources, and callback
        let service = CachingEvalService::new(pool.clone());
        let config = CachingConfig::default();
        let cached_eval = CachedEval::with_cache(service, log_bridge, config)
            .with_resources(resources)
            .with_on_cached_state_invalidation(Arc::new(move || {
                callback_flag.store(true, Ordering::Release);
            }));

        // Manually insert two cache entries with resource specs (ports).
        // Entry 1: "config.processes" with port 50300
        let key1 = EvalCacheKey::from_test_string("(import /test {})", "config.processes");
        let service = cached_eval.service().unwrap();
        let eval_id1 = service
            .store(&key1, r#"{"port":50300}"#, vec![])
            .await
            .unwrap();
        db::insert_resource_specs(
            &service.pool(),
            eval_id1,
            &[crate::resource_manager::EvalResourceSpec {
                type_id: "ports".to_string(),
                data: serde_json::json!({
                    "allocations": [{
                        "process_name": "postgres",
                        "port_name": "default",
                        "base_port": 50300,
                        "allocated_port": 50300
                    }]
                }),
            }],
        )
        .await
        .unwrap();

        // Entry 2: "config.info" with port 50301
        let key2 = EvalCacheKey::from_test_string("(import /test {})", "config.info");
        let eval_id2 = service
            .store(&key2, r#"{"port":50301}"#, vec![])
            .await
            .unwrap();
        db::insert_resource_specs(
            &service.pool(),
            eval_id2,
            &[crate::resource_manager::EvalResourceSpec {
                type_id: "ports".to_string(),
                data: serde_json::json!({
                    "allocations": [{
                        "process_name": "redis",
                        "port_name": "default",
                        "base_port": 50301,
                        "allocated_port": 50301
                    }]
                }),
            }],
        )
        .await
        .unwrap();

        // Entry 3: no resource specs (should survive the purge)
        let key3 = EvalCacheKey::from_test_string("(import /test {})", "config.simple");
        service
            .store(&key3, r#"{"no_ports":true}"#, vec![])
            .await
            .unwrap();

        // Pre-occupy port 50300 so that replay of entry 1 will fail.
        // allocate() grabs a real TCP listener on the port.
        allocator
            .allocate("other_process", "blocker", 50300)
            .unwrap();

        // Now call eval() for key1. The cache hit will try to replay port 50300
        // for "postgres:default", but it is already held by "other_process:blocker",
        // so replay fails and handle_restore_failure should fire.
        let activity = devenv_activity::activity!(INFO, evaluate, "test");
        let (result, cache_hit) = cached_eval
            .eval(&key1, &activity, || async {
                Ok::<_, miette::Error>(r#"{"port":50302}"#.to_string())
            })
            .await
            .unwrap();

        // Should NOT be a cache hit (replay failed, fell through to eval_fn)
        assert!(!cache_hit);
        assert_eq!(result, r#"{"port":50302}"#);

        // The invalidation callback should have fired
        assert!(callback_fired.load(Ordering::Acquire));

        // key1 is re-stored by eval() after the fallback evaluation,
        // so it exists again with the new result from eval_fn.
        let key1_row = db::get_eval_by_key_hash(&pool, &key1.key_hash)
            .await
            .unwrap()
            .expect("key1 should be re-stored after re-evaluation");
        assert_eq!(key1_row.json_output, r#"{"port":50302}"#);

        // key2 was deleted by handle_restore_failure and never re-evaluated
        assert!(
            db::get_eval_by_key_hash(&pool, &key2.key_hash)
                .await
                .unwrap()
                .is_none()
        );

        // The entry without resource specs should still exist
        assert!(
            db::get_eval_by_key_hash(&pool, &key3.key_hash)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[sqlx::test]
    async fn cache_hit_restores_eval_inputs_and_change_re_evaluates(pool: SqlitePool) {
        use devenv_core::dotenv::load_dotenv_tracked;

        let root = TempDir::new().unwrap();
        let dotenv_path = root.path().join(".env");
        std::fs::write(&dotenv_path, "VALUE=before\n").unwrap();

        let inputs = EvalInputTracker::new();
        let cached_eval = CachedEval::with_cache_and_inputs(
            CachingEvalService::new(pool),
            NixLogBridge::new(),
            CachingConfig::default(),
            inputs.clone(),
        );
        let key = EvalCacheKey::from_test_string("(import /test {})", "config.dotenv");
        let activity = devenv_activity::activity!(INFO, evaluate, "test");

        let first_path = dotenv_path.clone();
        let first_inputs = inputs.clone();
        let (first, first_hit) = cached_eval
            .eval(&key, &activity, || async move {
                let values = load_dotenv_tracked(&[first_path], false, first_inputs.as_ref())?;
                Ok::<_, miette::Error>(values["VALUE"].clone())
            })
            .await
            .unwrap();
        assert_eq!(first, "before");
        assert!(!first_hit);

        inputs.clear();
        assert!(inputs.is_empty());
        let (second, second_hit) = cached_eval
            .eval(&key, &activity, || async {
                Ok::<_, miette::Error>("should not run".to_string())
            })
            .await
            .unwrap();
        assert_eq!(second, "before");
        assert!(second_hit);
        assert!(!inputs.is_empty(), "cache hit must restore tracked inputs");

        std::fs::write(&dotenv_path, "VALUE=after\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&dotenv_path)
            .unwrap()
            .set_modified(SystemTime::now() + std::time::Duration::from_secs(2))
            .unwrap();
        let changed_path = dotenv_path.clone();
        let changed_inputs = inputs.clone();
        let (third, third_hit) = cached_eval
            .eval(&key, &activity, || async move {
                let values = load_dotenv_tracked(&[changed_path], false, changed_inputs.as_ref())?;
                Ok::<_, miette::Error>(values["VALUE"].clone())
            })
            .await
            .unwrap();
        assert_eq!(third, "after");
        assert!(!third_hit);
    }

    #[sqlx::test]
    async fn dotenv_substitution_change_before_store_refuses_stale_cache(pool: SqlitePool) {
        use devenv_core::dotenv::load_dotenv_tracked;

        let root = TempDir::new().unwrap();
        let dotenv_path = root.path().join(".env");
        let env_name = format!("DEVENV_PRECISE_INPUT_{}", std::process::id());
        std::fs::write(&dotenv_path, format!("VALUE=${env_name}\n")).unwrap();
        // SAFETY: This test uses a process-unique variable that no other test reads.
        unsafe { std::env::set_var(&env_name, "before") };

        let inputs = EvalInputTracker::new();
        let cached_eval = CachedEval::with_cache_and_inputs(
            CachingEvalService::new(pool),
            NixLogBridge::new(),
            CachingConfig::default(),
            inputs.clone(),
        );
        let key = EvalCacheKey::from_test_string("(import /test {})", "config.dotenv.race");
        let activity = devenv_activity::activity!(INFO, evaluate, "test");

        let first_path = dotenv_path.clone();
        let first_inputs = inputs.clone();
        let changed_name = env_name.clone();
        let (first, first_hit) = cached_eval
            .eval(&key, &activity, || async move {
                let values = load_dotenv_tracked(&[first_path], true, first_inputs.as_ref())?;
                // SAFETY: See the process-unique variable note above.
                unsafe { std::env::set_var(changed_name, "after") };
                Ok::<_, miette::Error>(values["VALUE"].clone())
            })
            .await
            .unwrap();
        assert_eq!(first, "before");
        assert!(!first_hit);

        let second_path = dotenv_path.clone();
        let second_inputs = inputs.clone();
        let (second, second_hit) = cached_eval
            .eval(&key, &activity, || async move {
                let values = load_dotenv_tracked(&[second_path], true, second_inputs.as_ref())?;
                Ok::<_, miette::Error>(values["VALUE"].clone())
            })
            .await
            .unwrap();
        assert_eq!(second, "after");
        assert!(
            !second_hit,
            "the stale first result must not have been cached"
        );

        let (third, third_hit) = cached_eval
            .eval(&key, &activity, || async {
                Ok::<_, miette::Error>("should not run".to_owned())
            })
            .await
            .unwrap();
        assert_eq!(third, "after");
        assert!(third_hit);

        // SAFETY: Remove the process-unique variable created by this test.
        unsafe { std::env::remove_var(env_name) };
    }

    /// Regression for #2745: if `devenv.nix` is modified while evaluation is
    /// in flight, the recorded file hash describes the post-write contents
    /// while the result reflects the pre-write contents. Storing that pair
    /// would let a later lookup validate against the new hash and return the
    /// stale result, surfacing as missing tasks until the cache DB is wiped.
    #[sqlx::test]
    async fn test_input_modified_during_eval_skips_cache(pool: SqlitePool) {
        let temp_dir = TempDir::new().unwrap();
        let temp_file = temp_dir.path().join("devenv.nix");
        std::fs::write(&temp_file, "{}").unwrap();

        let log_bridge = devenv_core::nix_log_bridge::NixLogBridge::new();
        let service = CachingEvalService::new(pool.clone());
        let cached_eval =
            CachedEval::with_cache(service, log_bridge.clone(), CachingConfig::default());

        let key = EvalCacheKey::from_test_string("(import /test {})", "config.tasks");
        let activity = devenv_activity::activity!(INFO, evaluate, "test");

        let file_path = temp_file.clone();
        let bridge_for_closure = log_bridge.clone();
        cached_eval
            .eval(&key, &activity, || async {
                // Tell the tracker Nix evaluated this file.
                evaluated_file_effect(&bridge_for_closure, file_path.display().to_string());

                // Simulate a concurrent edit landing after eval_start by
                // pushing mtime to a value strictly greater than now. Using
                // an explicit future timestamp avoids any sleep in tests.
                let future = SystemTime::now() + std::time::Duration::from_secs(3600);
                std::fs::File::options()
                    .write(true)
                    .open(&file_path)
                    .unwrap()
                    .set_modified(future)
                    .unwrap();

                Ok::<_, miette::Error>(r#"{"stale":true}"#.to_string())
            })
            .await
            .unwrap();

        assert!(
            db::get_eval_by_key_hash(&pool, &key.key_hash)
                .await
                .unwrap()
                .is_none(),
            "cache must not store an entry when a tracked input was modified during evaluation"
        );
    }

    #[tokio::test]
    async fn test_any_input_modified_after_detects_post_threshold_mtime() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("f.txt");
        std::fs::write(&file_path, "x").unwrap();

        let threshold = SystemTime::now();
        let future = threshold + std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&file_path)
            .unwrap()
            .set_modified(future)
            .unwrap();

        let inputs = vec![Input::File(
            FileInputDesc::new(file_path, SystemTime::now(), false).unwrap(),
        )];
        assert!(any_input_modified_after(&inputs, threshold).await);
    }

    #[tokio::test]
    async fn test_any_input_modified_after_ignores_pre_threshold_mtime() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("f.txt");
        std::fs::write(&file_path, "x").unwrap();

        let past = SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&file_path)
            .unwrap()
            .set_modified(past)
            .unwrap();

        let inputs = vec![Input::File(
            FileInputDesc::new(file_path, SystemTime::now(), false).unwrap(),
        )];
        assert!(!any_input_modified_after(&inputs, SystemTime::now()).await);
    }

    /// The persistent `EvalInputTracker` should observe every op dispatched
    /// through the bridge, across multiple evaluation scopes, without any
    /// lifecycle management in between. This is the invariant that makes
    /// per-attr DB rows record the union of session-wide file inputs.
    #[test]
    fn test_input_tracker_accumulates_across_scopes() {
        use devenv_core::eval_op::EvalOp;
        let bridge = NixLogBridge::new();

        let tracker = EvalInputTracker::new();
        bridge.add_observer(tracker.clone());

        // First eval scope: bootstrap file
        evaluated_file_effect(&bridge, "/tmp/default.nix");

        assert_eq!(
            tracker.snapshot().len(),
            1,
            "tracker should see the first op"
        );

        // Second eval scope: imports a nested file.
        // No remove/re-add of observers in between — tracker is persistent.
        evaluated_file_effect(&bridge, "/tmp/nested/boop.nix");

        let ops = tracker.snapshot();
        assert_eq!(ops.len(), 2, "tracker should accumulate across scopes");
        assert!(
            ops.iter().any(|op| matches!(
                op,
                EvalOp::EvaluatedFile { source, .. } if source.ends_with("boop.nix")
            )),
            "tracker should contain the nested file"
        );

        // Reload: clear without losing the observer registration.
        tracker.clear();
        assert!(tracker.is_empty());

        // Third eval scope after "reload": fresh set, still observed.
        evaluated_file_effect(&bridge, "/tmp/default.nix");
        assert_eq!(tracker.snapshot().len(), 1);
    }

    async fn corrupt_cached_eval_index(db_path: &std::path::Path, pool: &SqlitePool) {
        use std::io::{Seek, SeekFrom, Write};

        sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(pool)
            .await
            .unwrap();

        let rootpage: i64 = sqlx::query_scalar(
            "SELECT rootpage FROM sqlite_master WHERE name = 'sqlite_autoindex_cached_eval_1'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert!(rootpage > 1, "expected non-header rootpage, got {rootpage}");

        let page_size: i64 = sqlx::query_scalar("PRAGMA page_size")
            .fetch_one(pool)
            .await
            .unwrap();

        pool.close().await;

        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(db_path)
            .unwrap();
        file.seek(SeekFrom::Start(((rootpage - 1) * page_size) as u64))
            .unwrap();
        file.write_all(&vec![0u8; page_size as usize]).unwrap();
        file.sync_all().unwrap();
    }

    #[tokio::test]
    async fn test_corrupt_eval_cache_recreates_on_get_cached_and_updates_shared_pool() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let db_path = temp_dir.path().join(crate::DB_FILENAME);

        let initial_db = devenv_cache_core::Database::new(db_path.clone(), &db::MIGRATIONS)
            .await
            .unwrap();
        let key = EvalCacheKey::from_test_string("(import /test {})", "config.shell");
        let initial_service = CachingEvalService::new(initial_db.pool().clone());
        initial_service
            .store(&key, r#"{"initial":true}"#, vec![])
            .await
            .unwrap();

        corrupt_cached_eval_index(&db_path, initial_db.pool()).await;

        // Reopen with Database::new — migrations still succeed because _sqlx_migrations is intact.
        let reopened_db = devenv_cache_core::Database::new(db_path.clone(), &db::MIGRATIONS)
            .await
            .unwrap();
        let shared_pool = Arc::new(std::sync::RwLock::new(reopened_db.pool().clone()));
        let service = CachingEvalService::with_shared_pool(
            shared_pool.clone(),
            db_path.clone(),
            CachingConfig::default(),
        );

        let (mut activity_rx, activity_handle) = devenv_activity::init();
        let _activity_guard = activity_handle.install();

        // get_cached detects SQLITE_CORRUPT, recreates the DB, and returns Ok(None).
        let lookup = service.get_cached(&key).await.unwrap();
        assert!(
            lookup.is_none(),
            "expected miss after recreating corrupt DB"
        );

        let db_path_str = db_path.display().to_string();
        let mut saw_warn = false;
        while let Ok(event) = activity_rx.try_recv() {
            if let devenv_activity::ActivityEvent::Message(msg) = event
                && msg.level == devenv_activity::ActivityLevel::Warn
                && msg.text.contains(&db_path_str)
            {
                saw_warn = true;
            }
        }
        assert!(
            saw_warn,
            "expected ActivityLevel::Warn message containing {db_path_str}"
        );

        // Subsequent store and get_cached succeed and hit the cache.
        service
            .store(&key, r#"{"repaired":true}"#, vec![])
            .await
            .unwrap();
        let hit = service
            .get_cached(&key)
            .await
            .unwrap()
            .expect("expected cache hit on recreated DB");
        assert_eq!(hit.json_output, r#"{"repaired":true}"#);

        // The shared pool handle seen by other components (e.g. file watcher) points to the healthy DB.
        let watcher_pool = shared_pool.read().unwrap().clone();
        let row = db::get_eval_by_key_hash(&watcher_pool, &key.key_hash)
            .await
            .unwrap()
            .expect("shared pool should see the newly stored row");
        assert_eq!(row.json_output, r#"{"repaired":true}"#);
    }

    #[tokio::test]
    async fn test_corrupt_eval_cache_recreates_on_store_with_force_refresh() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let db_path = temp_dir.path().join(crate::DB_FILENAME);

        let initial_db = devenv_cache_core::Database::new(db_path.clone(), &db::MIGRATIONS)
            .await
            .unwrap();
        let key = EvalCacheKey::from_test_string("(import /test {})", "config.shell");
        let initial_service = CachingEvalService::new(initial_db.pool().clone());
        initial_service
            .store(&key, r#"{"initial":true}"#, vec![])
            .await
            .unwrap();

        corrupt_cached_eval_index(&db_path, initial_db.pool()).await;

        let reopened_db = devenv_cache_core::Database::new(db_path.clone(), &db::MIGRATIONS)
            .await
            .unwrap();
        let shared_pool = Arc::new(std::sync::RwLock::new(reopened_db.pool().clone()));
        let refresh_config = CachingConfig {
            force_refresh: true,
            ..CachingConfig::default()
        };
        let service = CachingEvalService::with_shared_pool(
            shared_pool.clone(),
            db_path.clone(),
            refresh_config,
        );

        // force_refresh skips get_cached; store hits SQLITE_CORRUPT, recreates, and retries once.
        service
            .store(&key, r#"{"refreshed":true}"#, vec![])
            .await
            .unwrap();

        // A normal lookup on the shared pool now gets a cache hit.
        let normal_service =
            CachingEvalService::with_shared_pool(shared_pool, db_path, CachingConfig::default());
        let hit = normal_service
            .get_cached(&key)
            .await
            .unwrap()
            .expect("expected cache hit after --refresh-eval-cache repaired the DB");
        assert_eq!(hit.json_output, r#"{"refreshed":true}"#);
    }
}
