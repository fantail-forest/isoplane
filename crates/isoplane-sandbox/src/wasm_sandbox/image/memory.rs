use isoplane_contracts::guest::WASM_PAGE_SIZE;
use std::sync::Arc;

/// Checkpoints and layered images compare memory in these page units.
pub const IMAGE_PAGE_BYTES: usize = isoplane_contracts::guest::PAGE_SIZE;
const COALESCE_GAP: usize = 32;
const MAGIC: &[u8; 8] = b"ISOPSPR1";
const HEADER_BYTES: usize = 32;
const RUN_BYTES: usize = 24;
const LAYER_ALIGNMENT: usize = WASM_PAGE_SIZE;
const LAYER_MAGIC: &[u8; 8] = b"ISOPPKD1";
/// A packed layer over a base image: its runs hold only the pages that
/// differ from the base, and every gap reads the base.
const OVERLAY_MAGIC: &[u8; 8] = b"ISOPOVL1";

pub(super) enum ImageStorage {
    Owned(Vec<u8>),
    /// Only Linux supports watched backing. Unregister the watch before
    /// releasing its address range.
    #[cfg(target_os = "linux")]
    Mapped {
        watch: super::fault::Watch,
        bytes: memmap2::Mmap,
    },
}

#[cfg(target_os = "linux")]
impl ImageStorage {
    pub(super) fn mapped(bytes: memmap2::Mmap) -> std::io::Result<Self> {
        let start = bytes.as_ptr() as usize;
        let watch =
            super::fault::Watch::new(start..start + bytes.len(), super::fault::Access::Read)?;
        Ok(Self::Mapped { watch, bytes })
    }
}

impl AsRef<[u8]> for ImageStorage {
    fn as_ref(&self) -> &[u8] {
        match self {
            Self::Owned(bytes) => bytes,
            #[cfg(target_os = "linux")]
            Self::Mapped { bytes, .. } => bytes,
        }
    }
}

/// Sparse memory shared by templates and instances; zero gaps allocate no payload.
/// The run index is decoded at construction, so after it only payload bytes
/// are read from storage.
#[derive(Clone)]
pub struct MemoryLayer {
    len: usize,
    runs: Arc<[Run]>,
    payload_offset: usize,
    storage: Arc<ImageStorage>,
    layout: Layout,
}

/// Only packed images have a contiguous prefix selected for warming.
/// Gaps in an overlay refer to a complete packed base.
#[derive(Clone)]
enum Layout {
    Sparse,
    Packed {
        hot_bytes: usize,
        base: Option<Arc<MemoryLayer>>,
    },
}

#[derive(Clone, Copy)]
struct Run {
    off: usize,
    start: usize,
    len: usize,
}

