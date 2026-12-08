use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use devenv_activity::{Activity, ActivityInstrument, activity};
use devenv_core::store::{GcOptions, GcStats, Store};
use devenv_core::{NixSettings, StoreSettings};
use devenv_nix_backend::CNixStore;
use miette::{IntoDiagnostic, Result, WrapErr};
use tokio::fs;

use super::Devenv;

/// Garbage collect devenv environments using the Nix store.
pub async fn collect_garbage(nix_settings: &NixSettings) -> Result<GcStats> {
    let home_gc = devenv_core::paths::resolve_home()?.join("gc");
    let store_settings = StoreSettings::default();
    let _gc_registration = crate::backend::init_nix(nix_settings, &store_settings)?;
    let _logger = devenv_nix_backend::logger::setup_nix_logger()
        .wrap_err("Failed to set up activity logger")?;
    let store = CNixStore::new(crate::backend::open_store(&store_settings)?);
    gc_environments(&home_gc, &store).await
}

impl Devenv {
    /// Garbage collect devenv environments and store paths.
    /// Returns (paths_deleted, bytes_freed).
    pub async fn gc(&self) -> Result<(u64, u64)> {
        let stats = gc_environments(&self.devenv_home_gc, self.backend().store()).await?;
        Ok((stats.paths_deleted, stats.bytes_freed))
    }
}

async fn gc_environments(home_gc: &Path, store: &dyn Store) -> Result<GcStats> {
    let to_gc = {
        let activity = activity!(INFO, operation, "Scanning environment history");
        cleanup_symlinks(home_gc, &activity)
            .in_activity(&activity)
            .await?
    };

    let activity = activity!(INFO, operation, "Running garbage collection");
    store
        .collect_garbage(GcOptions {
            paths: Some(to_gc.into_iter().map(Into::into).collect()),
            max_freed: 0,
        })
        .in_activity(&activity)
        .await
}

async fn cleanup_symlinks(root: &Path, activity: &Activity) -> Result<Vec<PathBuf>> {
    use futures::StreamExt;
    use tokio_stream::wrappers::ReadDirStream;

    fs::create_dir_all(root)
        .await
        .into_diagnostic()
        .wrap_err_with(|| {
            format!(
                "Failed to create devenv GC roots directory: {}",
                root.display()
            )
        })?;
    let read_dir = fs::read_dir(root)
        .await
        .into_diagnostic()
        .wrap_err_with(|| {
            format!(
                "Failed to read devenv GC roots directory: {}",
                root.display()
            )
        })?;

    let paths: Vec<_> = ReadDirStream::new(read_dir)
        .filter_map(|e| async { e.ok() })
        .map(|e| e.path())
        .filter(|p| std::future::ready(p.is_symlink()))
        .collect()
        .await;
    let total = paths.len() as u64;
    let completed = AtomicU64::new(0);
    activity.progress(0, total, Some(&format!("checking {}", root.display())));

    let results: Vec<_> = futures::stream::iter(paths)
        .map(|path| async move {
            if !path.exists() {
                // Dangling symlink - delete it
                if fs::remove_file(&path).await.is_ok() {
                    (None, Some(path))
                } else {
                    (None, None)
                }
            } else {
                match fs::canonicalize(&path).await {
                    Ok(target) => (Some(target), None),
                    Err(_) => (None, None),
                }
            }
        })
        .buffer_unordered(100)
        .inspect(|_| {
            let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
            activity.progress(done, total, None);
        })
        .collect()
        .await;

    let mut to_gc = Vec::new();
    let mut removed_symlinks = Vec::new();
    for (target, removed) in results {
        if let Some(t) = target {
            to_gc.push(t);
        }
        if let Some(r) = removed {
            removed_symlinks.push(r);
        }
    }

    activity.progress(
        total,
        total,
        Some(&format!(
            "{} environments; removed {} stale links",
            to_gc.len(),
            removed_symlinks.len()
        )),
    );

    Ok(to_gc)
}
