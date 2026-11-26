use anyhow::{Context as _, Result};
use lru::LruCache;
use memchr::memchr_iter;
use parking_lot::Mutex;
use std::fs::File;
use std::num::NonZeroUsize;
use std::ops::Range;
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub const PAGE_SIZE: u64 = 64 * 1024;
pub const DEFAULT_MAX_CACHED_PAGES: usize = 1024;
const INDEX_CHUNK_PAGES: usize = 16;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheStats {
    pub cached_pages: usize,
    pub cached_bytes: u64,
    pub max_bytes: u64,
}

pub struct PagedFile {
    path: PathBuf,
    file: Arc<File>,
    len: u64,
    max_cached_pages: usize,
    cache: Mutex<LruCache<u64, Arc<[u8]>>>,
}

impl PagedFile {
    pub fn open(path: impl AsRef<Path>, max_cached_pages: usize) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file =
            File::open(&path).with_context(|| format!("failed to open {}", path.display()))?;
        let metadata = file
            .metadata()
            .with_context(|| format!("failed to stat {}", path.display()))?;
        let max_cached_pages = max_cached_pages.max(16);
        let capacity = NonZeroUsize::new(max_cached_pages)
            .ok_or_else(|| anyhow::anyhow!("invalid LRU cache capacity"))?;
        Ok(Self {
            path,
            file: Arc::new(file),
            len: metadata.len(),
            max_cached_pages,
            cache: Mutex::new(LruCache::new(capacity)),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn file_handle(&self) -> Arc<File> {
        Arc::clone(&self.file)
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn cache_stats(&self) -> CacheStats {
        let cached_pages = self.cache.lock().len();
        CacheStats {
            cached_pages,
            cached_bytes: cached_pages as u64 * PAGE_SIZE,
            max_bytes: self.max_cached_pages as u64 * PAGE_SIZE,
        }
    }

    pub fn read_page(&self, page_index: u64) -> Result<Arc<[u8]>> {
        if let Some(page) = self.cache.lock().get(&page_index) {
            return Ok(Arc::clone(page));
        }

        let offset = page_index.saturating_mul(PAGE_SIZE);
        if offset >= self.len {
            return Ok(Arc::from([]));
        }

        let to_read = (self.len - offset).min(PAGE_SIZE) as usize;
        let mut buffer = vec![0u8; to_read];
        let mut filled = 0usize;
        while filled < to_read {
            let bytes_read = self
                .file
                .read_at(&mut buffer[filled..], offset + filled as u64)
                .with_context(|| {
                    format!(
                        "failed to pread {} at offset {}",
                        self.path.display(),
                        offset + filled as u64
                    )
                })?;
            if bytes_read == 0 {
                break;
            }
            filled += bytes_read;
        }
        buffer.truncate(filled);

        let arc: Arc<[u8]> = Arc::from(buffer);
        self.cache.lock().put(page_index, Arc::clone(&arc));
        Ok(arc)
    }

    pub fn read_range(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        if offset >= self.len || len == 0 {
            return Ok(Vec::new());
        }
        let actual_len = (self.len - offset).min(len as u64) as usize;
        let mut output = Vec::with_capacity(actual_len);
        let mut remaining = actual_len;
        let mut cursor = offset;

        while remaining > 0 {
            let page_index = cursor / PAGE_SIZE;
            let page_offset = (cursor % PAGE_SIZE) as usize;
            let page = self.read_page(page_index)?;
            if page_offset >= page.len() {
                break;
            }
            let take = (page.len() - page_offset).min(remaining);
            output.extend_from_slice(&page[page_offset..page_offset + take]);
            cursor += take as u64;
            remaining -= take;
        }

        Ok(output)
    }
}

#[derive(Clone, Debug)]
pub struct SparseLineIndex {
    total_bytes: u64,
    total_pages: usize,
    indexed_pages: usize,
    indexed_bytes: u64,
    total_newlines: u64,
    page_newlines: Vec<u32>,
    page_prefix_newlines: Vec<u64>,
    is_complete: bool,
}

impl SparseLineIndex {
    pub fn new(total_bytes: u64) -> Self {
        let total_pages = total_bytes.div_ceil(PAGE_SIZE) as usize;
        let mut page_prefix_newlines = Vec::with_capacity(total_pages + 1);
        page_prefix_newlines.push(0);
        Self {
            total_bytes,
            total_pages,
            indexed_pages: 0,
            indexed_bytes: 0,
            total_newlines: 0,
            page_newlines: Vec::with_capacity(total_pages),
            page_prefix_newlines,
            is_complete: total_bytes == 0,
        }
    }

    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    pub fn indexed_bytes(&self) -> u64 {
        self.indexed_bytes
    }

    pub fn total_newlines(&self) -> u64 {
        self.total_newlines
    }

    pub fn total_lines(&self) -> u64 {
        if self.total_bytes == 0 {
            1
        } else {
            self.total_newlines + 1
        }
    }

    pub fn is_complete(&self) -> bool {
        self.is_complete
    }

    pub fn estimated_total_lines(&self) -> u64 {
        if self.is_complete {
            return self.total_lines();
        }
        if self.indexed_bytes == 0 {
            return (self.total_bytes / 80).max(1);
        }
        let ratio = self.total_bytes as f64 / self.indexed_bytes as f64;
        ((self.total_newlines as f64 * ratio).ceil() as u64).max(self.total_newlines + 1)
    }

    /// Scans up to `max_bytes_this_batch` bytes sequentially from `file` using SIMD `memchr`.
    /// Returns `Ok(true)` once the entire file is indexed.
    pub fn index_batch(
        &mut self,
        file: &File,
        max_bytes_this_batch: u64,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        if self.is_complete {
            return Ok(true);
        }

        let chunk_capacity = (INDEX_CHUNK_PAGES as u64 * PAGE_SIZE) as usize;
        let mut buffer = vec![0u8; chunk_capacity];
        let mut bytes_processed = 0u64;

        while self.indexed_pages < self.total_pages && bytes_processed < max_bytes_this_batch {
            if cancel.load(Ordering::Relaxed) {
                return Ok(false);
            }

            let start_offset = self.indexed_pages as u64 * PAGE_SIZE;
            let remaining_file = self.total_bytes.saturating_sub(start_offset);
            let remaining_batch = max_bytes_this_batch.saturating_sub(bytes_processed);
            let to_read = remaining_file
                .min(remaining_batch)
                .min(chunk_capacity as u64) as usize;
            if to_read == 0 {
                break;
            }

            let mut filled = 0usize;
            while filled < to_read {
                let bytes_read = file.read_at(&mut buffer[filled..to_read], start_offset + filled as u64)?;
                if bytes_read == 0 {
                    break;
                }
                filled += bytes_read;
            }
            if filled == 0 {
                break;
            }

            let mut offset_in_buf = 0usize;
            while offset_in_buf < filled && self.indexed_pages < self.total_pages {
                let page_end = (offset_in_buf + PAGE_SIZE as usize).min(filled);
                let slice = &buffer[offset_in_buf..page_end];
                let count = memchr_iter(b'\n', slice).count() as u32;
                self.page_newlines.push(count);
                self.total_newlines += count as u64;
                self.page_prefix_newlines.push(self.total_newlines);
                self.indexed_pages += 1;
                self.indexed_bytes += slice.len() as u64;
                offset_in_buf = page_end;
            }

            bytes_processed += filled as u64;
        }

        if self.indexed_pages >= self.total_pages || self.indexed_bytes >= self.total_bytes {
            self.is_complete = true;
        }

        Ok(self.is_complete)
    }

    pub fn index_all(&mut self, file: &File) -> Result<()> {
        let cancel = AtomicBool::new(false);
        while !self.index_batch(file, 64 * 1024 * 1024, &cancel)? {}
        Ok(())
    }

    /// Counts `\n` bytes inside `range` of the original file in O(1) using page prefix sums
    /// plus at most two partial 64 KiB boundary pages.
    pub fn count_newlines_in_range(&self, file: &PagedFile, range: Range<u64>) -> Result<u64> {
        if range.start >= range.end {
            return Ok(0);
        }
        let start_page = (range.start / PAGE_SIZE) as usize;
        let end_page = ((range.end - 1) / PAGE_SIZE) as usize;

        if end_page < self.indexed_pages {
            if start_page == end_page {
                let page = file.read_page(start_page as u64)?;
                let lo = (range.start % PAGE_SIZE) as usize;
                let hi = (range.end - start_page as u64 * PAGE_SIZE).min(page.len() as u64) as usize;
                return Ok(memchr_iter(b'\n', &page[lo.min(page.len())..hi]).count() as u64);
            }

            let mut total = 0u64;
            let first_offset = (range.start % PAGE_SIZE) as usize;
            if first_offset == 0 {
                total += self.page_newlines[start_page] as u64;
            } else {
                let page = file.read_page(start_page as u64)?;
                total += memchr_iter(b'\n', &page[first_offset.min(page.len())..]).count() as u64;
            }

            if end_page > start_page + 1 {
                total += self.page_prefix_newlines[end_page]
                    - self.page_prefix_newlines[start_page + 1];
            }

            let last_end = (range.end - end_page as u64 * PAGE_SIZE) as usize;
            if last_end == PAGE_SIZE as usize {
                total += self.page_newlines[end_page] as u64;
            } else {
                let page = file.read_page(end_page as u64)?;
                total += memchr_iter(b'\n', &page[..last_end.min(page.len())]).count() as u64;
            }

            return Ok(total);
        }

        // Fallback for ranges not yet indexed
        let mut total = 0u64;
        let mut cursor = range.start;
        while cursor < range.end {
            let page_index = cursor / PAGE_SIZE;
            let page = file.read_page(page_index)?;
            let lo = (cursor % PAGE_SIZE) as usize;
            let hi = (range.end - page_index * PAGE_SIZE).min(page.len() as u64) as usize;
            if lo < hi {
                total += memchr_iter(b'\n', &page[lo..hi]).count() as u64;
                cursor += (hi - lo) as u64;
            } else {
                break;
            }
        }
        Ok(total)
    }

    /// Finds the byte offset of the start of 0-based `target_line` inside `range` of the original file.
    /// `target_line == 0` returns `Some(range.start)`.
    pub fn nth_line_start_in_range(
        &self,
        file: &PagedFile,
        range: Range<u64>,
        target_line: u64,
    ) -> Result<Option<u64>> {
        if target_line == 0 {
            return Ok(Some(range.start));
        }
        if range.start >= range.end {
            return Ok(None);
        }

        let start_page = (range.start / PAGE_SIZE) as usize;
        let end_page = ((range.end - 1) / PAGE_SIZE) as usize;

        if end_page < self.indexed_pages {
            let newlines_before_start = self.newlines_before_offset(file, range.start)?;
            let target_global_newline = newlines_before_start + target_line;
            if target_global_newline > self.total_newlines {
                return Ok(None);
            }

            // Binary search page whose cumulative newlines >= target_global_newline
            let page_idx = self
                .page_prefix_newlines
                .partition_point(|&count| count < target_global_newline)
                .saturating_sub(1);
            if page_idx < start_page || page_idx > end_page {
                return Ok(None);
            }

            let needed_in_page = target_global_newline - self.page_prefix_newlines[page_idx];
            let page = file.read_page(page_idx as u64)?;
            let mut seen = 0u64;
            for pos in memchr_iter(b'\n', &page) {
                seen += 1;
                if seen == needed_in_page {
                    let line_start = page_idx as u64 * PAGE_SIZE + pos as u64 + 1;
                    if line_start <= range.end {
                        return Ok(Some(line_start));
                    }
                    return Ok(None);
                }
            }
            return Ok(None);
        }

        // Fallback linear scan if index hasn't reached `end_page` yet
        let mut remaining_newlines = target_line;
        let mut cursor = range.start;
        while cursor < range.end {
            let page_index = cursor / PAGE_SIZE;
            let page = file.read_page(page_index)?;
            let lo = (cursor % PAGE_SIZE) as usize;
            let hi = (range.end - page_index * PAGE_SIZE).min(page.len() as u64) as usize;
            if lo >= hi {
                break;
            }
            for rel_pos in memchr_iter(b'\n', &page[lo..hi]) {
                remaining_newlines -= 1;
                if remaining_newlines == 0 {
                    return Ok(Some(page_index * PAGE_SIZE + (lo + rel_pos) as u64 + 1));
                }
            }
            cursor = page_index * PAGE_SIZE + hi as u64;
        }
        Ok(None)
    }

    pub fn newlines_before_offset(&self, file: &PagedFile, offset: u64) -> Result<u64> {
        if offset == 0 {
            return Ok(0);
        }
        let clamped = offset.min(self.total_bytes);
        let page_index = (clamped / PAGE_SIZE) as usize;
        let offset_in_page = (clamped % PAGE_SIZE) as usize;

        if page_index < self.indexed_pages {
            let mut total = self.page_prefix_newlines[page_index];
            if offset_in_page > 0 {
                let page = file.read_page(page_index as u64)?;
                total +=
                    memchr_iter(b'\n', &page[..offset_in_page.min(page.len())]).count() as u64;
            }
            return Ok(total);
        }

        self.count_newlines_in_range(file, 0..clamped)
    }
}
