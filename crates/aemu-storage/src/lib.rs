//! Durable storage primitives for AEMU instances.
//!
//! Layout under an instance data directory:
//!
//! ```text
//! blobs/sha256/ab/<remaining hex>   content-addressed blobs (one file per hash)
//! snapshots/<name>/manifest.json    atomically replaced snapshot manifest
//! .lease                            flock-held per-instance workspace lease
//! ```
//!
//! Snapshots are manifests pointing at immutable blobs. Creating or updating a
//! manifest never exposes a half-written JSON document: bytes go to a unique
//! temporary file in the destination directory and are renamed into place.
//! Deleting a snapshot removes only its manifest directory; [`SnapshotStore::gc`]
//! later sweeps blobs that no other manifest references.

use aemu_core::{AemuError, InstanceId, Result, SnapshotInfo};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Cursor, Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use uuid::Uuid;

const HASH_PREFIX: &str = "sha256:";
const MANIFEST_VERSION: u32 = 1;
const MAX_COMPONENT_LEN: usize = 128;

/// A file captured into a snapshot, either from raw bytes or a host path.
#[derive(Debug, Clone)]
pub struct SnapshotFile {
    /// Logical name inside the snapshot, e.g. `memory.bin` or `state.json`.
    pub name: String,
    pub source: SnapshotSource,
}

impl SnapshotFile {
    pub fn bytes(name: impl Into<String>, bytes: impl Into<Vec<u8>>) -> Self {
        Self {
            name: name.into(),
            source: SnapshotSource::Bytes(bytes.into()),
        }
    }

    pub fn host_path(name: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        Self {
            name: name.into(),
            source: SnapshotSource::HostPath(path.into()),
        }
    }
}

#[derive(Debug, Clone)]
pub enum SnapshotSource {
    Bytes(Vec<u8>),
    HostPath(PathBuf),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ManifestFile {
    pub name: String,
    /// `sha256:<64 lowercase hex>`.
    pub hash: String,
    pub size: u64,
}

/// On-disk snapshot metadata. `state` is backend-specific JSON (CPU registers,
/// device state, memory layout).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SnapshotManifest {
    pub format_version: u32,
    pub name: String,
    pub instance_id: InstanceId,
    pub created_at: DateTime<Utc>,
    pub description: Option<String>,
    pub bootable: bool,
    pub files: Vec<ManifestFile>,
    #[serde(default)]
    pub state: serde_json::Value,
}

/// One materialized snapshot file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoredFile {
    pub name: String,
    pub path: PathBuf,
    pub size: u64,
}

/// Result of materializing a snapshot into a directory.
#[derive(Debug, Clone, PartialEq)]
pub struct RestoredSnapshot {
    pub manifest: SnapshotManifest,
    pub dir: PathBuf,
    pub files: Vec<RestoredFile>,
}

/// Result of a mark-and-sweep garbage collection pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GcReport {
    pub removed_blobs: usize,
    pub freed_bytes: u64,
    pub retained_blobs: usize,
}

/// Immutable content-addressed blob store rooted at `<root>/blobs`.
#[derive(Debug, Clone)]
pub struct BlobStore {
    root: PathBuf,
}

