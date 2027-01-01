// SPDX-License-Identifier: MPL-2.0
//! On-demand streaming `AssetReader` and `ClientStorage` shared across Retrom
//! CrySirror web cores. Directly mounts `ArchiveMount` providers (root-mounted
//! or bank-prefixed via [`AssetLayer::archive_at`]) over range-backed
//! `WebAssetReader` handles with zero full-pack buffering, respects active
//! `overlayRoots` priority while excluding `.retrom/` metadata, and bridges
//! virtual `Mount::Save` / `Mount::Cache` to the host `SaveStore`.
use crysirror_core::{
    Error, Result,
    path::{Mount, VfsPath},
    service::{
        AssetReader, ClientStorage, MemoryAssetReader, StorageMetadata, StorageWrite,
        StorageWriteState,
    },
    vfs::VfsProvider,
};
use crysirror_resource::ArchiveMount;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};

#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::*;

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(catch, js_name = retromReadAt)]
    fn js_read_at(file_id: u32, offset: f64, out: &mut [u8]) -> std::result::Result<u32, JsValue>;

    #[wasm_bindgen(js_name = retromIsRangeCached)]
    fn js_is_range_cached(file_id: u32, offset: f64, len: f64) -> bool;

    #[wasm_bindgen(js_name = retromPrefetchRange)]
    fn js_prefetch_range(file_id: u32, offset: f64, len: f64) -> js_sys::Promise;

    #[wasm_bindgen(js_name = retromSaveWrite)]
    fn js_save_write(path: &str, bytes: &[u8]);

    #[wasm_bindgen(js_name = retromSaveRemove)]
    fn js_save_remove(path: &str);
}

/// Register the browser worker's non-blocking range-prefetch JS externs
/// (`retromIsRangeCached`, `retromPrefetchRange`) with `crysirror_tasks` so
/// cooperative `wasm32` task pools await cold WAN fetches before running
/// synchronous asset jobs. Idempotent per worker.
#[cfg(target_arch = "wasm32")]
pub fn install_prefetch_hooks() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        crysirror_tasks::install_browser_prefetch_hooks(crysirror_tasks::BrowserPrefetchHooks {
            is_cached: Box::new(|file_id, offset, len| {
                js_is_range_cached(file_id, offset as f64, len as f64)
            }),
            prefetch: Box::new(|file_id, offset, len| {
                let promise = js_prefetch_range(file_id, offset as f64, len as f64);
                Box::pin(async move {
                    let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
                })
            }),
        });
    });
}

const MAX_SAVE_FILE_BYTES: usize = 32 * 1024 * 1024;
const MAX_SAVE_TOTAL_BYTES: usize = 64 * 1024 * 1024;
const MAX_SAVE_FILES: usize = 10_000;
const MAX_CACHE_TOTAL_BYTES: usize = 32 * 1024 * 1024;
const MAX_CACHE_FILES: usize = 4_096;

#[cfg(target_arch = "wasm32")]
struct SmallReadCache {
    offset: u64,
    data: Vec<u8>,
}

/// On-demand range-backed asset reader for browser files.
/// Reports `is_immutable() -> true` so CrySirror streams directly from the pack
/// without copying entire archives into WASM linear memory. Small sequential
/// reads share a 64 KiB read-ahead window to amortize WASM->JS crossings.
#[cfg(target_arch = "wasm32")]
pub struct WebAssetReader {
    file_id: u32,
    size: u64,
    cache: Mutex<SmallReadCache>,
}

#[cfg(target_arch = "wasm32")]
impl WebAssetReader {
    const SMALL_READ_THRESHOLD: usize = 16 * 1024;
    const CACHE_WINDOW_BYTES: usize = 64 * 1024;

    pub fn new(file_id: u32, size: u64) -> Self {
        Self {
            file_id,
            size,
            cache: Mutex::new(SmallReadCache {
                offset: 0,
                data: Vec::new(),
            }),
        }
    }
}

#[cfg(target_arch = "wasm32")]
impl AssetReader for WebAssetReader {
    fn is_immutable(&self) -> bool {
        true
    }

    fn backing_extent(&self) -> Option<(u32, u64, u64)> {
        Some((self.file_id, 0, self.size))
    }

    fn len(&self) -> Result<u64> {
        Ok(self.size)
    }