impl MemoryLayer {
    pub(super) fn from_layer(
        dense: &[u8],
        selected: &[std::ops::Range<u64>],
    ) -> Result<Self, &'static str> {
        let mut hot = Vec::new();
        let mut cold = Vec::new();
        let mut end = 0;
        for range in selected {
            let start =
                usize::try_from(range.start).map_err(|_| "layer range exceeds address space")?;
            let next =
                usize::try_from(range.end).map_err(|_| "layer range exceeds address space")?;
            if start < end
                || next <= start
                || next > dense.len()
                || start % IMAGE_PAGE_BYTES != 0
                || next % IMAGE_PAGE_BYTES != 0
            {
                return Err("invalid selected layer range");
            }
            if end < start {
                cold.push(end..start);
            }
            hot.push(start..next);
            end = next;
        }
        if end < dense.len() {
            cold.push(end..dense.len());
        }
        Self::pack(dense, hot, cold, None, dense.len())
    }

    /// Captures `dense` as an overlay over `base`: only pages that differ
    /// from the base, and every page past its end, are stored. `selected`
    /// orders the pages initialization touched first, as for a layer.
    pub(super) fn from_overlay(
        dense: &[u8],
        base: &Arc<MemoryLayer>,
        selected: &[std::ops::Range<u64>],
        max_memory_bytes: usize,
    ) -> Result<Self, &'static str> {
        if !base.is_full_layer() {
            return Err("an overlay's base must be a complete layer");
        }
        let mut differing: Vec<std::ops::Range<usize>> = Vec::new();
        for page in 0..dense.len().div_ceil(IMAGE_PAGE_BYTES) {
            let start = page * IMAGE_PAGE_BYTES;
            let end = (start + IMAGE_PAGE_BYTES).min(dense.len());
            if end <= base.len() && base.page_eq(page, &dense[start..end]) {
                continue;
            }
            match differing.last_mut() {
                Some(last) if last.end == start => last.end = end,
                _ => differing.push(start..end),
            }
        }
        let mut hot = Vec::new();
        let mut cold = Vec::new();
        for range in differing {
            let mut cursor = range.start;
            for touched in selected {
                let touched = usize::try_from(touched.start).map_err(|_| "range overflow")?
                    ..usize::try_from(touched.end).map_err(|_| "range overflow")?;
                let start = touched.start.max(cursor);
                let end = touched.end.min(range.end);
                if start >= end {
                    continue;
                }
                if cursor < start {
                    cold.push(cursor..start);
                }
                hot.push(start..end);
                cursor = end;
            }
            if cursor < range.end {
                cold.push(cursor..range.end);
            }
        }
        Self::pack(dense, hot, cold, Some(base.clone()), max_memory_bytes)
    }

    pub(super) fn layer_prefetch(&self) -> std::ops::Range<u64> {
        let start = self.payload_offset as u64;
        match self.layout {
            Layout::Packed { hot_bytes, .. } => start..start + hot_bytes as u64,
            Layout::Sparse => start..start,
        }
    }

    /// Where each range of memory maps from: this image's own file, as
    /// `source`, and for an overlay's gaps, its base's file as source 0.
    #[cfg(target_os = "linux")]
    pub(super) fn layer_extents(&self, source: usize) -> Vec<wasmtime::CowMemorySourceExtent> {
        let own = |run: &Run| wasmtime::CowMemorySourceExtent {
            source,
            file_offset: (self.payload_offset + run.start) as u64,
            memory_offset: run.off,
            length: run.len,
        };
        let Some(base) = self.base() else {
            return self.runs.iter().map(own).collect();
        };
        let from_base = base.layer_extents(0);
        let mut extents = Vec::new();
        let mut cursor = 0;
        let gap = |start: usize, end: usize, extents: &mut Vec<_>| {
            for extent in &from_base {
                let extent: &wasmtime::CowMemorySourceExtent = extent;
                let lo = extent.memory_offset.max(start);
                let hi = (extent.memory_offset + extent.length).min(end);
                if lo < hi {
                    extents.push(wasmtime::CowMemorySourceExtent {
                        source: 0,
                        file_offset: extent.file_offset + (lo - extent.memory_offset) as u64,
                        memory_offset: lo,
                        length: hi - lo,
                    });
                }
            }
        };
        for run in self.runs.iter() {
            gap(cursor, run.off, &mut extents);
            extents.push(own(run));
            cursor = run.off + run.len;
        }
        gap(cursor, self.len, &mut extents);
        extents
    }

    pub(super) fn is_layer(&self) -> bool {
        matches!(self.layout, Layout::Packed { .. })
    }

    fn is_full_layer(&self) -> bool {
        matches!(self.layout, Layout::Packed { base: None, .. })
    }

    fn base(&self) -> Option<&MemoryLayer> {
        match &self.layout {
            Layout::Sparse => None,
            Layout::Packed { base, .. } => base.as_deref(),
        }
    }

    /// Iterates stored regions in logical address order, without expanding zero gaps.
    #[cfg(any(test, feature = "test-util", not(target_os = "linux")))]
    fn regions(&self) -> impl Iterator<Item = (usize, &[u8])> {
        self.runs.iter().map(|run| {
            (
                run.off,
                &self.encoded()
                    [self.payload_offset + run.start..self.payload_offset + run.start + run.len],
            )
        })
    }

    /// Scans a dense image once during preparation.
    pub(super) fn from_dense(dense: &[u8]) -> Self {
        let mut runs: Vec<Run> = Vec::new();
        let mut bytes: Vec<u8> = Vec::new();
        let mut i = 0usize;
        while i < dense.len() {
            if dense[i] == 0 {
                i += 1;
                continue;
            }
            let start = i;
            let mut end = i + 1;
            let mut j = end;
            while j < dense.len() {
                if dense[j] != 0 {
                    end = j + 1;
                    j = end;
                    continue;
                }
                let gap_end = (j + COALESCE_GAP).min(dense.len());
                match dense[j..gap_end].iter().position(|&b| b != 0) {
                    Some(k) => j += k,
                    None => break,
                }
            }
            runs.push(Run {
                off: start,
                start: bytes.len(),
                len: end - start,
            });
            bytes.extend_from_slice(&dense[start..end]);
            i = end;
        }
        runs.shrink_to_fit();
        bytes.shrink_to_fit();
        let payload_offset = HEADER_BYTES + runs.len() * RUN_BYTES;
        let mut encoded = Vec::with_capacity(payload_offset + bytes.len());
        encoded.resize(payload_offset, 0);
        encoded.extend_from_slice(&bytes);
        write_index(&mut encoded, &Layout::Sparse, dense.len(), &runs);
        Self {
            len: dense.len(),
            payload_offset,
            runs: runs.into(),
            storage: Arc::new(ImageStorage::Owned(encoded)),
            layout: Layout::Sparse,
        }
    }

    pub(super) fn encoded(&self) -> &[u8] {
        self.storage.as_ref().as_ref()
    }

    /// A newly packed layer can give its buffer directly to the encoder.
    pub(super) fn into_encoded(mut self) -> Vec<u8> {
        if let Some(ImageStorage::Owned(bytes)) = Arc::get_mut(&mut self.storage) {
            return std::mem::take(bytes);
        }
        self.encoded().to_vec()
    }

    #[cfg(test)]
    fn from_storage(storage: ImageStorage, max_memory_bytes: usize) -> Result<Self, &'static str> {
        Self::from_storage_over(storage, None, max_memory_bytes)
    }

    /// Decode the header and index once. Comparisons, mappings and warming
    /// consult the checked layout, even when the image is file-backed.
    pub(super) fn from_storage_over(
        storage: ImageStorage,
        base: Option<Arc<MemoryLayer>>,
        max_memory_bytes: usize,
    ) -> Result<Self, &'static str> {
        let bytes = storage.as_ref();
        let len = number(bytes, 8)?;
        let count = number(bytes, 16)?;
        let size = number(bytes, 24)?;
        let index_end = index_end(count)?;
        let layout = match (bytes.first_chunk::<8>(), base) {
            (Some(MAGIC), None) => {
                if index_end.checked_add(size) != Some(bytes.len()) {
                    return Err("sparse baseline length exceeds its bounds");
                }
                Layout::Sparse
            }
            (Some(LAYER_MAGIC), None) => Layout::Packed {
                hot_bytes: size,
                base: None,
            },
            (Some(OVERLAY_MAGIC), Some(base)) => {
                if !base.is_full_layer() {
                    return Err("an overlay's base must be a complete layer");
                }
                Layout::Packed {
                    hot_bytes: size,
                    base: Some(base),
                }
            }
            (Some(OVERLAY_MAGIC), None) => {
                return Err("an overlay needs the base it was captured over")
            }
            (_, Some(_)) => return Err("only an overlay reads a base image"),
            _ => return Err("invalid sparse baseline magic"),
        };
        let payload_offset = match layout {
            Layout::Sparse => index_end,
            Layout::Packed { .. } => packed_offset(index_end)?,
        };
        if len > max_memory_bytes
            || bytes
                .get(index_end..payload_offset)
                .is_none_or(|padding| padding.iter().any(|b| *b != 0))
        {
            return Err("invalid image dimensions or header");
        }
        let mut runs = Vec::with_capacity(count);
        for record in bytes[HEADER_BYTES..index_end].as_chunks::<RUN_BYTES>().0 {
            runs.push(Run {
                off: number(record, 0)?,
                start: number(record, 8)?,
                len: number(record, 16)?,
            });
        }
        layout.check(len, &runs, bytes.len() - payload_offset)?;
        Ok(Self {
            len,
            runs: runs.into(),
            payload_offset,
            storage: Arc::new(storage),
            layout,
        })
    }

    /// Write the selected ranges first and retain the logical index from capture.
    fn pack(
        dense: &[u8],
        hot: Vec<std::ops::Range<usize>>,
        cold: Vec<std::ops::Range<usize>>,
        base: Option<Arc<MemoryLayer>>,
        max_memory_bytes: usize,
    ) -> Result<Self, &'static str> {
        let len = dense.len();
        if len > max_memory_bytes {
            return Err("layer exceeds memory limit");
        }
        let hot_bytes = hot.iter().map(|range| range.len()).sum::<usize>();
        let count = hot.len() + cold.len();
        let payload_offset = packed_offset(index_end(count)?)?;
        let payload_bytes = hot_bytes + cold.iter().map(|range| range.len()).sum::<usize>();
        let mut encoded = Vec::with_capacity(
            payload_offset
                .checked_add(payload_bytes)
                .ok_or("layer size overflow")?,
        );
        encoded.resize(payload_offset, 0);
        let mut runs = Vec::with_capacity(count);
        for range in hot.into_iter().chain(cold) {
            runs.push(Run {
                off: range.start,
                start: encoded.len() - payload_offset,
                len: range.len(),
            });
            encoded.extend_from_slice(&dense[range]);
        }
        runs.sort_unstable_by_key(|run| run.off);
        let layout = Layout::Packed { hot_bytes, base };
        layout.check(len, &runs, payload_bytes)?;
        write_index(&mut encoded, &layout, len, &runs);
        Ok(Self {
            len,
            runs: runs.into(),
            payload_offset,
            storage: Arc::new(ImageStorage::Owned(encoded)),
            layout,
        })
    }

    /// Whether a read of this image's mapped storage failed, so a comparison
    /// or copy made from it since is wrong.
    pub(in crate::wasm_sandbox) fn storage_failed(&self) -> bool {
        if self.base().is_some_and(Self::storage_failed) {
            return true;
        }
        match self.storage.as_ref() {
            ImageStorage::Owned(_) => false,
            #[cfg(target_os = "linux")]
            ImageStorage::Mapped { watch, .. } => watch.faulted(),
        }
    }

    /// Logical memory length, including zero gaps.
    pub(super) fn len(&self) -> usize {
        self.len
    }
    #[cfg(test)]
    fn runs(&self) -> usize {
        self.runs.len()
    }

    /// Compares a live page with the baseline, treating grown memory as zero.
    pub fn page_eq(&self, page: usize, live: &[u8]) -> bool {
        let Some(off) = page.checked_mul(IMAGE_PAGE_BYTES) else {
            return false;
        };
        if let Some(base) = self.base() {
            let index = self.runs.partition_point(|run| run.off + run.len <= off);
            return match self.runs.get(index).filter(|run| run.off <= off) {
                Some(run) => {
                    let src = self.payload_offset + run.start + off - run.off;
                    let available = (run.off + run.len - off).min(live.len());
                    live.len() == available && live == &self.encoded()[src..src + available]
                }
                None => base.page_eq(page, live),
            };
        }
        let Some(end) = off.checked_add(live.len()) else {
            return false;
        };
        let low = self.runs.partition_point(|run| run.off + run.len <= off);
        let mut cursor = off;
        for run in &self.runs[low..] {
            if run.off >= end {
                break;
            }
            let lo = run.off.max(off);
            let hi = (run.off + run.len).min(end);
            if live[cursor - off..lo - off].iter().any(|&byte| byte != 0) {
                return false;
            }
            let src = self.payload_offset + run.start + lo - run.off;
            if live[lo - off..hi - off] != self.encoded()[src..src + hi - lo] {
                return false;
            }
            cursor = hi;
        }
        live[cursor - off..].iter().all(|&byte| byte == 0)
    }

    #[cfg(any(test, feature = "test-util"))]
    /// Expands the baseline for explicit inspection.
    pub fn to_dense(&self) -> Vec<u8> {
        let mut out = vec![0; self.len];
        self.write_to(&mut out);
        out
    }

    // Activation copies a layer with this where it has no copy-on-write mapping.
    #[cfg(any(test, feature = "test-util", not(target_os = "linux")))]
    /// Writes the image over the start of `memory`, as far as the shorter of
    /// the two reaches: an overlay's base first, then this image's own
    /// regions, with zeros wherever neither stores anything.
    pub(super) fn write_to(&self, memory: &mut [u8]) {
        let end = self.len.min(memory.len());
        let mut written = 0;
        if let Some(base) = self.base() {
            base.write_to(&mut memory[..end]);
            written = base.len.min(end);
        }
        for (offset, bytes) in self.regions() {
            if offset >= end {
                break;
            }
            if written < offset {
                memory[written..offset].fill(0);
            }
            let stop = (offset + bytes.len()).min(end);
            memory[offset..stop].copy_from_slice(&bytes[..stop - offset]);
            written = written.max(stop);
        }
        memory[written..end].fill(0);
    }
}