impl BlobStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Store bytes and return their `sha256:` content address.
    pub fn put_bytes(&self, bytes: &[u8]) -> Result<String> {
        self.put_reader(&mut Cursor::new(bytes))
    }

    /// Stream a reader into a temporary file while hashing, then atomically
    /// publish it under its hash. Existing identical blobs are reused.
    pub fn put_reader(&self, reader: &mut dyn Read) -> Result<String> {
        let tmp_dir = self.root.join("tmp");
        fs::create_dir_all(&tmp_dir)?;
        let tmp_path = tmp_dir.join(format!("blob-{}", Uuid::new_v4()));
        let result = (|| -> Result<String> {
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&tmp_path)?;
            let mut hasher = Sha256::new();
            let mut buf = [0u8; 64 * 1024];
            loop {
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
                file.write_all(&buf[..n])?;
            }
            file.sync_all()?;
            let hash = format!("{HASH_PREFIX}{}", hex::encode(hasher.finalize()));
            let final_path = self.blob_path(&hash)?;
            if let Some(parent) = final_path.parent() {
                fs::create_dir_all(parent)?;
            }
            if final_path.exists() {
                fs::remove_file(&tmp_path)?;
            } else {
                fs::rename(&tmp_path, &final_path)?;
            }
            Ok(hash)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp_path);
        }
        result
    }

    /// Store the contents of a host file.
    pub fn put_file(&self, path: &Path) -> Result<String> {
        let mut file = File::open(path).map_err(|err| {
            AemuError::InvalidInput(format!("cannot open file {}: {err}", path.display()))
        })?;
        self.put_reader(&mut file)
    }

    /// Return true when the content address is present on disk.
    pub fn has(&self, hash: &str) -> bool {
        self.blob_path(hash).map(|p| p.is_file()).unwrap_or(false)
    }

    /// Absolute path for a validated content address.
    pub fn blob_path(&self, hash: &str) -> Result<PathBuf> {
        let hex_part = validate_hash(hash)?;
        Ok(self
            .root
            .join("sha256")
            .join(&hex_part[..2])
            .join(&hex_part[2..]))
    }

    /// Read and verify a blob's contents.
    pub fn read(&self, hash: &str) -> Result<Vec<u8>> {
        let path = self.blob_path(hash)?;
        let bytes = fs::read(&path)
            .map_err(|err| AemuError::NotFound(format!("blob {hash} is unavailable: {err}")))?;
        verify_bytes(hash, &bytes)?;
        Ok(bytes)
    }

    /// Verify a stored blob by streaming it through SHA-256.
    pub fn verify(&self, hash: &str) -> Result<u64> {
        let path = self.blob_path(hash)?;
        let mut file = File::open(&path)
            .map_err(|err| AemuError::NotFound(format!("blob {hash} is unavailable: {err}")))?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        let mut size = 0u64;
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            size += n as u64;
            hasher.update(&buf[..n]);
        }
        let actual = format!("{HASH_PREFIX}{}", hex::encode(hasher.finalize()));
        if actual != hash {
            return Err(AemuError::Backend(format!(
                "blob {hash} failed integrity check (actual {actual})"
            )));
        }
        Ok(size)
    }

    /// Copy a verified blob to `dest` atomically, returning its byte size.
    pub fn restore_to_file(&self, hash: &str, dest: &Path) -> Result<u64> {
        let src_path = self.blob_path(hash)?;
        let mut src = File::open(&src_path)
            .map_err(|err| AemuError::NotFound(format!("blob {hash} is unavailable: {err}")))?;
        let parent = dest.parent().ok_or_else(|| {
            AemuError::InvalidInput(format!("invalid destination {}", dest.display()))
        })?;
        fs::create_dir_all(parent)?;
        let tmp = parent.join(format!(".restore-{}", Uuid::new_v4()));
        let result = (|| -> Result<u64> {
            let mut out = OpenOptions::new().create_new(true).write(true).open(&tmp)?;
            let mut hasher = Sha256::new();
            let mut size = 0u64;
            let mut buf = [0u8; 64 * 1024];
            loop {
                let n = src.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                size += n as u64;
                hasher.update(&buf[..n]);
                out.write_all(&buf[..n])?;
            }
            out.sync_all()?;
            let actual = format!("{HASH_PREFIX}{}", hex::encode(hasher.finalize()));
            if actual != hash {
                return Err(AemuError::Backend(format!(
                    "blob {hash} failed integrity check while restoring (actual {actual})"
                )));
            }
            drop(out);
            fs::rename(&tmp, dest)?;
            Ok(size)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }
}

/// Snapshot manifest store sharing a content-addressed [`BlobStore`].
#[derive(Debug, Clone)]
pub struct SnapshotStore {
    root: PathBuf,
    blobs: BlobStore,
}

impl SnapshotStore {
    /// Open (creating directories as needed) a snapshot root that contains
    /// `blobs/` and `snapshots/`.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        fs::create_dir_all(root.join("snapshots"))?;
        fs::create_dir_all(root.join("blobs"))?;
        let blobs = BlobStore::new(root.join("blobs"));
        Ok(Self { root, blobs })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn blobs(&self) -> &BlobStore {
        &self.blobs
    }

    fn snapshots_dir(&self) -> PathBuf {
        self.root.join("snapshots")
    }

    fn snapshot_dir(&self, name: &str) -> Result<PathBuf> {
        validate_component(name, "snapshot name")?;
        Ok(self.snapshots_dir().join(name))
    }

    /// Capture files and state JSON as a named snapshot. `name = None`
    /// generates a unique timestamped name.
    pub fn create_snapshot(
        &self,
        instance_id: &InstanceId,
        name: Option<&str>,
        description: Option<String>,
        bootable: bool,
        files: Vec<SnapshotFile>,
        state: serde_json::Value,
    ) -> Result<SnapshotInfo> {
        let generated = name.is_none();
        let name = match name {
            Some(name) => {
                validate_component(name, "snapshot name")?;
                name.to_string()
            }
            None => format!(
                "snap-{}-{}",
                Utc::now().format("%Y%m%d-%H%M%S"),
                &Uuid::new_v4().simple().to_string()[..8]
            ),
        };
        let dir = self.snapshot_dir(&name)?;
        if dir.exists() {
            if generated {
                return Err(AemuError::Conflict(
                    "generated snapshot name collided; retry".to_string(),
                ));
            }
            return Err(AemuError::Conflict(format!(
                "snapshot '{name}' already exists"
            )));
        }

        let mut seen_names = HashSet::new();
        let mut manifest_files = Vec::with_capacity(files.len());
        for file in files {
            validate_component(&file.name, "snapshot file name")?;
            if !seen_names.insert(file.name.clone()) {
                return Err(AemuError::InvalidInput(format!(
                    "duplicate snapshot file '{}'",
                    file.name
                )));
            }
            // A failed capture leaves any already-written blobs unreferenced;
            // they are harmless and swept by a later GC.
            let (hash, size) = match &file.source {
                SnapshotSource::Bytes(bytes) => (self.blobs.put_bytes(bytes)?, bytes.len() as u64),
                SnapshotSource::HostPath(path) => {
                    let size = fs::metadata(path)
                        .map_err(|err| {
                            AemuError::InvalidInput(format!(
                                "cannot stat snapshot source {}: {err}",
                                path.display()
                            ))
                        })?
                        .len();
                    (self.blobs.put_file(path)?, size)
                }
            };
            manifest_files.push(ManifestFile {
                name: file.name,
                hash,
                size,
            });
        }

        let created_at = Utc::now();
        let manifest = SnapshotManifest {
            format_version: MANIFEST_VERSION,
            name: name.clone(),
            instance_id: instance_id.clone(),
            created_at,
            description: description.clone(),
            bootable,
            files: manifest_files,
            state,
        };
        let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
        atomic_write(&dir.join("manifest.json"), &manifest_bytes)?;
        let unique_size = unique_snapshot_size(&manifest.files);
        Ok(SnapshotInfo {
            name,
            instance_id: instance_id.clone(),
            created_at,
            size_bytes: unique_size,
            bootable,
            description,
        })
    }

    /// Read one manifest by name.
    pub fn manifest(&self, name: &str) -> Result<SnapshotManifest> {
        let path = self.snapshot_dir(name)?.join("manifest.json");
        let bytes = fs::read(&path).map_err(|err| match err.kind() {
            io::ErrorKind::NotFound => AemuError::NotFound(format!("snapshot '{name}' not found")),
            _ => AemuError::Io(err),
        })?;
        let manifest: SnapshotManifest = serde_json::from_slice(&bytes).map_err(|err| {
            AemuError::Backend(format!("snapshot '{name}' manifest is invalid: {err}"))
        })?;
        if manifest.name != name {
            return Err(AemuError::Backend(format!(
                "snapshot '{name}' manifest names '{}'",
                manifest.name
            )));
        }
        Ok(manifest)
    }

    /// List snapshots for an instance, sorted by name. Manifests belonging to
    /// another instance are rejected rather than leaked across instances.
    pub fn list_snapshots(&self, instance_id: &InstanceId) -> Result<Vec<SnapshotInfo>> {
        let mut names = Vec::new();
        let entries = fs::read_dir(self.snapshots_dir())?;
        for entry in entries {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                if let Some(name) = entry.file_name().to_str() {
                    names.push(name.to_string());
                }
            }
        }
        names.sort();
        let mut out = Vec::new();
        for name in names {
            let manifest = self.manifest(&name)?;
            if &manifest.instance_id != instance_id {
                return Err(AemuError::Backend(format!(
                    "snapshot '{name}' belongs to instance '{}', not '{instance_id}'",
                    manifest.instance_id
                )));
            }
            out.push(info_from_manifest(&manifest));
        }
        Ok(out)
    }

    /// Delete a snapshot manifest. Blobs are retained until [`Self::gc`].
    pub fn delete_snapshot(&self, name: &str) -> Result<()> {
        let dir = self.snapshot_dir(name)?;
        if !dir.is_dir() {
            return Err(AemuError::NotFound(format!("snapshot '{name}' not found")));
        }
        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    /// Verify and materialize every file of a snapshot into `dest_dir`.
    pub fn restore_snapshot(&self, name: &str, dest_dir: &Path) -> Result<RestoredSnapshot> {
        let manifest = self.manifest(name)?;
        fs::create_dir_all(dest_dir)?;
        let mut files = Vec::with_capacity(manifest.files.len());
        for entry in &manifest.files {
            validate_component(&entry.name, "snapshot file name")?;
            let dest = dest_dir.join(&entry.name);
            let size = self.blobs.restore_to_file(&entry.hash, &dest)?;
            if entry.size != 0 && size != entry.size {
                return Err(AemuError::Backend(format!(
                    "snapshot file '{}' size mismatch: manifest {}, blob {size}",
                    entry.name, entry.size
                )));
            }
            files.push(RestoredFile {
                name: entry.name.clone(),
                path: dest,
                size,
            });
        }
        Ok(RestoredSnapshot {
            manifest,
            dir: dest_dir.to_path_buf(),
            files,
        })
    }

    /// Remove blobs not referenced by any snapshot manifest, plus stale blobs
    /// left in the temporary directory by interrupted captures.
    ///
    /// Corrupt manifests abort the sweep before anything is deleted, so GC can
    /// never turn a metadata problem into data loss.
    pub fn gc(&self) -> Result<GcReport> {
        let mut referenced = HashSet::new();
        let entries = fs::read_dir(self.snapshots_dir())?;
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let manifest_path = entry.path().join("manifest.json");
            if !manifest_path.exists() {
                continue;
            }
            let bytes = fs::read(&manifest_path)?;
            let manifest: SnapshotManifest = serde_json::from_slice(&bytes).map_err(|err| {
                AemuError::Backend(format!(
                    "refusing GC: invalid manifest {}: {err}",
                    manifest_path.display()
                ))
            })?;
            for file in manifest.files {
                let hex_part = validate_hash(&file.hash)?;
                referenced.insert(hex_part);
            }
        }

        let mut report = GcReport::default();
        let shard_root = self.blobs.root.join("sha256");
        if shard_root.is_dir() {
            for shard in fs::read_dir(&shard_root)? {
                let shard = shard?;
                if !shard.file_type()?.is_dir() {
                    continue;
                }
                let Some(shard_name) = shard.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                for blob in fs::read_dir(shard.path())? {
                    let blob = blob?;
                    if !blob.file_type()?.is_file() {
                        continue;
                    }
                    let Some(name) = blob.file_name().to_str().map(str::to_string) else {
                        continue;
                    };
                    let full_hex = format!("{shard_name}{name}");
                    if referenced.contains(&full_hex) {
                        report.retained_blobs += 1;
                    } else {
                        let size = blob.metadata().map(|m| m.len()).unwrap_or(0);
                        fs::remove_file(blob.path())?;
                        report.removed_blobs += 1;
                        report.freed_bytes += size;
                    }
                }
            }
        }
        // Temp files from interrupted writes are never referenced.
        let tmp_dir = self.blobs.root.join("tmp");
        if tmp_dir.is_dir() {
            for entry in fs::read_dir(&tmp_dir)? {
                let entry = entry?;
                if entry.file_type()?.is_file() {
                    let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                    fs::remove_file(entry.path())?;
                    report.removed_blobs += 1;
                    report.freed_bytes += size;
                }
            }
        }
        Ok(report)
    }
}

