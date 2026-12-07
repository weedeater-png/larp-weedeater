use std::collections::{BTreeSet, HashMap};
use std::fs::{File, OpenOptions};
use std::hash::{BuildHasherDefault, Hasher};
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

/// Default rotation threshold for each packfile data segment (512 MiB).
pub(super) const SEGMENT_MAX_BYTES: u64 = 512 << 20;

const BIN_MAGIC: &[u8; 16] = b"LARPPK01\0\0\0\0\0\0\0\0";
const BIN_HEADER: u64 = BIN_MAGIC.len() as u64;
const REC_MAGIC: &[u8; 4] = b"PKR1";
const REC_HEADER: usize = 32;
const RECORD_ALIGN: u64 = 16;

const IDX_MAGIC: &[u8; 8] = b"LARPIX01";
const IDX_HEADER: u64 = IDX_MAGIC.len() as u64;
const IDX_RECORD: usize = 40;

const WRITER_BUF_BYTES: usize = 64 * 1024;
const ZERO_PAD: [u8; RECORD_ALIGN as usize] = [0u8; RECORD_ALIGN as usize];

/// 32 lower-case hex digits decoded as 16 bytes; `None` for anything else.
pub(super) fn hex16(text: &str) -> Option<[u8; 16]> {
    let digits = text.as_bytes();
    if digits.len() != 32 {
        return None;
    }
    let nibble = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let mut bytes = [0u8; 16];
    for (byte, pair) in bytes.iter_mut().zip(digits.chunks_exact(2)) {
        *byte = (nibble(pair[0])? << 4) | nibble(pair[1])?;
    }
    Some(bytes)
}

#[derive(Default)]
struct KeyHasher(u64);

impl Hasher for KeyHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        if bytes.len() >= 16 {
            let a = u64::from_le_bytes(bytes[..8].try_into().unwrap_or_default());
            let b = u64::from_le_bytes(bytes[8..16].try_into().unwrap_or_default());
            self.0 ^= a ^ b.rotate_left(17);
        } else {
            for &byte in bytes {
                self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
            }
        }
    }
}

type IndexMap = HashMap<[u8; 16], BlobLoc, BuildHasherDefault<KeyHasher>>;

#[derive(Clone, Copy)]
struct BlobLoc {
    seg: u32,
    offset: u64,
    len: usize,
}

#[cfg(windows)]
mod mmap {
    use std::fs::File;
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use std::ptr::NonNull;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
        PAGE_READONLY, UnmapViewOfFile,
    };

    pub(super) struct SegmentMapping {
        mapping: HANDLE,
        view: MEMORY_MAPPED_VIEW_ADDRESS,
        ptr: NonNull<u8>,
        len: usize,
    }

    // SAFETY: `SegmentMapping` owns an immutable `PAGE_READONLY` / `FILE_MAP_READ`
    // mapping over `[0..len]`. Its bytes are never modified through this view,
    // and `Drop` unmaps only after all `Arc<SegmentMapping>` clones are gone.
    unsafe impl Send for SegmentMapping {}
    // SAFETY: as above.
    unsafe impl Sync for SegmentMapping {}

    impl SegmentMapping {
        pub(super) fn map(file: &File, len: u64) -> io::Result<Self> {
            let map_len = usize::try_from(len)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "segment exceeds usize"))?;
            if map_len == 0 {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "cannot map empty segment"));
            }
            let max_high = (len >> 32) as u32;
            let max_low = len as u32;
            // SAFETY: `file` stays open and valid for this call; `PAGE_READONLY`
            // creates an immutable view capped at `len` bytes.
            let mapping = unsafe {
                CreateFileMappingW(
                    file.as_raw_handle() as HANDLE,
                    std::ptr::null(),
                    PAGE_READONLY,
                    max_high,
                    max_low,
                    std::ptr::null(),
                )
            };
            if mapping.is_null() {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `mapping` is a valid read-only section covering at least `map_len` bytes.
            let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, map_len) };
            let Some(ptr) = NonNull::new(view.Value.cast::<u8>()) else {
                let err = io::Error::last_os_error();
                // SAFETY: `mapping` was just created and is non-null.
                unsafe {
                    let _ = CloseHandle(mapping);
                }
                return Err(err);
            };
            Ok(Self { mapping, view, ptr, len: map_len })
        }

        #[inline]
        pub(super) fn slice(&self, offset: u64, len: usize) -> Option<(*const u8, usize)> {
            let start = usize::try_from(offset).ok()?;
            let end = start.checked_add(len)?;
            if end <= self.len {
                // SAFETY: `start + len <= self.len`, strictly within the mapped region.
                Some((unsafe { self.ptr.as_ptr().add(start) }, len))
            } else {
                None
            }
        }
    }

    impl Drop for SegmentMapping {
        fn drop(&mut self) {
            // SAFETY: `self.view` and `self.mapping` were returned by `MapViewOfFile`
            // and `CreateFileMappingW`, and no slices into `self.view` outlive this `Arc`.
            unsafe {
                let _ = UnmapViewOfFile(self.view);
                let _ = CloseHandle(self.mapping);
            }
        }
    }
}