impl Layout {
    /// Each run is ordered in guest memory. Packed files may reorder runs
    /// physically, but must cover every payload byte exactly once. A logical
    /// gap is zero in a sparse image and must belong to the base in an overlay.
    fn check(&self, len: usize, runs: &[Run], payload_bytes: usize) -> Result<(), &'static str> {
        let base_len = match self {
            Self::Sparse => None,
            Self::Packed { hot_bytes, base } => {
                if len == 0
                    || !len.is_multiple_of(WASM_PAGE_SIZE)
                    || *hot_bytes > payload_bytes
                    || !hot_bytes.is_multiple_of(IMAGE_PAGE_BYTES)
                    || (base.is_none() && payload_bytes != len)
                {
                    return Err("invalid packed layer dimensions or header");
                }
                Some(base.as_ref().map_or(0, |base| base.len()))
            }
        };
        let mut logical_end = 0;
        let mut payload_end = 0;
        let mut physical = Vec::new();
        for &Run {
            off,
            start,
            len: size,
        } in runs
        {
            if size == 0 || off < logical_end {
                return Err("empty, overlapping or unordered memory runs");
            }
            let end = start.checked_add(size).ok_or("image payload overflow")?;
            if let Some(covered) = base_len {
                if !off.is_multiple_of(IMAGE_PAGE_BYTES)
                    || !start.is_multiple_of(IMAGE_PAGE_BYTES)
                    || !size.is_multiple_of(IMAGE_PAGE_BYTES)
                    || (off > logical_end && off > covered)
                {
                    return Err("invalid packed layer alignment or gap");
                }
                physical.push(start..end);
            } else {
                if start != payload_end {
                    return Err("sparse payload overlaps or has gaps");
                }
                payload_end = end;
            }
            logical_end = off.checked_add(size).ok_or("image memory overflow")?;
            if logical_end > len || end > payload_bytes {
                return Err("image extent exceeds bounds");
            }
        }
        if let Some(covered) = base_len {
            if logical_end < len && len > covered {
                return Err("overlay leaves memory past its base unstored");
            }
            physical.sort_unstable_by_key(|range| range.start);
            for range in physical {
                if range.start != payload_end {
                    return Err("packed layer payload overlaps or has gaps");
                }
                payload_end = range.end;
            }
        }
        if payload_end != payload_bytes {
            return Err("image payload contains unindexed bytes");
        }
        Ok(())
    }
}