    fn read_at(&self, offset: u64, output: &mut [u8]) -> Result<usize> {
        if output.is_empty() || offset >= self.size {
            return Ok(0);
        }
        let avail = (self.size - offset).min(output.len() as u64) as usize;
        if avail == 0 {
            return Ok(0);
        }
        if avail <= Self::SMALL_READ_THRESHOLD {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            let end = offset + avail as u64;
            if offset >= cache.offset && end <= cache.offset + cache.data.len() as u64 {
                let start = (offset - cache.offset) as usize;
                output[..avail].copy_from_slice(&cache.data[start..start + avail]);
                return Ok(avail);
            }
            let fetch_len = (self.size - offset).min(Self::CACHE_WINDOW_BYTES as u64) as usize;
            cache.data.resize(fetch_len, 0);
            let read = js_read_at(self.file_id, offset as f64, &mut cache.data[..fetch_len])
                .map_err(|e| Error::Io(format!("retromReadAt failed: {e:?}")))?;
            let got = (read as usize).min(fetch_len);
            cache.data.truncate(got);
            cache.offset = offset;
            let copy = avail.min(got);
            output[..copy].copy_from_slice(&cache.data[..copy]);
            return Ok(copy);
        }
        let read = js_read_at(self.file_id, offset as f64, &mut output[..avail])
            .map_err(|e| Error::Io(format!("retromReadAt failed: {e:?}")))?;
        Ok((read as usize).min(avail))
    }
}

/// Entry in the host-supplied file table.
#[derive(Clone)]
pub struct HostFile {
    pub path: String,
    pub size: u64,
    pub reader: Arc<dyn AssetReader>,
}

/// Immutable host file index for detection and on-demand reading.
#[derive(Clone, Default)]
pub struct HostFileTable {
    files: Vec<HostFile>,
    by_lower: BTreeMap<String, usize>,
}

impl HostFileTable {
    pub fn new(files: Vec<HostFile>) -> Self {
        let mut by_lower = BTreeMap::new();
        for (idx, file) in files.iter().enumerate() {
            let norm = normalize_rel(&file.path);
            if !norm.is_empty() {
                by_lower.entry(norm.to_ascii_lowercase()).or_insert(idx);
            }
        }
        Self { files, by_lower }
    }

    pub fn files(&self) -> &[HostFile] {
        &self.files
    }

    pub fn get_ci(&self, path: &str) -> Option<&HostFile> {
        let norm = normalize_rel(path).to_ascii_lowercase();
        self.by_lower.get(&norm).map(|&idx| &self.files[idx])
    }
}

pub fn normalize_rel(raw: &str) -> String {
    raw.trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_matches('/')
        .to_owned()
}

pub fn is_retrom_metadata_path(path: &str) -> bool {
    path.replace('\\', "/")
        .split('/')
        .any(|seg| seg.eq_ignore_ascii_case(".retrom"))
}

pub fn strip_overlay_prefix<'a>(path: &'a str, overlay_root: &str) -> Option<&'a str> {
    let root = overlay_root.trim_matches('/');
    if root.is_empty() {
        return None;
    }
    let path_bytes = path.as_bytes();
    let root_bytes = root.as_bytes();
    if path_bytes.len() <= root_bytes.len() {
        return None;
    }
    if !path_bytes[..root_bytes.len()].eq_ignore_ascii_case(root_bytes) {
        return None;
    }
    if path_bytes[root_bytes.len()] != b'/' {
        return None;
    }
    Some(&path[root_bytes.len() + 1..])
}

/// Partition `table` into base files (excluding `.retrom/` metadata) and
/// per-overlay-root buckets (stripped relative paths), preserving strict
/// `.retrom/` isolation outside active overlay roots.
pub fn partition_host_files<'a>(
    table: &'a HostFileTable,
    overlay_roots: &[String],
) -> (Vec<&'a HostFile>, Vec<Vec<(String, HostFile)>>) {
    let mut base_files: Vec<&'a HostFile> = Vec::new();
    let mut overlay_buckets: Vec<Vec<(String, HostFile)>> = vec![Vec::new(); overlay_roots.len()];

    for file in table.files() {
        let norm = normalize_rel(&file.path);
        if norm.is_empty() {
            continue;
        }
        let mut matched_overlay = false;
        for (idx, root) in overlay_roots.iter().enumerate() {
            if let Some(stripped) = strip_overlay_prefix(&norm, root) {
                let rel = normalize_rel(stripped);
                if !rel.is_empty() {
                    overlay_buckets[idx].push((rel, file.clone()));
                }
                matched_overlay = true;
                break;
            }
        }
        if !matched_overlay && !is_retrom_metadata_path(&norm) {
            base_files.push(file);
        }
    }

    (base_files, overlay_buckets)
}

/// Layer in the asset resolution stack (checked from top/highest priority down).
pub enum AssetLayer {
    /// Virtual in-memory override (e.g. synthesized translation patch config).
    Virtual {
        files: BTreeMap<String, Arc<[u8]>>,
        by_lower: BTreeMap<String, String>,
    },
    /// Loose files (from an active overlay root or the base game directory).
    Loose {
        files: BTreeMap<String, HostFile>,
        by_lower: BTreeMap<String, String>,
    },
    /// Mounted archive (root-mounted when `mount_prefix` is empty, or mounted
    /// beneath `mount_prefix`, e.g. `nss/`, `system/`, `cg/` for N2System banks).
    Archive {
        source: String,
        mount_prefix: String,
        mount: Arc<ArchiveMount>,
        /// Maps lowercase logical path -> `(logical_original_case, archive_entry_path, uncompressed_size)`.
        by_lower: BTreeMap<String, (String, String, u64)>,
    },
}

