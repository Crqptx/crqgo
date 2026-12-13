//! Support for the `crqgo cache` status dashboard.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::GlobalContext;
use crate::compiler::layout::SharedStorageLayout;
use crate::compiler::shared_storage;
use crate::util::CargoResult;
use crate::workspace::Workspace;
use crate::workspace::global_cache_tracker::GlobalCacheTracker;

/// Default ages used for the status display (mirrors `GcOpts` defaults).
const STORAGE_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 3600);
const BUILD_DIR_MAX_AGE: Duration = Duration::from_secs(14 * 24 * 3600);

/// Snapshot of shared-storage, workspace target, and engine settings.
#[derive(Debug)]
pub struct CacheStatus {
    pub storage_root: PathBuf,
    pub storage_enabled: bool,
    pub objects_count: u64,
    pub objects_bytes: u64,
    pub live_bytes: u64,
    pub index_count: u64,
    pub manifests_count: u64,
    pub target_dir: Option<PathBuf>,
    pub target_bytes: u64,
    pub build_bytes: u64,
    pub incremental_bytes: u64,
    pub stale_unit_count: u64,
    pub stale_bytes: u64,
    pub ephemeral: bool,
    pub thin: bool,
    pub fine_grain_locking: bool,
    pub checksum_freshness: bool,
}

fn dir_file_stats(path: &Path) -> (u64, u64) {
    let mut count = 0u64;
    let mut bytes = 0u64;
    if path.is_dir() {
        for entry in walkdir::WalkDir::new(path).into_iter().flatten() {
            if entry.file_type().is_file() {
                count += 1;
                bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    (count, bytes)
}

/// Computes a status snapshot for `crqgo cache`.
pub fn cache_status(gctx: &GlobalContext, ws: Option<&Workspace<'_>>) -> CargoResult<CacheStatus> {
    let storage_root = gctx
        .cargo_home()
        .join("storage")
        .join(shared_storage::VERSION)
        .into_path_unlocked();
    let layout = SharedStorageLayout::new(&storage_root);

    let (objects_count, objects_bytes) = dir_file_stats(&layout.objects);
    let (index_count, _) = dir_file_stats(&layout.index);
    let (manifests_count, _) = dir_file_stats(&layout.build_index);

    // Live bytes: objects reachable from build manifests / index entries
    // used within the storage retention window.
    let mut live_bytes = 0u64;
    {
        let cutoff = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis().saturating_sub(STORAGE_MAX_AGE.as_millis()))
            .unwrap_or(0);
        let mut discarded = Vec::new();
        if let Ok(live) =
            GlobalCacheTracker::mark_shared_storage_objects(&layout, cutoff, &mut discarded)
        {
            for entry in walkdir::WalkDir::new(&layout.objects).into_iter().flatten() {
                if !entry.file_type().is_file() {
                    continue;
                }
                let path = entry.path();
                if let Ok(rel) = path.strip_prefix(&layout.objects) {
                    let hash: String = rel
                        .components()
                        .map(|c| c.as_os_str().to_string_lossy().into_owned())
                        .collect::<Vec<_>>()
                        .join("");
                    if hash.len() == 64 && live.contains(&hash) {
                        live_bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
                    }
                }
            }
        }
    }

    let (target_dir, target_bytes, build_bytes, incremental_bytes, stale_unit_count, stale_bytes) =
        match ws {
            Some(ws) => {
                let target_dir = ws.target_dir().into_path_unlocked();
                let mut total = 0u64;
                let mut build = 0u64;
                let mut incremental = 0u64;
                for entry in walkdir::WalkDir::new(&target_dir).into_iter().flatten() {
                    if !entry.file_type().is_file() {
                        continue;
                    }
                    let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
                    total += len;
                    let has_build = entry.path().components().any(|c| c.as_os_str() == "build");
                    let has_incremental = entry
                        .path()
                        .components()
                        .any(|c| c.as_os_str() == "incremental");
                    if has_build {
                        build += len;
                    }
                    if has_incremental {
                        incremental += len;
                    }
                }
                let build_dir = ws.build_dir().into_path_unlocked();
                let mut stale_paths = Vec::new();
                let _ = GlobalCacheTracker::get_build_dir_items_to_clean(
                    &build_dir,
                    BUILD_DIR_MAX_AGE,
                    &mut stale_paths,
                );
                let mut stale_bytes = 0u64;
                for p in &stale_paths {
                    for entry in walkdir::WalkDir::new(p).into_iter().flatten() {
                        if entry.file_type().is_file() {
                            stale_bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
                        }
                    }
                }
                (
                    Some(target_dir),
                    total,
                    build,
                    incremental,
                    stale_paths.len() as u64,
                    stale_bytes,
                )
            }
            None => (None, 0, 0, 0, 0, 0),
        };

    let ephemeral = match ws {
        Some(ws) => ws.is_ephemeral_build_dir(),
        None => gctx.build_config()?.ephemeral.unwrap_or(false),
    };

    Ok(CacheStatus {
        storage_root,
        storage_enabled: gctx.shared_storage_dir().is_some(),
        objects_count,
        objects_bytes,
        live_bytes,
        index_count,
        manifests_count,
        target_dir,
        target_bytes,
        build_bytes,
        incremental_bytes,
        stale_unit_count,
        stale_bytes,
        ephemeral,
        thin: gctx.build_config()?.thin.unwrap_or(true),
        fine_grain_locking: gctx.cli_unstable().fine_grain_locking_enabled(),
        checksum_freshness: gctx.cli_unstable().checksum_freshness_enabled(),
    })
}
