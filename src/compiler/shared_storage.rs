use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::bail;
use blake3::Hash;
use cargo_util::paths::{self, create_dir_all};
use serde::{Deserialize, Serialize};
use tracing::{debug, instrument, trace};

use crate::CargoResult;
use crate::compiler::layout::SharedStorageLayout;

pub const VERSION: &str = "v1";

pub struct SharedStorage {
    layout: SharedStorageLayout,
    /// Forces hardlinks instead of reflinks to make testing easier.
    /// Enabled when __CARGO_TEST_SHARED_STORAGE_FORCE_HARDLINK=1
    force_hardlink: bool,
}

impl SharedStorage {
    pub fn new(root: PathBuf, build_dir: &Path) -> CargoResult<Self> {
        create_dir_all(&root)?;

        if !is_same_filesystem(&root, build_dir).unwrap_or(false) {
            bail!("object storage and build-dir are on different file systems")
        }

        #[expect(
            clippy::disallowed_methods,
            reason = "testing only, no reason for config support"
        )]
        let force_hardlink =
            std::env::var_os("__CARGO_TEST_SHARED_STORAGE_FORCE_HARDLINK").is_some();

        Ok(Self {
            layout: SharedStorageLayout::new(&root),
            force_hardlink,
        })
    }

    /// Inserts (or deduplicates) every file in a unit's output directory,
    /// plus optionally the unit's translated dep-info and cached compiler
    /// output files from its fingerprint directory, into object storage.
    pub fn insert_or_dedup_unit(
        &self,
        out_dir: &Path,
        dep_info: Option<&Path>,
        output_cache: Option<&Path>,
    ) -> CargoResult<InsertedUnitOutput> {
        let mut objects = BTreeMap::new();
        for entry in walkdir::WalkDir::new(out_dir) {
            let Ok(entry) = entry else {
                continue;
            };
            if entry.file_type().is_file() {
                let hash = self
                    .insert_or_dedup_file(entry.path())?
                    .to_hex()
                    .to_string();
                trace!(path = ?entry.path(), hash, "inserted file into object storage");
                let path = entry.path().strip_prefix(out_dir)?.to_path_buf();
                objects.insert(path, hash);
            }
        }

        let buf = serde_json::to_vec(&UnitOutputEntry { objects })?;
        let unit_output_hash = blake3::hash(&buf).to_hex().to_string();
        let path = self.layout.object(&unit_output_hash);

        if !path.exists() {
            create_dir_all(&path.parent().unwrap())?;
            paths::write_atomic(path, buf)?;
        }

        let dep_info_hash = match dep_info {
            Some(path) if path.exists() => Some(self.insert_extra_file(path)?.to_hex().to_string()),
            _ => None,
        };
        let output_cache_hash = match output_cache {
            Some(path) if path.exists() => Some(self.insert_extra_file(path)?.to_hex().to_string()),
            _ => None,
        };

        Ok(InsertedUnitOutput {
            unit_output: unit_output_hash,
            dep_info: dep_info_hash,
            output_cache: output_cache_hash,
        })
    }

    /// Looks up a CAS index entry by its deterministic input key.
    pub fn lookup_cas(&self, key: &str) -> Option<CasIndexEntry> {
        let path = self.layout.index_entry(key);
        let contents = std::fs::read(&path).ok()?;
        match serde_json::from_slice(&contents) {
            Ok(entry) => Some(entry),
            Err(err) => {
                trace!(?err, key, "ignoring corrupt CAS index entry");
                None
            }
        }
    }

    /// Records the mapping from an input key to a unit's stored outputs.
    pub fn save_cas_index(&self, key: &str, entry: &CasIndexEntry) -> CargoResult<()> {
        let path = self.layout.index_entry(key);
        create_dir_all(path.parent().unwrap())?;
        let buf = serde_json::to_vec(entry)?;
        paths::write_atomic(path, buf)?;
        Ok(())
    }

    /// Whether every object referenced by a CAS index entry exists.
    pub fn cas_entry_complete(&self, entry: &CasIndexEntry) -> bool {
        if !self.unit_output_exists(&entry.unit_output) {
            return false;
        }
        if entry
            .dep_info
            .as_deref()
            .is_some_and(|h| !self.unit_output_exists(h))
        {
            return false;
        }
        if entry
            .output_cache
            .as_deref()
            .is_some_and(|h| !self.unit_output_exists(h))
        {
            return false;
        }
        // Materializing requires the file list, so the unit output object
        // must be readable and every file object it references must exist.
        // A dep-info object is required for a usable restore: freshness for
        // the restored unit is driven by it.
        if entry.dep_info.is_none() {
            return false;
        }
        match self.read_unit_output(&entry.unit_output) {
            Some(unit_output) => unit_output
                .objects
                .values()
                .all(|h| self.unit_output_exists(h)),
            None => false,
        }
    }

    /// Reads and parses a [`UnitOutputEntry`] object.
    pub fn read_unit_output(&self, hash: &str) -> Option<UnitOutputEntry> {
        let path = self.layout.object(hash);
        let contents = std::fs::read(path).ok()?;
        serde_json::from_slice(&contents).ok()
    }

    /// Restores a unit's outputs from a CAS index entry.
    ///
    /// Materializes every file in the unit output object into `out_dir`
    /// (which the caller must have wiped and recreated), restores the
    /// translated dep-info to `dep_info_dest`, and the cached compiler
    /// output to `output_cache_dest` when present.
    pub fn restore_unit_output(
        &self,
        entry: &CasIndexEntry,
        out_dir: &Path,
        dep_info_dest: &Path,
        output_cache_dest: &Path,
    ) -> CargoResult<()> {
        let unit_output = self
            .read_unit_output(&entry.unit_output)
            .ok_or_else(|| anyhow::anyhow!("missing CAS unit output {}", entry.unit_output))?;
        for (rel_path, hash) in &unit_output.objects {
            let dest = out_dir.join(rel_path);
            self.materialize_object(hash, &dest, true)?;
        }
        if let Some(dep_info_hash) = &entry.dep_info {
            // Fingerprint files are rewritten in place by later builds, so
            // they must never share an inode with the stored object.
            self.materialize_object(dep_info_hash, dep_info_dest, false)?;
        }
        if let Some(output_cache_hash) = &entry.output_cache {
            self.materialize_object(output_cache_hash, output_cache_dest, false)?;
        }
        Ok(())
    }

    /// Materializes the object with the given hash at `dest` via a staged
    /// reflink (preferred), hardlink (when allowed), or copy fallback,
    /// preserving permissions and timestamps from the object.
    fn materialize_object(&self, hash: &str, dest: &Path, allow_hardlink: bool) -> CargoResult<()> {
        let storage_path = self.layout.object(hash);
        let metadata = storage_path.metadata()?;
        if let Some(parent) = dest.parent() {
            create_dir_all(parent)?;
        }
        let staging_dir = tempfile::Builder::new()
            .prefix(".object")
            .tempdir_in(dest.parent().unwrap())?;
        let staged = staging_dir.path().join("artifact");
        let materialized =
            if !self.force_hardlink && reflink_copy::reflink(&storage_path, &staged).is_ok() {
                true
            } else if allow_hardlink && std::fs::hard_link(&storage_path, &staged).is_ok() {
                true
            } else {
                std::fs::copy(&storage_path, &staged).is_ok()
            };
        if !materialized {
            bail!("failed to materialize object {hash} to {}", dest.display());
        }
        // Verify the staged content hashes to the expected object name.
        // A corrupted or truncated object (disk damage, partial GC, or a
        // hardlinked local file mutated through the shared inode) must
        // fail the restore so the caller falls back to recompiling,
        // rather than silently materializing bad artifacts.
        {
            let actual = crate::compiler::shared_storage::hash(&staged)?
                .to_hex()
                .to_string();
            if actual != hash {
                debug!(
                    %hash,
                    %actual,
                    "CAS object failed integrity check, deleting corrupt object"
                );
                let _ = std::fs::remove_file(&storage_path);
                bail!("CAS object {hash} failed integrity check (actual {actual})");
            }
        }
        std::fs::set_permissions(&staged, metadata.permissions())?;
        let times = std::fs::FileTimes::new()
            .set_accessed(metadata.accessed()?)
            .set_modified(metadata.modified()?);
        std::fs::set_times(&staged, times)?;
        #[cfg(target_os = "linux")]
        ensure_no_writers(&staged)?;
        std::fs::rename(&staged, dest)?;
        Ok(())
    }

    pub fn save_build_outputs(&self, hashes: &BTreeSet<String>) -> CargoResult<()> {
        let manifest = BuildManifest {
            unit_outputs: hashes.clone(),
        };

        let output = serde_json::to_vec(&manifest)?;

        let mut hasher = blake3::Hasher::new();
        hasher.update(&output);
        let hash = hasher.finalize().to_hex().to_string();

        let path = self.layout.object(&hash);

        if !path.exists() {
            create_dir_all(path.parent().unwrap())?;
            paths::write_atomic(path, output)?;
        }

        let usage = self.layout.build_index_entry(&hash);
        create_dir_all(usage.parent().unwrap())?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis()
            .to_string();

        paths::write_atomic(usage, now.as_bytes())?;

        Ok(())
    }

    pub fn unit_output_exists(&self, hash: &str) -> bool {
        debug_assert_eq!(hash.len(), 64);
        return self.layout.object(hash).exists();
    }

    /// Whether the recorded unit output `hash` is fully present in object
    /// storage: the top-level [`UnitOutputEntry`] object must exist and be
    /// readable, and every member object it references must exist.
    /// Unlike [`Self::cas_entry_complete`] this does not require a dep-info
    /// object — the build manifest only protects the unit-output entry and
    /// its members, and a recorded output without dep-info is still a
    /// complete manifest entry (it just cannot be CAS-restored). Used to
    /// decide whether an early-cutoff replay may skip re-dedup: registering
    /// `hash` in the manifest is only safe when nothing it references is
    /// missing (a bare top-object existence check would let a dangling
    /// manifest pointer through if a member was evicted by GC).
    pub fn unit_output_complete(&self, hash: &str) -> bool {
        match self.read_unit_output(hash) {
            Some(entry) => entry.objects.values().all(|h| self.unit_output_exists(h)),
            None => false,
        }
    }

    /// Inserts or deduplicates a file already in object storage.
    ///
    /// This function will prefer reflink if available on the current filesystem but fallback to
    /// hardlinking.
    fn insert_or_dedup_file(&self, path: &Path) -> CargoResult<Hash> {
        let hash = hash(path)?;
        let storage_path = self.layout.object(&hash.to_hex());

        if !self.insert(path, &storage_path, true)? {
            self.dedup(path, &storage_path)?;
        }

        Ok(hash)
    }

    /// Inserts a file into object storage without deduplicating the local
    /// file in place. Used for fingerprint-directory files (translated
    /// dep-info, cached compiler output), which later builds rewrite in
    /// place: the local file must never share an inode with the stored
    /// object, so the reflink fallback is a copy rather than a hardlink.
    fn insert_extra_file(&self, path: &Path) -> CargoResult<Hash> {
        let hash = hash(path)?;
        let storage_path = self.layout.object(&hash.to_hex());
        self.insert(path, &storage_path, false)?;
        Ok(hash)
    }

    fn insert(
        &self,
        path: &Path,
        storage_path: &Path,
        hardlink_fallback: bool,
    ) -> CargoResult<bool> {
        if storage_path.try_exists()? {
            return Ok(false);
        }

        create_dir_all(&storage_path.parent().unwrap())?;
        create_dir_all(&self.layout.staging)?;

        // This logic is a bit subtle.
        // Reflinking is not atomic so we create a temp dir to create that file falling back to
        // hardlinking. Then regardless of whether we reflinked or hardlinked, we hard link that
        // file into the object storage so the insert is always atomic.
        //
        // Importantly, we do not use `std::fs::rename` to move the file in to the object storage as
        // that would overwrite the existing file if there was another process inserted before us.
        let staging_dir = tempfile::tempdir_in(&self.layout.staging)?;
        let staged = staging_dir.path().join("artifact");
        if !self.force_hardlink && reflink_copy::reflink(path, &staged).is_ok() {
            // Reflinked: the staged file shares extents copy-on-write, so
            // publishing it as the object is safe.
        } else if hardlink_fallback {
            std::fs::hard_link(path, &staged)?;
        } else {
            std::fs::copy(path, &staged)?;
        }
        #[cfg(target_os = "linux")]
        ensure_no_writers(&staged)?;

        match std::fs::hard_link(&staged, storage_path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => Ok(false),
            Err(err) => Err(err.into()),
        }
    }

    fn dedup(&self, path: &Path, storage_path: &Path) -> CargoResult<()> {
        let metadata = path.metadata()?;
        let staging_dir = tempfile::Builder::new()
            .prefix(".object")
            .tempdir_in(path.parent().unwrap())?;
        let staged = staging_dir.path().join("artifact");
        if !self.force_hardlink && reflink_copy::reflink(storage_path, &staged).is_ok() {
            // Reflink creates a different inode so things like mtimes are not preserved
            // automatically, which causes issues with rebuild detection.
            std::fs::set_permissions(&staged, metadata.permissions())?;
            let times = std::fs::FileTimes::new()
                .set_accessed(metadata.accessed()?)
                .set_modified(metadata.modified()?);
            std::fs::set_times(&staged, times)?;
        } else {
            std::fs::hard_link(storage_path, &staged)?;
        }
        #[cfg(target_os = "linux")]
        ensure_no_writers(&staged)?;

        // A pipelined rustc invocation may already be reading this .rmeta file.
        // Rename the staged file into place so existing readers keep reading the
        // original file. On Windows, an open handle can prevent replacement.
        // If that happens, the rename fails and the original file stays in place.
        std::fs::rename(&staged, path)?;

        Ok(())
    }
}