fn has_dir_prefix_ci(path: &str, prefix: &str) -> bool {
    let p_bytes = path.as_bytes();
    let pre_bytes = prefix.as_bytes();
    p_bytes.len() > pre_bytes.len()
        && p_bytes[..pre_bytes.len()].eq_ignore_ascii_case(pre_bytes)
        && p_bytes[pre_bytes.len()] == b'/'
}

impl AssetLayer {
    pub fn virtual_files(entries: Vec<(String, Vec<u8>)>) -> Self {
        let mut files = BTreeMap::new();
        let mut by_lower = BTreeMap::new();
        for (path, data) in entries {
            let norm = normalize_rel(&path);
            if norm.is_empty() {
                continue;
            }
            by_lower.insert(norm.to_ascii_lowercase(), norm.clone());
            files.insert(norm, Arc::from(data));
        }
        Self::Virtual { files, by_lower }
    }

    pub fn loose(entries: Vec<(String, HostFile)>) -> Self {
        let mut files = BTreeMap::new();
        let mut by_lower = BTreeMap::new();
        for (logical, host) in entries {
            let norm = normalize_rel(&logical);
            if norm.is_empty() {
                continue;
            }
            by_lower.insert(norm.to_ascii_lowercase(), norm.clone());
            files.insert(norm, host);
        }
        Self::Loose { files, by_lower }
    }

    /// Mount an archive at VFS root (`mount_prefix = ""`).
    pub fn archive(source: String, mount: Arc<ArchiveMount>) -> Self {
        Self::archive_at(source, String::new(), mount, false)
    }

    /// Mount an archive beneath `mount_prefix` (e.g. `"nss"`, `"cg"`, `"sound"`).
    /// When `dedup_prefix` is `true`, entries that already begin with
    /// `{mount_prefix}/` (case-insensitive) are NOT double-prefixed.
    pub fn archive_at(
        source: String,
        mount_prefix: impl Into<String>,
        mount: Arc<ArchiveMount>,
        dedup_prefix: bool,
    ) -> Self {
        let raw_prefix = normalize_rel(&mount_prefix.into());
        let mount_prefix = if raw_prefix == "." {
            String::new()
        } else {
            raw_prefix
        };
        let mut by_lower = BTreeMap::new();
        for entry in mount.entries() {
            let entry_norm = normalize_rel(&entry.path);
            if entry_norm.is_empty() {
                continue;
            }
            let logical = if mount_prefix.is_empty() {
                entry_norm.clone()
            } else if dedup_prefix && has_dir_prefix_ci(&entry_norm, &mount_prefix) {
                format!("{mount_prefix}/{}", &entry_norm[mount_prefix.len() + 1..])
            } else {
                format!("{mount_prefix}/{entry_norm}")
            };
            by_lower
                .entry(logical.to_ascii_lowercase())
                .or_insert((logical, entry_norm, entry.size));
        }
        Self::Archive {
            source,
            mount_prefix,
            mount,
            by_lower,
        }
    }

    fn resolve_exact<'a>(&'a self, rel: &'a str) -> Option<&'a str> {
        match self {
            Self::Virtual { files, by_lower } => {
                if files.contains_key(rel) {
                    Some(rel)
                } else {
                    by_lower.get(&rel.to_ascii_lowercase()).map(String::as_str)
                }
            }
            Self::Loose { files, by_lower } => {
                if files.contains_key(rel) {
                    Some(rel)
                } else {
                    by_lower.get(&rel.to_ascii_lowercase()).map(String::as_str)
                }
            }
            Self::Archive {
                mount_prefix,
                mount,
                by_lower,
                ..
            } => {
                if mount_prefix.is_empty() && mount.exists(rel) {
                    Some(rel)
                } else {
                    by_lower
                        .get(&rel.to_ascii_lowercase())
                        .map(|(_, entry_path, _)| entry_path.as_str())
                }
            }
        }
    }

    fn open(&self, rel: &str) -> Result<Option<Arc<dyn AssetReader>>> {
        let Some(actual) = self.resolve_exact(rel) else {
            return Ok(None);
        };
        match self {
            Self::Virtual { files, .. } => Ok(files
                .get(actual)
                .map(|b| Arc::new(MemoryAssetReader(b.clone())) as Arc<dyn AssetReader>)),
            Self::Loose { files, .. } => Ok(files.get(actual).map(|h| h.reader.clone())),
            Self::Archive { mount, .. } => {
                let reader = mount
                    .open_entry(actual)
                    .map_err(|e| Error::Io(format!("{e:#}")))?;
                Ok(Some(reader))
            }
        }
    }

    fn read_bytes(&self, rel: &str) -> Result<Option<Vec<u8>>> {
        let Some(actual) = self.resolve_exact(rel) else {
            return Ok(None);
        };
        match self {
            Self::Virtual { files, .. } => Ok(files.get(actual).map(|b| b.to_vec())),
            Self::Loose { files, .. } => {
                let Some(host) = files.get(actual) else {
                    return Ok(None);
                };
                let bytes = crysirror_resource::read_all(host.reader.as_ref(), 256 * 1024 * 1024)
                    .map_err(|e| Error::Io(format!("{e:#}")))?;
                Ok(Some(bytes))
            }
            Self::Archive { mount, .. } => Ok(Some(mount.read(actual)?)),
        }
    }