fn index_end(count: usize) -> Result<usize, &'static str> {
    count
        .checked_mul(RUN_BYTES)
        .and_then(|size| HEADER_BYTES.checked_add(size))
        .ok_or("image index overflow")
}

fn packed_offset(index_end: usize) -> Result<usize, &'static str> {
    index_end
        .checked_next_multiple_of(LAYER_ALIGNMENT)
        .ok_or("layer header overflow")
}

fn write_index(encoded: &mut [u8], layout: &Layout, len: usize, runs: &[Run]) {
    let (magic, size) = match layout {
        Layout::Sparse => (MAGIC, encoded.len() - HEADER_BYTES - runs.len() * RUN_BYTES),
        Layout::Packed {
            hot_bytes,
            base: None,
        } => (LAYER_MAGIC, *hot_bytes),
        Layout::Packed {
            hot_bytes,
            base: Some(_),
        } => (OVERLAY_MAGIC, *hot_bytes),
    };
    encoded[..8].copy_from_slice(magic);
    for (offset, value) in [(8, len), (16, runs.len()), (24, size)] {
        encoded[offset..offset + 8].copy_from_slice(&(value as u64).to_le_bytes());
    }
    for (index, run) in runs.iter().enumerate() {
        for (field, value) in [run.off, run.start, run.len].into_iter().enumerate() {
            let offset = HEADER_BYTES + index * RUN_BYTES + field * 8;
            encoded[offset..offset + 8].copy_from_slice(&(value as u64).to_le_bytes());
        }
    }
}