#[cfg(not(windows))]
mod mmap {
    use std::fs::File;
    use std::io;

    pub(super) struct SegmentMapping;

    impl SegmentMapping {
        pub(super) fn map(_file: &File, _len: u64) -> io::Result<Self> {
            Err(io::Error::new(io::ErrorKind::Unsupported, "mmap disabled on non-Windows"))
        }

        #[inline]
        pub(super) fn slice(&self, _offset: u64, _len: usize) -> Option<(*const u8, usize)> {
            None
        }
    }
}

/// Cached blob payload handed to pipeline creation without intermediate copies
/// when backed by a mapped packfile segment or `pending`.
pub(super) struct BlobData(BlobRepr);

enum BlobRepr {
    Mapped {
        _mapping: Arc<mmap::SegmentMapping>,
        ptr: *const u8,
        len: usize,
    },
    Shared(Arc<[u8]>),
    Owned(Vec<u8>),
}

// SAFETY: `BlobRepr::Mapped` only holds a read-only pointer into an `Arc<SegmentMapping>`
// (`Send + Sync`), keeping the mapped view alive until `BlobData` is dropped.
unsafe impl Send for BlobRepr {}
// SAFETY: as above.
unsafe impl Sync for BlobRepr {}

impl BlobData {
    #[inline]
    pub(super) fn shared(bytes: Arc<[u8]>) -> Self {
        Self(BlobRepr::Shared(bytes))
    }

    #[inline]
    pub(super) fn owned(bytes: Vec<u8>) -> Self {
        Self(BlobRepr::Owned(bytes))
    }

    #[cfg(test)]
    pub(super) fn is_mapped(&self) -> bool {
        matches!(self.0, BlobRepr::Mapped { .. })
    }
}

impl Deref for BlobData {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        match &self.0 {
            BlobRepr::Mapped { ptr, len, .. } => {
                // SAFETY: `_mapping` keeps the read-only view alive for at least `&self`,
                // and `SegmentMapping::slice` checked `[offset..offset + len]`.
                unsafe { std::slice::from_raw_parts(*ptr, *len) }
            }
            BlobRepr::Shared(arc) => arc,
            BlobRepr::Owned(vec) => vec,
        }
    }
}

struct SegmentReader {
    mapping: Option<Arc<mmap::SegmentMapping>>,
    mapped_len: u64,
    file: Arc<File>,
}

struct PackIndex {
    entries: IndexMap,
    segments: Vec<SegmentReader>,
}

struct ActiveSegment {
    seg_idx: u32,
    bin_writer: BufWriter<File>,
    idx_file: File,
    bin_len: u64,
    read_file: Arc<File>,
}

struct ResumeCandidate {
    file_id: u32,
    seg_idx: u32,
    bin_len: u64,
    idx_len: u64,
}

struct WriterState {
    active: Option<ActiveSegment>,
    resume: Option<ResumeCandidate>,
    next_file_id: u32,
}

pub(super) struct PackStore {
    dir: PathBuf,
    segment_max_bytes: u64,
    loose_shards: [u64; 4],
    index: RwLock<PackIndex>,
    writer: Mutex<WriterState>,
}

fn bin_path(dir: &Path, file_id: u32) -> PathBuf {
    dir.join(format!("pack-{file_id:04}.bin"))
}

fn idx_path(dir: &Path, file_id: u32) -> PathBuf {
    dir.join(format!("pack-{file_id:04}.idx"))
}

fn parse_pack_id(name: &str, ext: &str) -> Option<u32> {
    let rest = name.strip_prefix("pack-")?.strip_suffix(ext)?.strip_suffix('.')?;
    let id: u32 = rest.parse().ok()?;
    (format!("pack-{id:04}.{ext}") == name).then_some(id)
}