    fn metadata(&self, rel: &str) -> Result<Option<StorageMetadata>> {
        match self {
            Self::Virtual { files, by_lower } => {
                let size = files
                    .get(rel)
                    .or_else(|| {
                        by_lower
                            .get(&rel.to_ascii_lowercase())
                            .and_then(|k| files.get(k))
                    })
                    .map(|b| b.len() as u64);
                if let Some(size) = size {
                    return Ok(Some(StorageMetadata {
                        is_directory: false,
                        size: Some(size),
                        created_ms: None,
                        modified_ms: None,
                        accessed_ms: None,
                    }));
                }
            }
            Self::Loose { files, by_lower } => {
                let size = files
                    .get(rel)
                    .or_else(|| {
                        by_lower
                            .get(&rel.to_ascii_lowercase())
                            .and_then(|k| files.get(k))
                    })
                    .map(|h| h.size);
                if let Some(size) = size {
                    return Ok(Some(StorageMetadata {
                        is_directory: false,
                        size: Some(size),
                        created_ms: None,
                        modified_ms: None,
                        accessed_ms: None,
                    }));
                }
            }
            Self::Archive {
                mount_prefix,
                mount,
                by_lower,
                ..
            } => {
                // Serve archive metadata strictly from the mounted TOC index
                // (`entry.size`) with zero `open_entry` / payload reads:
                // encrypted/compressed archives (`EntryPlan::Decode`, e.g. NPA)
                // decode the entire entry on `open_entry`, which would stream
                // gigabytes over HTTP range reads during `catalog()` walks.
                if let Some((_, _, size)) = by_lower.get(&rel.to_ascii_lowercase()) {
                    return Ok(Some(StorageMetadata {
                        is_directory: false,
                        size: Some(*size),
                        created_ms: None,
                        modified_ms: None,
                        accessed_ms: None,
                    }));
                }
                if mount_prefix.is_empty() && mount.exists(rel) {
                    return Ok(Some(StorageMetadata {
                        is_directory: false,
                        size: None,
                        created_ms: None,
                        modified_ms: None,
                        accessed_ms: None,
                    }));
                }
            }
        }
        // Check if it is a directory prefix in this layer.
        if rel.is_empty() {
            return Ok(Some(StorageMetadata {
                is_directory: true,
                size: None,
                created_ms: None,
                modified_ms: None,
                accessed_ms: None,
            }));
        }
        let prefix = format!("{}/", rel.to_ascii_lowercase());
        let is_dir = match self {
            Self::Virtual { by_lower, .. } | Self::Loose { by_lower, .. } => by_lower
                .range(prefix.clone()..)
                .next()
                .is_some_and(|(k, _)| k.starts_with(&prefix)),
            Self::Archive { by_lower, .. } => by_lower
                .range(prefix.clone()..)
                .next()
                .is_some_and(|(k, _)| k.starts_with(&prefix)),
        };
        Ok(is_dir.then_some(StorageMetadata {
            is_directory: true,
            size: None,
            created_ms: None,
            modified_ms: None,
            accessed_ms: None,
        }))
    }

    fn collect_dir(&self, dir: &str, out: &mut BTreeSet<String>) {
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            format!("{}/", dir.to_ascii_lowercase())
        };
        let push_child = |lower: &str, orig: &str, out: &mut BTreeSet<String>| {
            if let Some(rest_lower) = lower.strip_prefix(&prefix) {
                if rest_lower.is_empty() {
                    return;
                }
                let rest_orig = if prefix.is_empty() {
                    orig
                } else if orig.len() >= prefix.len() && orig.is_char_boundary(prefix.len()) {
                    &orig[prefix.len()..]
                } else {
                    rest_lower
                };
                if let Some(child) = rest_orig.split('/').next() {
                    if !child.is_empty() {
                        out.insert(child.to_owned());
                    }
                }
            }
        };
        match self {
            Self::Virtual { by_lower, .. } | Self::Loose { by_lower, .. } => {
                for (lower, orig) in by_lower
                    .range(prefix.clone()..)
                    .take_while(|(lower, _)| lower.starts_with(&prefix))
                {
                    push_child(lower, orig, out);
                }
            }
            Self::Archive { by_lower, .. } => {
                for (lower, (logical_orig, _, _)) in by_lower
                    .range(prefix.clone()..)
                    .take_while(|(lower, _)| lower.starts_with(&prefix))
                {
                    push_child(lower, logical_orig, out);
                }
            }
        }
    }
}

#[derive(Default)]
struct WritableStore {
    /// Lowercase normalized path -> bytes.
    files: BTreeMap<String, Arc<[u8]>>,
    /// Explicit empty directories created via `create_directory`.
    dirs: BTreeSet<String>,
    total_bytes: usize,
}