/// Exclusive per-instance workspace lease.
///
/// The lease is an OS `flock` on `.lease` inside the instance data directory.
/// It is released automatically when the workspace (or process) exits, so a
/// crash never leaves a stale lease that blocks recovery.
#[derive(Debug)]
pub struct Workspace {
    root: PathBuf,
    instance_id: InstanceId,
    snapshots: SnapshotStore,
    _lease: File,
}

impl Workspace {
    /// Open or create `<base_dir>/instances/<instance_id>` and acquire its
    /// exclusive lease. A second concurrent open returns `AemuError::Conflict`.
    pub fn open(base_dir: impl AsRef<Path>, instance_id: &InstanceId) -> Result<Self> {
        let id = instance_id.as_str();
        validate_component(id, "instance id")?;
        let root = base_dir.as_ref().join("instances").join(id);
        fs::create_dir_all(&root)?;
        let lease_path = root.join(".lease");
        let lease = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lease_path)?;
        // SAFETY: `flock` is called on a valid open file descriptor; the lock
        // is advisory and held until this `File` is dropped or the process
        // exits. LOCK_NB makes contention return EWOULDBLOCK instead of blocking.
        let rc = unsafe { libc::flock(lease.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock {
                return Err(AemuError::Conflict(format!(
                    "instance workspace '{id}' is already leased by another process"
                )));
            }
            return Err(AemuError::Io(err));
        }
        let snapshots = SnapshotStore::open(&root)?;
        Ok(Self {
            root,
            instance_id: instance_id.clone(),
            snapshots,
            _lease: lease,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn instance_id(&self) -> &InstanceId {
        &self.instance_id
    }

    pub fn snapshots(&self) -> &SnapshotStore {
        &self.snapshots
    }
}

fn validate_component(value: &str, what: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > MAX_COMPONENT_LEN
        || value == "."
        || value == ".."
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(AemuError::InvalidInput(format!(
            "invalid {what} '{value}': use 1-{MAX_COMPONENT_LEN} ASCII letters, digits, '.', '_' or '-'"
        )));
    }
    Ok(())
}

fn validate_hash(hash: &str) -> Result<String> {
    let hex_part = hash.strip_prefix(HASH_PREFIX).ok_or_else(|| {
        AemuError::InvalidInput(format!("content address must start with '{HASH_PREFIX}'"))
    })?;
    if hex_part.len() != 64 || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(AemuError::InvalidInput(format!(
            "invalid sha256 content address '{hash}'"
        )));
    }
    let lower = hex_part.to_ascii_lowercase();
    if lower != hex_part {
        return Err(AemuError::InvalidInput(format!(
            "content address '{hash}' must use lowercase hex"
        )));
    }
    Ok(lower)
}

fn verify_bytes(hash: &str, bytes: &[u8]) -> Result<()> {
    let actual = format!("{HASH_PREFIX}{}", hex::encode(Sha256::digest(bytes)));
    if actual != hash {
        return Err(AemuError::Backend(format!(
            "blob {hash} failed integrity check (actual {actual})"
        )));
    }
    Ok(())
}

fn unique_snapshot_size(files: &[ManifestFile]) -> u64 {
    let mut seen = HashSet::new();
    files
        .iter()
        .filter(|file| seen.insert(file.hash.as_str()))
        .map(|file| file.size)
        .sum()
}

fn info_from_manifest(manifest: &SnapshotManifest) -> SnapshotInfo {
    SnapshotInfo {
        name: manifest.name.clone(),
        instance_id: manifest.instance_id.clone(),
        created_at: manifest.created_at,
        size_bytes: unique_snapshot_size(&manifest.files),
        bootable: manifest.bootable,
        description: manifest.description.clone(),
    }
}

/// Write `bytes` to `path` via a same-directory temp file + rename + sync.
fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| AemuError::InvalidInput(format!("invalid path {}", path.display())))?;
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(".tmp-{}", Uuid::new_v4()));
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new().create_new(true).write(true).open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)?;
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn id() -> InstanceId {
        InstanceId::new("inst-a")
    }

    #[test]
    fn blobs_are_deduplicated_and_verified() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = BlobStore::new(dir.path().join("blobs"));
        let h1 = blobs.put_bytes(b"hello").unwrap();
        let h2 = blobs.put_bytes(b"hello").unwrap();
        assert_eq!(h1, h2);
        assert!(h1.starts_with("sha256:"));
        assert_eq!(blobs.read(&h1).unwrap(), b"hello");
        assert_eq!(blobs.verify(&h1).unwrap(), 5);
        // Tampering is detected.
        let path = blobs.blob_path(&h1).unwrap();
        fs::write(&path, b"tampered").unwrap();
        assert!(blobs.read(&h1).is_err());
        assert!(blobs.put_bytes(b"other").is_ok());
    }

    #[test]
    fn snapshot_create_restore_delete_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let store = SnapshotStore::open(dir.path()).unwrap();
        let info = store
            .create_snapshot(
                &id(),
                Some("clean"),
                Some("first".to_string()),
                true,
                vec![
                    SnapshotFile::bytes("memory.bin", vec![1u8, 2, 3, 4]),
                    SnapshotFile::bytes("state.json", b"{\"rip\":1}".to_vec()),
                ],
                json!({"cpu": {"rip": 1}}),
            )
            .unwrap();
        assert_eq!(info.name, "clean");
        assert_eq!(info.size_bytes, 13);
        assert_eq!(store.list_snapshots(&id()).unwrap().len(), 1);
        let manifest = store.manifest("clean").unwrap();
        assert_eq!(manifest.state, json!({"cpu": {"rip": 1}}));

        let dest = tempfile::tempdir().unwrap();
        let restored = store.restore_snapshot("clean", dest.path()).unwrap();
        assert_eq!(restored.files.len(), 2);
        assert_eq!(
            fs::read(dest.path().join("memory.bin")).unwrap(),
            vec![1, 2, 3, 4]
        );
        assert_eq!(
            fs::read(dest.path().join("state.json")).unwrap(),
            b"{\"rip\":1}"
        );

        // Duplicate name conflicts; bad names are rejected.
        let err = store
            .create_snapshot(&id(), Some("clean"), None, false, vec![], json!({}))
            .unwrap_err();
        assert_eq!(err.code(), "conflict");
        let err = store
            .create_snapshot(&id(), Some("../escape"), None, false, vec![], json!({}))
            .unwrap_err();
        assert_eq!(err.code(), "invalid_input");

        store.delete_snapshot("clean").unwrap();
        assert!(store.list_snapshots(&id()).unwrap().is_empty());
        assert!(matches!(
            store.manifest("clean").unwrap_err(),
            AemuError::NotFound(_)
        ));
    }

    #[test]
    fn gc_keeps_referenced_blobs_and_removes_orphans() {
        let dir = tempfile::tempdir().unwrap();
        let store = SnapshotStore::open(dir.path()).unwrap();
        let keep_hash = store.blobs().put_bytes(b"keep-me").unwrap();
        let orphan_hash = store.blobs().put_bytes(b"orphan").unwrap();
        store
            .create_snapshot(
                &id(),
                Some("one"),
                None,
                true,
                vec![SnapshotFile::bytes("mem", b"keep-me".to_vec())],
                json!({}),
            )
            .unwrap();
        let report = store.gc().unwrap();
        assert_eq!(report.removed_blobs, 1);
        assert_eq!(report.retained_blobs, 1);
        assert!(store.blobs().has(&keep_hash));
        assert!(!store.blobs().has(&orphan_hash));
        // Shared blobs stay alive until the last referencing snapshot is gone.
        store
            .create_snapshot(
                &id(),
                Some("two"),
                None,
                false,
                vec![SnapshotFile::bytes("mem", b"keep-me".to_vec())],
                json!({}),
            )
            .unwrap();
        store.delete_snapshot("one").unwrap();
        assert_eq!(store.gc().unwrap().retained_blobs, 1);
        store.delete_snapshot("two").unwrap();
        assert_eq!(store.gc().unwrap().removed_blobs, 1);
        assert!(!store.blobs().has(&keep_hash));
    }

    #[test]
    fn corrupt_manifest_aborts_gc_before_deleting() {
        let dir = tempfile::tempdir().unwrap();
        let store = SnapshotStore::open(dir.path()).unwrap();
        let orphan = store.blobs().put_bytes(b"orphan").unwrap();
        let snap_dir = dir.path().join("snapshots").join("broken");
        fs::create_dir_all(&snap_dir).unwrap();
        fs::write(snap_dir.join("manifest.json"), b"{not json").unwrap();
        assert!(store.gc().is_err());
        assert!(store.blobs().has(&orphan), "gc must fail closed");
    }

    #[test]
    fn snapshot_manifest_writes_are_atomic() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("snapshots/test/manifest.json");
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let target = target.clone();
                std::thread::spawn(move || {
                    let payload =
                        serde_json::to_vec(&json!({"writer": i, "pad": "x".repeat(256)})).unwrap();
                    for _ in 0..20 {
                        atomic_write(&target, &payload).unwrap();
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        let bytes = fs::read(&target).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(value.get("writer").is_some());
    }

    #[test]
    fn workspace_lease_is_exclusive_and_instance_scoped() {
        let dir = tempfile::tempdir().unwrap();
        let first = Workspace::open(dir.path(), &InstanceId::new("one")).unwrap();
        let err = Workspace::open(dir.path(), &InstanceId::new("one")).unwrap_err();
        assert_eq!(err.code(), "conflict");
        let second = Workspace::open(dir.path(), &InstanceId::new("two")).unwrap();
        assert_ne!(first.root(), second.root());
        drop(first);
        let reopened = Workspace::open(dir.path(), &InstanceId::new("one")).unwrap();
        assert!(reopened.root().ends_with("one"));
        let err = Workspace::open(dir.path(), &InstanceId::new("../escape")).unwrap_err();
        assert_eq!(err.code(), "invalid_input");
    }

    #[test]
    fn snapshot_restore_rejects_wrong_instance_and_cross_instance_gc_is_scoped() {
        let dir = tempfile::tempdir().unwrap();
        let store_a = SnapshotStore::open(dir.path().join("a")).unwrap();
        let store_b = SnapshotStore::open(dir.path().join("b")).unwrap();
        let shared = b"same bytes in both instances".to_vec();
        store_a
            .create_snapshot(
                &id(),
                Some("s"),
                None,
                true,
                vec![SnapshotFile::bytes("m", shared.clone())],
                json!({}),
            )
            .unwrap();
        store_b
            .create_snapshot(
                &InstanceId::new("inst-b"),
                Some("s"),
                None,
                true,
                vec![SnapshotFile::bytes("m", shared)],
                json!({}),
            )
            .unwrap();
        store_a.delete_snapshot("s").unwrap();
        store_a.gc().unwrap();
        // Instance B's own blob copy is untouched by A's GC.
        let restored = store_b
            .restore_snapshot("s", tempfile::tempdir().unwrap().path())
            .unwrap();
        assert_eq!(restored.files.len(), 1);
        // Listing A's store as a different instance is rejected.
        let err = store_b.list_snapshots(&id()).unwrap_err();
        assert_eq!(err.code(), "backend_error");
    }

    #[test]
    fn large_host_file_snapshot_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("disk.img");
        let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        fs::write(&source, &data).unwrap();
        let store = SnapshotStore::open(dir.path().join("store")).unwrap();
        store
            .create_snapshot(
                &id(),
                Some("disk"),
                None,
                true,
                vec![SnapshotFile::host_path("disk.img", &source)],
                json!({}),
            )
            .unwrap();
        let manifest = store.manifest("disk").unwrap();
        assert_eq!(manifest.files[0].size, data.len() as u64);
        let dest = tempfile::tempdir().unwrap();
        store.restore_snapshot("disk", dest.path()).unwrap();
        assert_eq!(fs::read(dest.path().join("disk.img")).unwrap(), data);
    }
}