#[instrument]
fn hash(path: &Path) -> CargoResult<Hash> {
    let mut hasher = blake3::Hasher::new();
    let file = File::open(path)?;
    hasher.update_reader(file)?;
    Ok(hasher.finalize())
}

/// Errors if we cannot get a read lease to a file (ensuring no writers)
///
/// On Linux we need this to avoid concurrency issues when deduplicating with reflinks.
/// During reflinking, there is a brief window where we hold a write lease to the file.
/// If during this period, another worker fork's (say to spawn a rustc process) that process
/// will inhierit the writable fd. This is problematic as we cannot execute a file that has a
/// writable fd which breaks things like executing build scripts.
#[cfg(target_os = "linux")]
fn ensure_no_writers(path: &Path) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;

    let file = File::open(path)?;
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLEASE, libc::F_RDLCK) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLEASE, libc::F_UNLCK) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn is_same_filesystem(dir1: &Path, dir2: &Path) -> std::io::Result<bool> {
    #[expect(
        clippy::disallowed_methods,
        reason = "testing only, no reason for config support"
    )]
    if std::env::var_os("__CARGO_TEST_SHARED_STORAGE_DIFFERENT_FILESYSTEM").is_some() {
        return Ok(false);
    }

    cfg_select! {
        unix => {
            use std::os::unix::fs::MetadataExt;
            let meta1 = std::fs::metadata(dir1)?;
            let meta2 = std::fs::metadata(dir2)?;
            Ok(meta1.dev() == meta2.dev())
        }
        windows => {
            use std::fs::OpenOptions;
            use std::os::windows::fs::OpenOptionsExt;
            use std::os::windows::io::AsRawHandle;

            use windows_sys::Win32::Storage::FileSystem::{
                BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, GetFileInformationByHandle,
            };

            // FIXME: Ideally we use std if/when https://github.com/rust-lang/rust/issues/63010 is
            // stabilized
            fn volume_serial_number(path: &Path) -> std::io::Result<u32> {
                let file = OpenOptions::new()
                    .access_mode(0)
                    .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                    .open(path)?;
                let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
                if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(info.dwVolumeSerialNumber)
            }

            Ok(volume_serial_number(dir1)? == volume_serial_number(dir2)?)
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnitOutputEntry {
    pub objects: BTreeMap<PathBuf, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildManifest {
    pub unit_outputs: BTreeSet<String>,
}

/// Result of inserting a unit's outputs into shared object storage.
#[derive(Debug, Clone)]
pub struct InsertedUnitOutput {
    /// Hash of the [`UnitOutputEntry`] object describing `out/` files.
    pub unit_output: String,
    /// Hash of the translated dep-info object, if one was stored.
    pub dep_info: Option<String>,
    /// Hash of the cached compiler output object, if one was stored.
    pub output_cache: Option<String>,
}

/// A CAS index entry mapping a deterministic input key to stored outputs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CasIndexEntry {
    /// Hash of the [`UnitOutputEntry`] object describing `out/` files.
    pub unit_output: String,
    /// Hash of the translated dep-info object.
    pub dep_info: Option<String>,
    /// Hash of the cached compiler output object.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_cache: Option<String>,
}