impl WritableStore {
    fn key(rel: &str) -> String {
        normalize_rel(rel).to_ascii_lowercase()
    }

    fn insert(
        &mut self,
        rel: &str,
        bytes: Arc<[u8]>,
        max_file: usize,
        max_total: usize,
        max_files: usize,
    ) -> Result<String> {
        let key = Self::key(rel);
        if key.is_empty() {
            return Err(Error::Invalid("empty writable path"));
        }
        if bytes.len() > max_file {
            return Err(Error::Limit("writable file size"));
        }
        let prev = self.files.get(&key).map_or(0, |b| b.len());
        let next_total = self
            .total_bytes
            .saturating_sub(prev)
            .checked_add(bytes.len())
            .ok_or(Error::Limit("writable total bytes"))?;
        if next_total > max_total {
            return Err(Error::Limit("writable total bytes"));
        }
        if !self.files.contains_key(&key) && self.files.len() >= max_files {
            return Err(Error::Limit("writable file count"));
        }
        self.total_bytes = next_total;
        self.files.insert(key.clone(), bytes);
        Ok(key)
    }

    fn remove(&mut self, rel: &str) -> Option<String> {
        let key = Self::key(rel);
        if let Some(old) = self.files.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(old.len());
            Some(key)
        } else {
            None
        }
    }

    fn get(&self, rel: &str) -> Option<&Arc<[u8]>> {
        self.files.get(&Self::key(rel))
    }

    fn has_dir(&self, rel: &str) -> bool {
        let key = Self::key(rel);
        if key.is_empty() {
            return true;
        }
        if self.dirs.contains(&key) {
            return true;
        }
        let prefix = format!("{key}/");
        self.files.keys().any(|k| k.starts_with(&prefix))
            || self.dirs.iter().any(|d| d.starts_with(&prefix))
    }

    fn list(&self, dir: &str) -> Vec<String> {
        let key = Self::key(dir);
        let prefix = if key.is_empty() {
            String::new()
        } else {
            format!("{key}/")
        };
        let mut out = BTreeSet::new();
        for k in self.files.keys().chain(self.dirs.iter()) {
            if let Some(rest) = k.strip_prefix(&prefix) {
                if let Some(child) = rest.split('/').next() {
                    if !child.is_empty() {
                        out.insert(child.to_owned());
                    }
                }
            }
        }
        out.into_iter().collect()
    }
}

struct ImmediateWrite;
impl StorageWrite for ImmediateWrite {
    fn poll(&mut self) -> Result<StorageWriteState> {
        Ok(StorageWriteState::Ready)
    }
}

pub type SaveHook = Arc<dyn Fn(&str, Option<&[u8]>) + Send + Sync>;

/// Unified capability storage shared across CrySirror web cores in the browser.
pub struct WebClientStorage {
    /// Ordered from HIGHEST priority (index 0) to LOWEST priority.
    layers: Vec<AssetLayer>,
    /// Explicitly retained asset bytes (`retain_asset_bytes`).
    retained: Mutex<BTreeMap<String, Arc<[u8]>>>,
    /// Virtual `Mount::Save` backed by host `SaveStore`.
    saves: Mutex<WritableStore>,
    /// Ephemeral `Mount::Cache`.
    cache: Mutex<WritableStore>,
    /// Optional native-test hook observing save writes/removals.
    save_hook: Option<SaveHook>,
}

impl WebClientStorage {
    pub fn new(
        layers: Vec<AssetLayer>,
        initial_saves: Vec<(String, Vec<u8>)>,
        save_hook: Option<SaveHook>,
    ) -> Result<Self> {
        let mut saves = WritableStore::default();
        for (path, bytes) in initial_saves {
            let norm = normalize_rel(&path);
            if norm.is_empty() {
                continue;
            }
            saves.insert(
                &norm,
                Arc::from(bytes),
                MAX_SAVE_FILE_BYTES,
                MAX_SAVE_TOTAL_BYTES,
                MAX_SAVE_FILES,
            )?;
        }
        Ok(Self {
            layers,
            retained: Mutex::new(BTreeMap::new()),
            saves: Mutex::new(saves),
            cache: Mutex::new(WritableStore::default()),
            save_hook,
        })
    }

    fn emit_save_write(&self, lower_key: &str, bytes: &[u8]) {
        #[cfg(target_arch = "wasm32")]
        {
            js_save_write(lower_key, bytes);
        }
        if let Some(hook) = &self.save_hook {
            hook(lower_key, Some(bytes));
        }
    }

    fn emit_save_remove(&self, lower_key: &str) {
        #[cfg(target_arch = "wasm32")]
        {
            js_save_remove(lower_key);
        }
        if let Some(hook) = &self.save_hook {
            hook(lower_key, None);
        }
    }