fn number(bytes: &[u8], offset: usize) -> Result<usize, &'static str> {
    let field = bytes
        .get(offset..offset + 8)
        .ok_or("truncated sparse baseline")?;
    let mut value = [0; 8];
    value.copy_from_slice(field);
    usize::try_from(u64::from_le_bytes(value)).map_err(|_| "sparse field exceeds address space")
}

#[cfg(test)]
impl PartialEq for MemoryLayer {
    fn eq(&self, other: &Self) -> bool {
        self.encoded() == other.encoded()
    }
}
#[cfg(test)]
impl std::fmt::Debug for MemoryLayer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemoryLayer")
            .field("len", &self.len)
            .field("runs", &self.runs.len())
            .field("bytes", &self.encoded().len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    fn base_and_application(memory_bytes: usize) -> (std::sync::Arc<super::MemoryLayer>, Vec<u8>) {
        let mut base = vec![0; memory_bytes];
        base[100] = 7;
        base[5000] = 9;
        let image = super::MemoryLayer::from_layer(&base, &[]).expect("base layer");
        let mut application = base.clone();
        application[5000] = 10;
        (std::sync::Arc::new(image), application)
    }

    #[test]
    fn writing_an_image_replaces_whatever_the_memory_held() {
        let (base, application) = base_and_application(2 * 65536);
        let overlay =
            super::MemoryLayer::from_overlay(&application, &base, &[], 2 * 65536).expect("overlay");
        for image in [overlay, super::MemoryLayer::from_dense(&application)] {
            let mut memory = vec![0xaa; application.len()];
            image.write_to(&mut memory);
            assert!(
                memory == application,
                "stored regions, a base's regions and unstored zeros must all overwrite the memory"
            );
        }
    }

    #[test]
    fn an_overlay_stores_only_changed_pages_and_reads_the_rest_from_its_base() {
        let (base, application) = base_and_application(65536);
        let overlay =
            super::MemoryLayer::from_overlay(&application, &base, &[], 65536).expect("overlay");
        assert_eq!(overlay.runs(), 1, "only the changed page must be stored");
        let restored = super::MemoryLayer::from_storage_over(
            super::ImageStorage::Owned(overlay.encoded().to_vec()),
            Some(base.clone()),
            65536,
        )
        .expect("a valid overlay decodes over its base");
        assert_eq!(
            restored.to_dense(),
            application,
            "an overlay must expand to its full memory"
        );
        assert!(
            restored.page_eq(0, &application[..4096]) && restored.page_eq(1, &application[4096..8192]),
            "hibernation must compare unchanged pages with the base and changed pages with the overlay"
        );
    }

    #[test]
    fn an_overlay_refuses_a_missing_base_a_layered_base_or_memory_past_its_base() {
        let (base, application) = base_and_application(65536);
        let overlay =
            super::MemoryLayer::from_overlay(&application, &base, &[], 65536).expect("overlay");
        let bytes = overlay.encoded().to_vec();
        assert!(
            super::MemoryLayer::from_storage(super::ImageStorage::Owned(bytes.clone()), 65536)
                .is_err(),
            "an overlay must refuse to decode without its base"
        );
        assert!(
            super::MemoryLayer::from_overlay(
                &application,
                &std::sync::Arc::new(overlay),
                &[],
                65536
            )
            .is_err(),
            "an overlay's base must be a complete layer"
        );
        let (short, _) = base_and_application(65536);
        let mut grown = application.clone();
        grown.resize(2 * 65536, 0);
        let past = super::MemoryLayer::from_overlay(&grown, &short, &[], 2 * 65536)
            .expect("memory past the base is stored");
        let mut truncated = past.encoded().to_vec();
        // Drop the last run's index entry and its payload, which is stored last: the
        // memory past the base would then be read from a base that does not have it.
        let runs = u64::from_le_bytes(truncated[16..24].try_into().expect("run count")) as usize;
        let entry = super::HEADER_BYTES + (runs - 1) * super::RUN_BYTES;
        let length = u64::from_le_bytes(
            truncated[entry + 16..entry + 24]
                .try_into()
                .expect("run length"),
        );
        truncated[entry..entry + super::RUN_BYTES].fill(0);
        truncated[16..24].copy_from_slice(&(runs as u64 - 1).to_le_bytes());
        truncated.truncate(truncated.len() - length as usize);
        assert_eq!(
            super::MemoryLayer::from_storage_over(
                super::ImageStorage::Owned(truncated),
                Some(short),
                2 * 65536
            )
            .err(),
            Some("overlay leaves memory past its base unstored"),
            "an overlay must not leave memory past its base unstored"
        );
    }

    #[test]
    fn packed_layer_round_trips_and_serves_the_hibernation_baseline() {
        let mut memory = vec![0; 65536];
        memory[4097] = 31;
        let image = super::MemoryLayer::from_layer(&memory, &[]).expect("layer");
        let restored = super::MemoryLayer::from_storage(
            super::ImageStorage::Owned(image.encoded().to_vec()),
            memory.len(),
        )
        .expect("valid dense layer");
        assert!(
            restored.is_layer(),
            "dense image must retain its mapping format"
        );
        assert_eq!(
            restored.regions().next().expect("dense region").1,
            memory,
            "layer storage must preserve every initialized byte"
        );
        assert!(
            restored.page_eq(1, &memory[4096..8192]),
            "hibernation must compare against initialized layer bytes"
        );
        memory[4097] = 32;
        assert!(
            !restored.page_eq(1, &memory[4096..8192]),
            "hibernation must notice dispatch changes to initialized bytes"
        );
    }

    #[test]
    fn packed_layer_rejects_truncation_and_header_garbage() {
        let image = super::MemoryLayer::from_layer(&vec![0; 65536], &[]).expect("layer");
        let mut bytes = image.encoded().to_vec();
        bytes.pop();
        assert!(
            super::MemoryLayer::from_storage(super::ImageStorage::Owned(bytes), 65536).is_err(),
            "truncated layer must fail before mapping"
        );
        let mut bytes = image.encoded().to_vec();
        bytes[128] = 1;
        assert!(
            super::MemoryLayer::from_storage(super::ImageStorage::Owned(bytes), 65536).is_err(),
            "unknown dense header data must be refused"
        );
    }
    #[test]
    fn selected_pages_are_contiguous_on_disk_without_changing_logical_memory() {
        let mut memory = vec![0; 65536];
        for (index, page) in memory.chunks_mut(4096).enumerate() {
            page.fill(index as u8);
        }
        let image = super::MemoryLayer::from_layer(&memory, &[4096..8192, 16384..20480])
            .expect("packed layer");
        let hot = image.layer_prefetch();
        assert_eq!(
            hot.end - hot.start,
            8192,
            "selected bytes must occupy one exact range"
        );
        let bytes = &image.encoded()[hot.start as usize..hot.end as usize];
        assert_eq!(
            &bytes[..4096],
            &memory[4096..8192],
            "first selected page must lead the payload"
        );
        assert_eq!(
            &bytes[4096..],
            &memory[16384..20480],
            "next selected page must immediately follow"
        );
        assert_eq!(
            image.to_dense(),
            memory,
            "all selected and unselected bytes must retain their guest addresses"
        );
        for page in 0..16 {
            assert!(
                image.page_eq(page, &memory[page * 4096..(page + 1) * 4096]),
                "hibernation must resolve each packed page correctly"
            );
        }
    }

    #[test]
    fn packed_layer_refuses_aliased_or_missing_payload_ranges() {
        let image =
            super::MemoryLayer::from_layer(&vec![0; 65536], std::slice::from_ref(&(4096..8192)))
                .expect("layer");
        for offset in [
            super::HEADER_BYTES,
            super::HEADER_BYTES + super::RUN_BYTES + 8,
        ] {
            let mut bytes = image.encoded().to_vec();
            bytes[offset..offset + 8].copy_from_slice(&4096u64.to_le_bytes());
            assert!(
                super::MemoryLayer::from_storage(super::ImageStorage::Owned(bytes), 65536).is_err(),
                "overlapping logical or physical extents must fail before mapping"
            );
        }
    }

    #[test]
    fn selected_layer_ranges_must_be_ordered_aligned_and_bounded() {
        for ranges in [
            std::iter::once(1..4096).collect(),
            std::iter::once(0..1).collect(),
            std::iter::once(0..0).collect(),
            std::iter::once(0..69632).collect(),
            vec![4096..8192, 0..4096],
            vec![0..8192, 4096..12288],
        ] {
            assert!(
                super::MemoryLayer::from_layer(&vec![0; 65536], &ranges).is_err(),
                "invalid selected pages must fail before capture"
            );
        }
    }

    use super::*;

    fn roundtrip(dense: &[u8]) {
        let img = MemoryLayer::from_dense(dense);
        assert_eq!(img.len(), dense.len(), "the logical length is preserved");
        assert_eq!(
            img.to_dense(),
            dense,
            "to_dense must reproduce the input exactly"
        );
        for p in 0..dense.len().div_ceil(IMAGE_PAGE_BYTES) {
            let lo = p * IMAGE_PAGE_BYTES;
            let hi = (lo + IMAGE_PAGE_BYTES).min(dense.len());
            assert!(
                img.page_eq(p, &dense[lo..hi]),
                "page {p} of the image must compare equal to itself"
            );
        }
    }

    #[test]
    fn persisted_sparse_format_has_stable_bytes() {
        let image = MemoryLayer::from_dense(&[0, 9, 0]);
        let golden: &[u8] = b"ISOPSPR1\x03\0\0\0\0\0\0\0\x01\0\0\0\0\0\0\0\x01\0\0\0\0\0\0\0\x01\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\x01\0\0\0\0\0\0\0\x09";
        assert_eq!(
            image.encoded(),
            golden,
            "the versioned sparse encoding must not drift"
        );
        let decoded =
            MemoryLayer::from_storage(ImageStorage::Owned(golden.to_vec()), 3).expect("decode");
        assert_eq!(
            decoded.to_dense(),
            [0, 9, 0],
            "persisted index must restore logical memory"
        );
    }

    #[test]
    fn malformed_persisted_indexes_are_rejected_before_page_comparison() {
        let mut dense = vec![0; 100];
        dense[1] = 7;
        dense[99] = 8;
        let encoded = MemoryLayer::from_dense(&dense).encoded().to_vec();
        for offset in [8, 16, 24, 32, 40, 48, 56, 64, 72] {
            let mut bad = encoded.clone();
            bad[offset..offset + 8].copy_from_slice(&u64::MAX.to_le_bytes());
            assert!(
                MemoryLayer::from_storage(ImageStorage::Owned(bad), 100).is_err(),
                "overflowing sparse field at {offset} must be refused"
            );
        }
        let mut overlapping = encoded.clone();
        overlapping[56..64].copy_from_slice(&1u64.to_le_bytes());
        assert!(
            MemoryLayer::from_storage(ImageStorage::Owned(overlapping), 100).is_err(),
            "overlapping regions must be refused"
        );
        assert!(
            MemoryLayer::from_storage(
                ImageStorage::Owned(encoded[..encoded.len() - 1].to_vec()),
                100
            )
            .is_err(),
            "truncated payload must be refused"
        );
        assert!(
            MemoryLayer::from_storage(ImageStorage::Owned(encoded), 99).is_err(),
            "configured memory bound must be enforced"
        );
    }

    #[test]
    fn equality_is_logical() {
        let mut a = vec![0u8; 3 * IMAGE_PAGE_BYTES];
        a[5] = 1;
        a[IMAGE_PAGE_BYTES + 9] = 2;
        let b = a.clone();
        assert_eq!(
            MemoryLayer::from_dense(&a),
            MemoryLayer::from_dense(&b),
            "the same memory produces equal images"
        );
        let mut c = a.clone();
        c[IMAGE_PAGE_BYTES + 9] = 3;
        assert_ne!(
            MemoryLayer::from_dense(&a),
            MemoryLayer::from_dense(&c),
            "a one-byte difference is a different image"
        );
        let mut d = a.clone();
        d.extend_from_slice(&[0u8; IMAGE_PAGE_BYTES]);
        assert_ne!(
            MemoryLayer::from_dense(&a),
            MemoryLayer::from_dense(&d),
            "the same content at a different declared length is a different memory"
        );
    }

    #[test]
    fn empty_and_all_zero_images_hold_no_runs() {
        roundtrip(&[]);
        roundtrip(&[0u8; 9000]);
        assert_eq!(
            MemoryLayer::from_dense(&[0u8; 9000]).runs(),
            0,
            "an all-zero memory stores nothing"
        );
    }

    #[test]
    fn content_with_no_zeros_is_one_run() {
        let d: Vec<u8> = (0..10_000u32).map(|i| (i % 255 + 1) as u8).collect();
        roundtrip(&d);
        assert_eq!(
            MemoryLayer::from_dense(&d).runs(),
            1,
            "no zeros means one run"
        );
    }

    #[test]
    fn a_dotnet_shaped_image_stores_one_run_per_region_boundary() {
        let mut d = vec![0u8; 64 * 65536];
        for region in 0..64 {
            let base = region * 65536;
            d[base..base + 40].fill(0xAB);
            let tail = base + 65536 - 12;
            d[tail..base + 65536].fill(0xCD);
        }
        roundtrip(&d);
        // A region's tail run ends where the next region's head run begins,
        // so all but the first and last merge.
        assert_eq!(
            MemoryLayer::from_dense(&d).runs(),
            65,
            "one run per region boundary, plus the two ends"
        );
    }

    #[test]
    fn short_zero_gaps_are_coalesced_and_long_ones_are_not() {
        let mut d = vec![0u8; 4096];
        d[10] = 1;
        d[10 + COALESCE_GAP - 1] = 1;
        d[2000] = 1;
        let img = MemoryLayer::from_dense(&d);
        assert_eq!(
            img.runs(),
            2,
            "a gap inside the window joins its neighbours; a gap outside it splits"
        );
        roundtrip(&d);
    }

    #[test]
    fn page_eq_detects_every_single_byte_change() {
        let mut d = vec![0u8; 3 * IMAGE_PAGE_BYTES];
        d[0] = 1;
        d[IMAGE_PAGE_BYTES + 100] = 2;
        d[2 * IMAGE_PAGE_BYTES + IMAGE_PAGE_BYTES - 1] = 3;
        let img = MemoryLayer::from_dense(&d);
        for p in 0..3 {
            for probe in [0usize, 1, 100, 4000, IMAGE_PAGE_BYTES - 1] {
                let mut live = d[p * IMAGE_PAGE_BYTES..(p + 1) * IMAGE_PAGE_BYTES].to_vec();
                live[probe] = live[probe].wrapping_add(1);
                assert!(
                    !img.page_eq(p, &live),
                    "page {p} byte {probe} must be seen as dirty"
                );
            }
        }
    }

    #[test]
    fn pages_beyond_the_image_compare_against_zero() {
        let img = MemoryLayer::from_dense(&[1u8; IMAGE_PAGE_BYTES]);
        assert!(
            img.page_eq(1, &[0u8; IMAGE_PAGE_BYTES]),
            "grown memory that was never written is clean"
        );
        let mut live = [0u8; IMAGE_PAGE_BYTES];
        live[7] = 1;
        assert!(
            !img.page_eq(1, &live),
            "grown memory that was written is dirty"
        );
    }

    #[test]
    fn a_partial_final_page_is_handled() {
        let mut d = vec![0u8; IMAGE_PAGE_BYTES + 17];
        d[IMAGE_PAGE_BYTES + 3] = 9;
        roundtrip(&d);
        let img = MemoryLayer::from_dense(&d);
        assert!(
            img.page_eq(1, &d[IMAGE_PAGE_BYTES..]),
            "the partial page compares equal to itself"
        );
        assert!(
            !img.page_eq(1, &[0u8; 17]),
            "zeroing the partial page's content is a difference"
        );
    }
}