fn parse_hex_byte(name: &str) -> Option<u8> {
    let bytes = name.as_bytes();
    if bytes.len() != 2 {
        return None;
    }
    let nibble = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    Some((nibble(bytes[0])? << 4) | nibble(bytes[1])?)
}

fn idx_tag(key: &[u8; 16], blob_offset: u64, blob_len: u64) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325_u64 ^ 0x504B_4958_3031_5447_u64;
    for &b in key {
        h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    for b in blob_offset.to_le_bytes() {
        h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    for b in blob_len.to_le_bytes() {
        h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn align_up(len: u64) -> Option<u64> {
    len.checked_add(RECORD_ALIGN - 1).map(|v| v & !(RECORD_ALIGN - 1))
}

fn encode_rec_header(key: &[u8; 16], blob_len: u64) -> [u8; REC_HEADER] {
    let mut hdr = [0u8; REC_HEADER];
    hdr[..4].copy_from_slice(REC_MAGIC);
    hdr[8..24].copy_from_slice(key);
    hdr[24..32].copy_from_slice(&blob_len.to_le_bytes());
    hdr
}

fn encode_idx_record(key: &[u8; 16], blob_offset: u64, blob_len: u64) -> [u8; IDX_RECORD] {
    let mut rec = [0u8; IDX_RECORD];
    rec[..16].copy_from_slice(key);
    rec[16..24].copy_from_slice(&blob_offset.to_le_bytes());
    rec[24..32].copy_from_slice(&blob_len.to_le_bytes());
    rec[32..40].copy_from_slice(&idx_tag(key, blob_offset, blob_len).to_le_bytes());
    rec
}

#[cfg(windows)]
fn read_at(file: &File, mut out: &mut [u8], mut at: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !out.is_empty() {
        match file.seek_read(out, at) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
            Ok(n) => {
                out = &mut out[n..];
                at = at.saturating_add(n as u64);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(unix)]
fn read_at(file: &File, mut out: &mut [u8], mut at: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    while !out.is_empty() {
        match file.read_at(out, at) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
            Ok(n) => {
                out = &mut out[n..];
                at = at.saturating_add(n as u64);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

struct RecoveredSegment {
    records: Vec<([u8; 16], u64, usize)>,
    bin_len: u64,
    idx_len: u64,
    read_file: Arc<File>,
    mapping: Option<Arc<mmap::SegmentMapping>>,
    mapped_len: u64,
}

fn truncate_file(path: &Path, len: u64) -> io::Result<()> {
    let file = OpenOptions::new().write(true).open(path)?;
    file.set_len(len)
}

fn recover_segment(bin: &Path, idx: &Path) -> io::Result<Option<RecoveredSegment>> {
    let bin_file = match File::open(bin) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Ok(meta) = std::fs::metadata(idx)
                && meta.len() > 0
            {
                let _ = truncate_file(idx, 0);
            }
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    let bin_file_len = bin_file.metadata()?.len();
    if bin_file_len < BIN_HEADER {
        drop(bin_file);
        if bin_file_len > 0 {
            let _ = truncate_file(bin, 0);
        }
        if let Ok(meta) = std::fs::metadata(idx)
            && meta.len() > 0
        {
            let _ = truncate_file(idx, 0);
        }
        return Ok(None);
    }

    let mut bin_hdr = [0u8; BIN_MAGIC.len()];
    if read_at(&bin_file, &mut bin_hdr, 0).is_err() || &bin_hdr != BIN_MAGIC {
        tracing::warn!(path = %bin.display(), "pipeline blobs: ignoring packfile segment with invalid magic");
        return Ok(None);
    }

    let (idx_exists, idx_file_len, idx_bytes) = match std::fs::read(idx) {
        Ok(bytes) => (true, bytes.len() as u64, Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (false, 0, None),
        Err(e) => return Err(e),
    };

    let (mut valid_bin_len, mut valid_idx_len, mut records) = if let Some(idx_bytes) = idx_bytes
        && idx_bytes.len() >= IDX_HEADER as usize
        && &idx_bytes[..IDX_MAGIC.len()] == IDX_MAGIC
    {
        let mut valid_bin = BIN_HEADER;
        let mut valid_idx = IDX_HEADER;
        let mut parsed = Vec::with_capacity((idx_bytes.len() - IDX_HEADER as usize) / IDX_RECORD);
        for rec in idx_bytes[IDX_HEADER as usize..].chunks_exact(IDX_RECORD) {
            let key: [u8; 16] = rec[..16].try_into().unwrap_or_default();
            let blob_offset = u64::from_le_bytes(rec[16..24].try_into().unwrap_or_default());
            let blob_len = u64::from_le_bytes(rec[24..32].try_into().unwrap_or_default());
            let tag = u64::from_le_bytes(rec[32..40].try_into().unwrap_or_default());
            if tag != idx_tag(&key, blob_offset, blob_len) || blob_len == 0 {
                break;
            }
            let Some(expected_offset) = valid_bin.checked_add(REC_HEADER as u64) else {
                break;
            };
            if blob_offset != expected_offset {
                break;
            }
            let Some(padded) = align_up(blob_len) else {
                break;
            };
            let Some(next_bin_len) = blob_offset.checked_add(padded) else {
                break;
            };
            let Ok(len_usize) = usize::try_from(blob_len) else {
                break;
            };
            if next_bin_len > bin_file_len {
                break;
            }
            parsed.push((key, blob_offset, len_usize));
            valid_bin = next_bin_len;
            valid_idx += IDX_RECORD as u64;
        }
        (valid_bin, valid_idx, parsed)
    } else {
        // Missing, invalid, or torn index header: truncate any unindexed data back to the bin header.
        (BIN_HEADER, 0, Vec::new())
    };

    // Verify trailing committed record(s) in `bin_file` to catch out-of-order
    // zero-extension of the data segment on sudden power loss.
    while let Some(&(key, blob_offset, blob_len)) = records.last() {
        let rec_offset = blob_offset - REC_HEADER as u64;
        let mut rec_hdr = [0u8; REC_HEADER];
        let matches = read_at(&bin_file, &mut rec_hdr, rec_offset).is_ok()
            && &rec_hdr[..4] == REC_MAGIC
            && rec_hdr[8..24] == key
            && u64::from_le_bytes(rec_hdr[24..32].try_into().unwrap_or_default()) == blob_len as u64;
        if matches {
            break;
        }
        records.pop();
        valid_idx_len -= IDX_RECORD as u64;
        valid_bin_len = rec_offset;
    }

    let truncated_bin = valid_bin_len != bin_file_len;
    let truncated_idx = idx_exists && valid_idx_len != idx_file_len;
    drop(bin_file);

    if truncated_bin {
        tracing::warn!(
            path = %bin.display(),
            from = bin_file_len,
            to = valid_bin_len,
            "pipeline blobs: truncated torn packfile data tail"
        );
        truncate_file(bin, valid_bin_len)?;
    }
    if truncated_idx {
        tracing::warn!(
            path = %idx.display(),
            from = idx_file_len,
            to = valid_idx_len,
            "pipeline blobs: truncated torn packfile index tail"
        );
        truncate_file(idx, valid_idx_len)?;
    }

    if valid_idx_len < IDX_HEADER {
        return Ok(None);
    }

    let read_file = Arc::new(File::open(bin)?);
    let (mapping, mapped_len) = if valid_bin_len > BIN_HEADER {
        match mmap::SegmentMapping::map(&read_file, valid_bin_len) {
            Ok(mapped) => (Some(Arc::new(mapped)), valid_bin_len),
            Err(e) => {
                tracing::debug!(
                    path = %bin.display(),
                    error = %e,
                    "pipeline blobs: MapViewOfFile unavailable, using seek_read fallback"
                );
                (None, 0)
            }
        }
    } else {
        (None, 0)
    };

    Ok(Some(RecoveredSegment {
        records,
        bin_len: valid_bin_len,
        idx_len: valid_idx_len,
        read_file,
        mapping,
        mapped_len,
    }))
}

impl PackStore {
    pub(super) fn open(dir: PathBuf, segment_max_bytes: u64) -> Self {
        let mut loose_shards = [0u64; 4];
        let mut seg_ids = BTreeSet::new();

        match std::fs::read_dir(&dir) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let Some(name) = name.to_str() else { continue };
                    if let Some(id) = parse_pack_id(name, "bin").or_else(|| parse_pack_id(name, "idx")) {
                        seg_ids.insert(id);
                    } else if let Some(shard) = parse_hex_byte(name)
                        && entry.file_type().is_ok_and(|t| t.is_dir())
                    {
                        loose_shards[(shard >> 6) as usize] |= 1u64 << (shard & 63);
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!(dir = %dir.display(), error = %e, "pipeline blobs: cannot scan entries folder");
            }
        }

        let mut entries = IndexMap::default();
        let mut segments = Vec::new();
        let mut resume = None;
        let max_file_id = seg_ids.iter().next_back().copied();
        let next_file_id = max_file_id.map_or(0, |id| id.saturating_add(1));

        for file_id in seg_ids {
            let bin = bin_path(&dir, file_id);
            let idx = idx_path(&dir, file_id);
            match recover_segment(&bin, &idx) {
                Ok(Some(seg)) => {
                    let seg_idx = segments.len() as u32;
                    for (key, offset, len) in seg.records {
                        entries.insert(key, BlobLoc { seg: seg_idx, offset, len });
                    }
                    segments.push(SegmentReader {
                        mapping: seg.mapping,
                        mapped_len: seg.mapped_len,
                        file: seg.read_file,
                    });
                    if Some(file_id) == max_file_id && seg.bin_len < segment_max_bytes {
                        resume = Some(ResumeCandidate {
                            file_id,
                            seg_idx,
                            bin_len: seg.bin_len,
                            idx_len: seg.idx_len,
                        });
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(
                        dir = %dir.display(),
                        segment = file_id,
                        error = %e,
                        "pipeline blobs: failed to open packfile segment"
                    );
                }
            }
        }

        Self {
            dir,
            segment_max_bytes: segment_max_bytes.max(BIN_HEADER + REC_HEADER as u64 + RECORD_ALIGN),
            loose_shards,
            index: RwLock::new(PackIndex { entries, segments }),
            writer: Mutex::new(WriterState { active: None, resume, next_file_id }),
        }
    }

    pub(super) fn contains(&self, key: &[u8; 16]) -> bool {
        self.index
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .contains_key(key)
    }

    pub(super) fn may_have_loose(&self, key: &[u8; 16]) -> bool {
        let shard = key[0];
        (self.loose_shards[(shard >> 6) as usize] & (1u64 << (shard & 63))) != 0
    }

    pub(super) fn get(&self, key: &[u8; 16]) -> io::Result<Option<BlobData>> {
        let fallback = {
            let index = self.index.read().unwrap_or_else(|e| e.into_inner());
            let Some(&loc) = index.entries.get(key) else {
                return Ok(None);
            };
            let segment = &index.segments[loc.seg as usize];
            if let Some(end) = loc.offset.checked_add(loc.len as u64)
                && end <= segment.mapped_len
                && let Some(mapping) = &segment.mapping
                && let Some((ptr, len)) = mapping.slice(loc.offset, loc.len)
            {
                return Ok(Some(BlobData(BlobRepr::Mapped {
                    _mapping: Arc::clone(mapping),
                    ptr,
                    len,
                })));
            }
            (Arc::clone(&segment.file), loc.offset, loc.len)
        };
        let mut buf = vec![0u8; fallback.2];
        read_at(&fallback.0, &mut buf, fallback.1)?;
        Ok(Some(BlobData::owned(buf)))
    }

    /// Appends `blob` under `key` unless `!replace` and `key` is already indexed.
    /// Returns `Ok(Some(bytes_written))` on write, `Ok(None)` if skipped.
    pub(super) fn write(&self, key: [u8; 16], blob: &[u8], replace: bool) -> io::Result<Option<u64>> {
        if blob.is_empty() {
            return Ok(None);
        }
        if !replace && self.contains(&key) {
            return Ok(None);
        }

        let padded_len = align_up(blob.len() as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "blob too large"))?;
        let record_bytes = (REC_HEADER as u64)
            .checked_add(padded_len)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "record too large"))?;
        let pad_bytes = (padded_len - blob.len() as u64) as usize;

        let mut writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        if !replace && self.contains(&key) {
            return Ok(None);
        }

        self.prepare_active(&mut writer, record_bytes)?;
        let active = writer.active.as_mut().expect("active segment prepared");

        let blob_offset = active.bin_len + REC_HEADER as u64;
        let rec_hdr = encode_rec_header(&key, blob.len() as u64);
        let write_data = (|| -> io::Result<()> {
            active.bin_writer.write_all(&rec_hdr)?;
            active.bin_writer.write_all(blob)?;
            if pad_bytes > 0 {
                active.bin_writer.write_all(&ZERO_PAD[..pad_bytes])?;
            }
            active.bin_writer.flush()
        })();
        if let Err(e) = write_data {
            // Drop active writer handles so no torn bytes precede later appends.
            writer.active = None;
            return Err(e);
        }

        let idx_rec = encode_idx_record(&key, blob_offset, blob.len() as u64);
        if let Err(e) = active.idx_file.write_all(&idx_rec) {
            writer.active = None;
            return Err(e);
        }

        active.bin_len += record_bytes;
        let seg_idx = active.seg_idx;

        let mut index = self.index.write().unwrap_or_else(|e| e.into_inner());
        index.entries.insert(key, BlobLoc { seg: seg_idx, offset: blob_offset, len: blob.len() });

        Ok(Some(record_bytes + IDX_RECORD as u64))
    }

    fn prepare_active(&self, writer: &mut WriterState, record_bytes: u64) -> io::Result<()> {
        if let Some(active) = writer.active.as_ref() {
            let needs_rotate =
                active.bin_len > BIN_HEADER && active.bin_len.saturating_add(record_bytes) > self.segment_max_bytes;
            if !needs_rotate {
                return Ok(());
            }
            let closed = writer.active.take().unwrap();
            self.seal_closed_segment(closed);
        }

        if let Some(candidate) = writer.resume.take() {
            let can_resume = candidate.bin_len == BIN_HEADER
                || candidate.bin_len.saturating_add(record_bytes) <= self.segment_max_bytes;
            if can_resume
                && let Ok(resumed) = self.open_resumed_segment(&candidate)
            {
                writer.active = Some(resumed);
                return Ok(());
            }
        }

        let file_id = writer.next_file_id;
        writer.next_file_id = writer.next_file_id.saturating_add(1);
        let created = self.create_new_segment(file_id)?;
        writer.active = Some(created);
        Ok(())
    }

    fn seal_closed_segment(&self, mut closed: ActiveSegment) {
        let _ = closed.bin_writer.flush();
        let _ = closed.idx_file.flush();
        let bin_len = closed.bin_len;
        let seg_idx = closed.seg_idx as usize;
        let read_file = closed.read_file.clone();
        drop(closed);

        if bin_len > BIN_HEADER
            && let Ok(mapped) = mmap::SegmentMapping::map(&read_file, bin_len)
        {
            let mapped = Arc::new(mapped);
            let mut index = self.index.write().unwrap_or_else(|e| e.into_inner());
            if let Some(seg) = index.segments.get_mut(seg_idx) {
                seg.mapping = Some(mapped);
                seg.mapped_len = bin_len;
            }
        }
    }

    fn open_resumed_segment(&self, candidate: &ResumeCandidate) -> io::Result<ActiveSegment> {
        let bin = bin_path(&self.dir, candidate.file_id);
        let idx = idx_path(&self.dir, candidate.file_id);

        let mut bin_file = OpenOptions::new().write(true).open(&bin)?;
        bin_file.seek(SeekFrom::Start(candidate.bin_len))?;
        let mut idx_file = OpenOptions::new().write(true).open(&idx)?;
        idx_file.seek(SeekFrom::Start(candidate.idx_len))?;

        let read_file = {
            let index = self.index.read().unwrap_or_else(|e| e.into_inner());
            Arc::clone(&index.segments[candidate.seg_idx as usize].file)
        };

        Ok(ActiveSegment {
            seg_idx: candidate.seg_idx,
            bin_writer: BufWriter::with_capacity(WRITER_BUF_BYTES, bin_file),
            idx_file,
            bin_len: candidate.bin_len,
            read_file,
        })
    }

    fn create_new_segment(&self, file_id: u32) -> io::Result<ActiveSegment> {
        std::fs::create_dir_all(&self.dir)?;
        let bin = bin_path(&self.dir, file_id);
        let idx = idx_path(&self.dir, file_id);

        let mut bin_file = OpenOptions::new().create(true).truncate(true).write(true).open(&bin)?;
        bin_file.write_all(BIN_MAGIC)?;
        bin_file.flush()?;

        let mut idx_file = OpenOptions::new().create(true).truncate(true).write(true).open(&idx)?;
        idx_file.write_all(IDX_MAGIC)?;
        idx_file.flush()?;

        let read_file = Arc::new(File::open(&bin)?);
        let seg_idx = {
            let mut index = self.index.write().unwrap_or_else(|e| e.into_inner());
            let seg_idx = index.segments.len() as u32;
            index.segments.push(SegmentReader {
                mapping: None,
                mapped_len: 0,
                file: Arc::clone(&read_file),
            });
            seg_idx
        };

        Ok(ActiveSegment {
            seg_idx,
            bin_writer: BufWriter::with_capacity(WRITER_BUF_BYTES, bin_file),
            idx_file,
            bin_len: BIN_HEADER,
            read_file,
        })
    }
}