    fn writable_store(&self, mount: Mount) -> Result<&Mutex<WritableStore>> {
        match mount {
            Mount::Save => Ok(&self.saves),
            Mount::Cache => Ok(&self.cache),
            Mount::Asset => Err(Error::ReadOnly),
        }
    }

    fn write_internal(&self, path: &VfsPath, data: Arc<[u8]>, require_parent: bool) -> Result<()> {
        let mount = path.mount();
        let rel = path.relative();
        let store_mutex = self.writable_store(mount)?;
        let (max_file, max_total, max_files) = match mount {
            Mount::Save => (MAX_SAVE_FILE_BYTES, MAX_SAVE_TOTAL_BYTES, MAX_SAVE_FILES),
            Mount::Cache => (MAX_CACHE_TOTAL_BYTES, MAX_CACHE_TOTAL_BYTES, MAX_CACHE_FILES),
            Mount::Asset => return Err(Error::ReadOnly),
        };
        let key = {
            let mut store = store_mutex
                .lock()
                .map_err(|_| Error::Io("storage lock".into()))?;
            if require_parent {
                if let Some((parent, _)) = rel.rsplit_once('/') {
                    if !store.has_dir(parent) {
                        return Err(Error::NotFound);
                    }
                }
            }
            store.insert(rel, data.clone(), max_file, max_total, max_files)?
        };
        if mount == Mount::Save {
            self.emit_save_write(&key, &data);
        }
        Ok(())
    }

    /// Snapshot all current `Mount::Save` files (lowercase sorted keys).
    pub fn snapshot_saves(&self) -> BTreeMap<String, Vec<u8>> {
        self.saves
            .lock()
            .map(|s| {
                s.files
                    .iter()
                    .map(|(k, v)| (k.clone(), v.to_vec()))
                    .collect()
            })
            .unwrap_or_default()
    }
}

impl ClientStorage for WebClientStorage {
    fn retain_asset_bytes(
        &self,
        path: &VfsPath,
        bytes: Arc<[u8]>,
        max_resident: u64,
    ) -> Result<()> {
        if path.mount() != Mount::Asset {
            return Err(Error::ReadOnly);
        }
        let mut map = self
            .retained
            .lock()
            .map_err(|_| Error::Io("retained asset lock".into()))?;
        let key = path.relative().to_ascii_lowercase();
        let current: u64 = map
            .iter()
            .filter(|(k, _)| **k != key)
            .map(|(_, v)| v.len() as u64)
            .sum();
        if current.saturating_add(bytes.len() as u64) > max_resident {
            return Err(Error::Limit("retained asset bytes"));
        }
        map.insert(key, bytes);
        Ok(())
    }

    fn release_asset_bytes(&self, path: Option<&VfsPath>) -> Result<()> {
        let mut map = self
            .retained
            .lock()
            .map_err(|_| Error::Io("retained asset lock".into()))?;
        match path {
            Some(p) => {
                map.remove(&p.relative().to_ascii_lowercase());
            }
            None => map.clear(),
        }
        Ok(())
    }

    fn metadata(&self, mount: Mount, relative: &str) -> Result<Option<StorageMetadata>> {
        match mount {
            Mount::Asset => {
                let norm = normalize_rel(relative);
                let mut dir_meta = None;
                for layer in &self.layers {
                    if let Some(meta) = layer.metadata(&norm)? {
                        if !meta.is_directory {
                            return Ok(Some(meta));
                        }
                        if dir_meta.is_none() {
                            dir_meta = Some(meta);
                        }
                    }
                }
                Ok(dir_meta)
            }
            Mount::Save | Mount::Cache => {
                let store = self
                    .writable_store(mount)?
                    .lock()
                    .map_err(|_| Error::Io("storage lock".into()))?;
                if let Some(bytes) = store.get(relative) {
                    return Ok(Some(StorageMetadata {
                        is_directory: false,
                        size: Some(bytes.len() as u64),
                        created_ms: None,
                        modified_ms: None,
                        accessed_ms: None,
                    }));
                }
                if store.has_dir(relative) {
                    return Ok(Some(StorageMetadata {
                        is_directory: true,
                        size: None,
                        created_ms: None,
                        modified_ms: None,
                        accessed_ms: None,
                    }));
                }
                Ok(None)
            }
        }
    }

    fn read_only(&self, mount: Mount, _relative: &str) -> Result<bool> {
        Ok(mount == Mount::Asset)
    }

    fn read(&self, path: &VfsPath) -> Result<Vec<u8>> {
        match path.mount() {
            Mount::Asset => {
                let norm = normalize_rel(path.relative());
                if let Some(cached) = self
                    .retained
                    .lock()
                    .map_err(|_| Error::Io("retained lock".into()))?
                    .get(&norm.to_ascii_lowercase())
                    .cloned()
                {
                    return Ok(cached.to_vec());
                }
                for layer in &self.layers {
                    if let Some(bytes) = layer.read_bytes(&norm)? {
                        return Ok(bytes);
                    }
                }
                Err(Error::NotFound)
            }
            Mount::Save | Mount::Cache => {
                let store = self
                    .writable_store(path.mount())?
                    .lock()
                    .map_err(|_| Error::Io("storage lock".into()))?;
                store
                    .get(path.relative())
                    .map(|b| b.to_vec())
                    .ok_or(Error::NotFound)
            }
        }
    }

    fn open_asset(&self, path: &VfsPath) -> Result<Arc<dyn AssetReader>> {
        if path.mount() != Mount::Asset {
            return Err(Error::ReadOnly);
        }
        let norm = normalize_rel(path.relative());
        if let Some(cached) = self
            .retained
            .lock()
            .map_err(|_| Error::Io("retained lock".into()))?
            .get(&norm.to_ascii_lowercase())
            .cloned()
        {
            return Ok(Arc::new(MemoryAssetReader(cached)));
        }
        for layer in &self.layers {
            if let Some(reader) = layer.open(&norm)? {
                return Ok(reader);
            }
        }
        Err(Error::NotFound)
    }

    fn asset_backing_extent(&self, path: &VfsPath) -> Option<(u32, u64, u64)> {
        if path.mount() != Mount::Asset {
            return None;
        }
        let norm = normalize_rel(path.relative());
        if self
            .retained
            .lock()
            .is_ok_and(|m| m.contains_key(&norm.to_ascii_lowercase()))
        {
            return None;
        }
        for layer in &self.layers {
            if let Some(actual) = layer.resolve_exact(&norm) {
                return match layer {
                    AssetLayer::Virtual { .. } => None,
                    AssetLayer::Loose { files, .. } => {
                        files.get(actual).and_then(|h| h.reader.backing_extent())
                    }
                    AssetLayer::Archive { mount, .. } => mount.backing_extent(actual),
                };
            }
        }
        None
    }

    fn is_asset_range_cached(&self, path: &VfsPath, max_len: u64) -> bool {
        let Some((file_id, offset, len)) = self.asset_backing_extent(path) else {
            return true;
        };
        let check_len = len.min(max_len);
        if check_len == 0 {
            return true;
        }
        crysirror_tasks::is_range_cached(file_id, offset, check_len)
    }

    fn open_read(&self, path: &VfsPath) -> Result<Arc<dyn AssetReader>> {
        if path.mount() == Mount::Asset {
            return self.open_asset(path);
        }
        let store = self
            .writable_store(path.mount())?
            .lock()
            .map_err(|_| Error::Io("storage lock".into()))?;
        let bytes = store.get(path.relative()).cloned().ok_or(Error::NotFound)?;
        Ok(Arc::new(MemoryAssetReader(bytes)))
    }

    fn container_mount(&self, source: &str) -> Result<Option<String>> {
        let want = normalize_rel(source);
        for layer in &self.layers {
            if let AssetLayer::Archive {
                source: src,
                mount_prefix,
                ..
            } = layer
            {
                if src.eq_ignore_ascii_case(&want) {
                    return Ok(Some(mount_prefix.clone()));
                }
            }
        }
        Ok(None)
    }

    fn served_by_container(&self, path: &VfsPath) -> bool {
        self.serving_container(path).is_some()
    }

    fn serving_container(&self, path: &VfsPath) -> Option<(String, String)> {
        if path.mount() != Mount::Asset {
            return None;
        }
        let norm = normalize_rel(path.relative());
        for layer in &self.layers {
            if layer.resolve_exact(&norm).is_some() {
                return match layer {
                    AssetLayer::Archive {
                        source,
                        mount_prefix,
                        ..
                    } => Some((source.clone(), mount_prefix.clone())),
                    AssetLayer::Virtual { .. } | AssetLayer::Loose { .. } => None,
                };
            }
        }
        None
    }

    fn create_file_new(&self, path: &VfsPath) -> Result<bool> {
        let mount = path.mount();
        let store_mutex = self.writable_store(mount)?;
        let key = {
            let mut store = store_mutex
                .lock()
                .map_err(|_| Error::Io("storage lock".into()))?;
            if store.get(path.relative()).is_some() {
                return Ok(false);
            }
            store.insert(
                path.relative(),
                Arc::from(Vec::new()),
                MAX_SAVE_FILE_BYTES,
                MAX_SAVE_TOTAL_BYTES,
                MAX_SAVE_FILES,
            )?
        };
        if mount == Mount::Save {
            self.emit_save_write(&key, &[]);
        }
        Ok(true)
    }

    fn flush_file(&self, path: &VfsPath) -> Result<()> {
        let _ = self.writable_store(path.mount())?;
        Ok(())
    }

    fn begin_write_atomic(
        &self,
        path: &VfsPath,
        data: Arc<[u8]>,
    ) -> Result<Box<dyn StorageWrite>> {
        self.write_internal(path, data, false)?;
        Ok(Box::new(ImmediateWrite))
    }

    fn write_atomic(&self, path: &VfsPath, data: &[u8]) -> Result<()> {
        self.write_internal(path, Arc::from(data), false)
    }

    fn write_atomic_existing_parent(&self, path: &VfsPath, data: &[u8]) -> Result<()> {
        self.write_internal(path, Arc::from(data), true)
    }

    fn remove(&self, path: &VfsPath) -> Result<()> {
        let mount = path.mount();
        let store_mutex = self.writable_store(mount)?;
        let removed = {
            let mut store = store_mutex
                .lock()
                .map_err(|_| Error::Io("storage lock".into()))?;
            store.remove(path.relative())
        };
        if let Some(key) = removed {
            if mount == Mount::Save {
                self.emit_save_remove(&key);
            }
            Ok(())
        } else {
            Err(Error::NotFound)
        }
    }

    fn rename_no_replace(&self, source: &VfsPath, target: &VfsPath) -> Result<()> {
        if source.mount() != target.mount() || source.mount() == Mount::Asset {
            return Err(Error::ReadOnly);
        }
        let mount = source.mount();
        let store_mutex = self.writable_store(mount)?;
        let (old_key, new_key, bytes) = {
            let mut store = store_mutex
                .lock()
                .map_err(|_| Error::Io("storage lock".into()))?;
            if store.get(target.relative()).is_some() {
                return Err(Error::Invalid("rename target already exists"));
            }
            let data = store
                .get(source.relative())
                .cloned()
                .ok_or(Error::NotFound)?;
            let new_key = store.insert(
                target.relative(),
                data.clone(),
                MAX_SAVE_FILE_BYTES,
                MAX_SAVE_TOTAL_BYTES,
                MAX_SAVE_FILES,
            )?;
            let old_key = store.remove(source.relative());
            (old_key, new_key, data)
        };
        if mount == Mount::Save {
            self.emit_save_write(&new_key, &bytes);
            if let Some(old) = old_key {
                if old != new_key {
                    self.emit_save_remove(&old);
                }
            }
        }
        Ok(())
    }

    fn rename_replace(&self, source: &VfsPath, target: &VfsPath) -> Result<()> {
        if source.mount() != target.mount() || source.mount() == Mount::Asset {
            return Err(Error::ReadOnly);
        }
        let mount = source.mount();
        let store_mutex = self.writable_store(mount)?;
        let (old_key, new_key, bytes) = {
            let mut store = store_mutex
                .lock()
                .map_err(|_| Error::Io("storage lock".into()))?;
            let data = store
                .get(source.relative())
                .cloned()
                .ok_or(Error::NotFound)?;
            let new_key = store.insert(
                target.relative(),
                data.clone(),
                MAX_SAVE_FILE_BYTES,
                MAX_SAVE_TOTAL_BYTES,
                MAX_SAVE_FILES,
            )?;
            let old_key = store.remove(source.relative());
            (old_key, new_key, data)
        };
        if mount == Mount::Save {
            self.emit_save_write(&new_key, &bytes);
            if let Some(old) = old_key {
                if old != new_key {
                    self.emit_save_remove(&old);
                }
            }
        }
        Ok(())
    }

    fn create_directory(&self, path: &VfsPath) -> Result<()> {
        let store_mutex = self.writable_store(path.mount())?;
        let mut store = store_mutex
            .lock()
            .map_err(|_| Error::Io("storage lock".into()))?;
        let key = WritableStore::key(path.relative());
        if !key.is_empty() {
            store.dirs.insert(key);
        }
        Ok(())
    }

    fn remove_directory(&self, path: &VfsPath) -> Result<()> {
        let store_mutex = self.writable_store(path.mount())?;
        let mut store = store_mutex
            .lock()
            .map_err(|_| Error::Io("storage lock".into()))?;
        let key = WritableStore::key(path.relative());
        if !store.list(&key).is_empty() {
            return Err(Error::Invalid("directory not empty"));
        }
        store.dirs.remove(&key);
        Ok(())
    }

    fn list(&self, mount: Mount, dir: &str) -> Result<Vec<String>> {
        match mount {
            Mount::Asset => {
                let norm = normalize_rel(dir);
                let mut out = BTreeSet::new();
                for layer in &self.layers {
                    layer.collect_dir(&norm, &mut out);
                }
                Ok(out.into_iter().collect())
            }
            Mount::Save | Mount::Cache => {
                let store = self
                    .writable_store(mount)?
                    .lock()
                    .map_err(|_| Error::Io("storage lock".into()))?;
                Ok(store.list(dir))
            }
        }
    }

    fn exists(&self, path: &VfsPath) -> bool {
        match path.mount() {
            Mount::Asset => {
                let norm = normalize_rel(path.relative());
                if self
                    .retained
                    .lock()
                    .is_ok_and(|m| m.contains_key(&norm.to_ascii_lowercase()))
                {
                    return true;
                }
                self.layers.iter().any(|l| l.resolve_exact(&norm).is_some())
            }
            Mount::Save | Mount::Cache => self
                .writable_store(path.mount())
                .ok()
                .and_then(|m| m.lock().ok())
                .is_some_and(|s| s.get(path.relative()).is_some()),
        }
    }
}
