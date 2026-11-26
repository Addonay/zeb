use crate::paged_file::{PagedFile, SparseLineIndex};
use anyhow::{Context as _, Result};
use collections::sum_tree::{Bias, ContextLessSummary, Dimension, Item, SeekTarget, SumTree};
use memchr::{memchr_iter, memmem};
use parking_lot::{Mutex, RwLock};
use std::io::Write as _;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub const MAX_RENDERED_LINE_BYTES: usize = 8 * 1024;
const STREAM_CHUNK_SIZE: usize = 1024 * 1024;
const MAX_UNDO_HISTORY: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PieceSource {
    Original,
    Added,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Piece {
    pub source: PieceSource,
    pub start: u64,
    pub len: u64,
    pub newlines: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PieceSummary {
    pub byte_len: u64,
    pub newline_count: u64,
}

impl ContextLessSummary for PieceSummary {
    fn zero() -> Self {
        Self::default()
    }

    fn add_summary(&mut self, summary: &Self) {
        self.byte_len += summary.byte_len;
        self.newline_count += summary.newline_count;
    }
}

impl Item for Piece {
    type Summary = PieceSummary;

    fn summary(&self, (): ()) -> Self::Summary {
        PieceSummary {
            byte_len: self.len,
            newline_count: self.newlines,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct ByteOffset(u64);

impl<'a> Dimension<'a, PieceSummary> for ByteOffset {
    fn zero((): ()) -> Self {
        Self(0)
    }

    fn add_summary(&mut self, summary: &'a PieceSummary, (): ()) {
        self.0 += summary.byte_len;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct NewlineOffset(u64);

impl<'a> Dimension<'a, PieceSummary> for NewlineOffset {
    fn zero((): ()) -> Self {
        Self(0)
    }

    fn add_summary(&mut self, summary: &'a PieceSummary, (): ()) {
        self.0 += summary.newline_count;
    }
}

impl<'a> SeekTarget<'a, PieceSummary, PieceSummary> for ByteOffset {
    fn cmp(&self, cursor_location: &PieceSummary, (): ()) -> std::cmp::Ordering {
        self.0.cmp(&cursor_location.byte_len)
    }
}

impl<'a> SeekTarget<'a, PieceSummary, PieceSummary> for NewlineOffset {
    fn cmp(&self, cursor_location: &PieceSummary, (): ()) -> std::cmp::Ordering {
        self.0.cmp(&cursor_location.newline_count)
    }
}

#[derive(Clone, Debug)]
pub struct LineSlice {
    pub line_number: u64,
    pub byte_range: Range<u64>,
    pub text: String,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchMatch {
    pub byte_offset: u64,
    pub byte_len: usize,
    pub line_number: u64,
    pub preview: String,
}

pub struct PieceTree {
    original_file: Arc<PagedFile>,
    line_index: Arc<RwLock<SparseLineIndex>>,
    add_buffer: Arc<Mutex<Vec<u8>>>,
    pieces: SumTree<Piece>,
    undo_stack: Vec<SumTree<Piece>>,
    redo_stack: Vec<SumTree<Piece>>,
    dirty: bool,
    index_applied: bool,
}

impl PieceTree {
    pub fn new(original_file: Arc<PagedFile>, line_index: Arc<RwLock<SparseLineIndex>>) -> Self {
        let file_len = original_file.len();
        let mut pieces = SumTree::new(());
        let index_complete = line_index.read().is_complete();
        let initial_newlines = if index_complete {
            line_index.read().total_newlines()
        } else {
            0
        };
        if file_len > 0 {
            pieces.push(
                Piece {
                    source: PieceSource::Original,
                    start: 0,
                    len: file_len,
                    newlines: initial_newlines,
                },
                (),
            );
        }

        Self {
            original_file,
            line_index,
            add_buffer: Arc::new(Mutex::new(Vec::new())),
            pieces,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            dirty: false,
            index_applied: index_complete,
        }
    }

    pub fn original_file(&self) -> &Arc<PagedFile> {
        &self.original_file
    }

    pub fn line_index(&self) -> &Arc<RwLock<SparseLineIndex>> {
        &self.line_index
    }

    /// Refreshes exact newline counts on all Original pieces once the background sparse index completes.
    pub fn sync_line_index(&mut self) -> Result<bool> {
        if self.index_applied {
            return Ok(false);
        }
        let is_complete = self.line_index.read().is_complete();
        if !is_complete {
            return Ok(false);
        }

        let index = self.line_index.read();
        let mut rebuilt = SumTree::new(());
        for piece in self.pieces.iter() {
            let mut updated = *piece;
            if updated.source == PieceSource::Original {
                updated.newlines =
                    index.count_newlines_in_range(&self.original_file, updated.start..updated.start + updated.len)?;
            }
            rebuilt.push(updated, ());
        }
        self.pieces = rebuilt;
        self.index_applied = true;
        Ok(true)
    }

    pub fn byte_len(&self) -> u64 {
        self.pieces.summary().byte_len
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn is_indexed(&self) -> bool {
        self.index_applied || self.line_index.read().is_complete()
    }

    pub fn line_count(&self) -> u64 {
        if self.byte_len() == 0 {
            return 1;
        }
        if self.index_applied {
            self.pieces.summary().newline_count + 1
        } else {
            self.line_index.read().estimated_total_lines()
        }
    }

    pub fn piece_count(&self) -> usize {
        self.pieces.iter().count()
    }

    pub fn add_buffer_bytes(&self) -> usize {
        self.add_buffer.lock().len()
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    fn count_newlines_in_piece(&self, source: PieceSource, range: Range<u64>) -> Result<u64> {
        if range.start >= range.end {
            return Ok(0);
        }
        match source {
            PieceSource::Original => self
                .line_index
                .read()
                .count_newlines_in_range(&self.original_file, range),
            PieceSource::Added => {
                let guard = self.add_buffer.lock();
                let lo = (range.start as usize).min(guard.len());
                let hi = (range.end as usize).min(guard.len());
                Ok(memchr_iter(b'\n', &guard[lo..hi]).count() as u64)
            }
        }
    }

    fn push_undo_snapshot(&mut self) {
        if self.undo_stack.len() >= MAX_UNDO_HISTORY {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(self.pieces.clone());
        self.redo_stack.clear();
    }

    pub fn undo(&mut self) -> bool {
        if let Some(previous) = self.undo_stack.pop() {
            let current = std::mem::replace(&mut self.pieces, previous);
            self.redo_stack.push(current);
            self.dirty = !self.undo_stack.is_empty();
            true
        } else {
            false
        }
    }

    pub fn redo(&mut self) -> bool {
        if let Some(next) = self.redo_stack.pop() {
            let current = std::mem::replace(&mut self.pieces, next);
            self.undo_stack.push(current);
            self.dirty = true;
            true
        } else {
            false
        }
    }

    pub fn insert(&mut self, byte_offset: u64, text: &str) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        let clamped_offset = byte_offset.min(self.byte_len());
        self.push_undo_snapshot();

        let bytes = text.as_bytes();
        let added_start = {
            let mut guard = self.add_buffer.lock();
            let start = guard.len() as u64;
            guard.extend_from_slice(bytes);
            start
        };
        let new_piece = Piece {
            source: PieceSource::Added,
            start: added_start,
            len: bytes.len() as u64,
            newlines: memchr_iter(b'\n', bytes).count() as u64,
        };

        let mut cursor = self.pieces.cursor::<ByteOffset>(());
        let mut new_tree = cursor.slice(&ByteOffset(clamped_offset), Bias::Right);

        if let Some(piece) = cursor.item().copied() {
            let piece_start_doc = cursor.start().0;
            let split_in_piece = clamped_offset.saturating_sub(piece_start_doc);
            if split_in_piece > 0 && split_in_piece < piece.len {
                let left_newlines = self
                    .count_newlines_in_piece(piece.source, piece.start..piece.start + split_in_piece)?;
                let right_newlines = piece.newlines.saturating_sub(left_newlines);
                new_tree.push(
                    Piece {
                        source: piece.source,
                        start: piece.start,
                        len: split_in_piece,
                        newlines: left_newlines,
                    },
                    (),
                );
                new_tree.push(new_piece, ());
                new_tree.push(
                    Piece {
                        source: piece.source,
                        start: piece.start + split_in_piece,
                        len: piece.len - split_in_piece,
                        newlines: right_newlines,
                    },
                    (),
                );
                cursor.next();
            } else {
                new_tree.push(new_piece, ());
            }
        } else {
            new_tree.push(new_piece, ());
        }

        new_tree.append(cursor.suffix(), ());
        drop(cursor);
        self.pieces = new_tree;
        self.dirty = true;
        Ok(())
    }

    pub fn delete(&mut self, range: Range<u64>) -> Result<()> {
        let total_len = self.byte_len();
        let start = range.start.min(total_len);
        let end = range.end.min(total_len);
        if start >= end {
            return Ok(());
        }
        self.push_undo_snapshot();

        let mut cursor = self.pieces.cursor::<ByteOffset>(());
        let mut new_tree = cursor.slice(&ByteOffset(start), Bias::Right);

        if let Some(piece) = cursor.item().copied() {
            let piece_doc_start = cursor.start().0;
            let keep_left = start.saturating_sub(piece_doc_start);
            if keep_left > 0 {
                let left_newlines =
                    self.count_newlines_in_piece(piece.source, piece.start..piece.start + keep_left)?;
                new_tree.push(
                    Piece {
                        source: piece.source,
                        start: piece.start,
                        len: keep_left,
                        newlines: left_newlines,
                    },
                    (),
                );
            }
        }

        cursor.seek(&ByteOffset(end), Bias::Right);
        if let Some(piece) = cursor.item().copied() {
            let piece_doc_start = cursor.start().0;
            let cut_right = end.saturating_sub(piece_doc_start);
            if cut_right > 0 && cut_right < piece.len {
                let right_start = piece.start + cut_right;
                let right_len = piece.len - cut_right;
                let right_newlines =
                    self.count_newlines_in_piece(piece.source, right_start..right_start + right_len)?;
                new_tree.push(
                    Piece {
                        source: piece.source,
                        start: right_start,
                        len: right_len,
                        newlines: right_newlines,
                    },
                    (),
                );
                cursor.next();
            }
        }

        new_tree.append(cursor.suffix(), ());
        drop(cursor);
        self.pieces = new_tree;
        self.dirty = true;
        Ok(())
    }

    pub fn replace_range(&mut self, range: Range<u64>, replacement: &str) -> Result<()> {
        let total_len = self.byte_len();
        let start = range.start.min(total_len);
        let end = range.end.min(total_len);
        if start == end && replacement.is_empty() {
            return Ok(());
        }
        self.push_undo_snapshot();

        // Build replacement directly in one undo step
        let mut cursor = self.pieces.cursor::<ByteOffset>(());
        let mut new_tree = cursor.slice(&ByteOffset(start), Bias::Right);

        if let Some(piece) = cursor.item().copied() {
            let piece_doc_start = cursor.start().0;
            let keep_left = start.saturating_sub(piece_doc_start);
            if keep_left > 0 {
                let left_newlines =
                    self.count_newlines_in_piece(piece.source, piece.start..piece.start + keep_left)?;
                new_tree.push(
                    Piece {
                        source: piece.source,
                        start: piece.start,
                        len: keep_left,
                        newlines: left_newlines,
                    },
                    (),
                );
            }
        }

        if !replacement.is_empty() {
            let bytes = replacement.as_bytes();
            let added_start = {
                let mut guard = self.add_buffer.lock();
                let pos = guard.len() as u64;
                guard.extend_from_slice(bytes);
                pos
            };
            new_tree.push(
                Piece {
                    source: PieceSource::Added,
                    start: added_start,
                    len: bytes.len() as u64,
                    newlines: memchr_iter(b'\n', bytes).count() as u64,
                },
                (),
            );
        }

        cursor.seek(&ByteOffset(end), Bias::Right);
        if let Some(piece) = cursor.item().copied() {
            let piece_doc_start = cursor.start().0;
            let cut_right = end.saturating_sub(piece_doc_start);
            if cut_right > 0 && cut_right < piece.len {
                let right_start = piece.start + cut_right;
                let right_len = piece.len - cut_right;
                let right_newlines =
                    self.count_newlines_in_piece(piece.source, right_start..right_start + right_len)?;
                new_tree.push(
                    Piece {
                        source: piece.source,
                        start: right_start,
                        len: right_len,
                        newlines: right_newlines,
                    },
                    (),
                );
                cursor.next();
            }
        }

        new_tree.append(cursor.suffix(), ());
        drop(cursor);
        self.pieces = new_tree;
        self.dirty = true;
        Ok(())
    }

    pub fn read_range(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        let total = self.byte_len();
        if offset >= total || len == 0 {
            return Ok(Vec::new());
        }
        let want = (total - offset).min(len as u64) as usize;
        let mut output = Vec::with_capacity(want);
        let mut remaining = want;
        let mut doc_cursor = offset;

        let mut cursor = self.pieces.cursor::<ByteOffset>(());
        cursor.seek(&ByteOffset(offset), Bias::Right);

        while remaining > 0 {
            let Some(piece) = cursor.item() else {
                break;
            };
            let piece_doc_start = cursor.start().0;
            let offset_in_piece = doc_cursor.saturating_sub(piece_doc_start);
            if offset_in_piece >= piece.len {
                cursor.next();
                continue;
            }
            let take = (piece.len - offset_in_piece).min(remaining as u64) as usize;
            match piece.source {
                PieceSource::Original => {
                    let bytes = self
                        .original_file
                        .read_range(piece.start + offset_in_piece, take)?;
                    output.extend_from_slice(&bytes);
                }
                PieceSource::Added => {
                    let guard = self.add_buffer.lock();
                    let lo = (piece.start + offset_in_piece) as usize;
                    let hi = (lo + take).min(guard.len());
                    output.extend_from_slice(&guard[lo..hi]);
                }
            }
            doc_cursor += take as u64;
            remaining -= take;
            cursor.next();
        }

        Ok(output)
    }

    /// Resolves the starting byte offset of 0-based `target_line`.
    pub fn line_to_byte_offset(&self, target_line: u64) -> Result<Option<u64>> {
        if target_line == 0 {
            return Ok(Some(0));
        }
        if !self.index_applied {
            // While background indexing is in progress and file is unedited (single Original piece),
            // consult SparseLineIndex directly for already-indexed pages or fallback scan.
            if let Some(piece) = self.pieces.first() {
                if piece.source == PieceSource::Original && self.piece_count() == 1 {
                    return self.line_index.read().nth_line_start_in_range(
                        &self.original_file,
                        piece.start..piece.start + piece.len,
                        target_line,
                    );
                }
            }
        }

        if target_line > self.pieces.summary().newline_count {
            return Ok(None);
        }

        let mut cursor = self.pieces.cursor::<PieceSummary>(());
        cursor.seek(&NewlineOffset(target_line), Bias::Left);

        let Some(piece) = cursor.item() else {
            return Ok(None);
        };
        let PieceSummary {
            byte_len: piece_doc_start,
            newline_count: newlines_before,
        } = *cursor.start();
        let needed_in_piece = target_line.saturating_sub(newlines_before);
        if needed_in_piece == 0 {
            return Ok(Some(piece_doc_start));
        }

        match piece.source {
            PieceSource::Original => {
                let offset = self.line_index.read().nth_line_start_in_range(
                    &self.original_file,
                    piece.start..piece.start + piece.len,
                    needed_in_piece,
                )?;
                Ok(offset.map(|file_off| piece_doc_start + (file_off - piece.start)))
            }
            PieceSource::Added => {
                let guard = self.add_buffer.lock();
                let lo = piece.start as usize;
                let hi = (piece.start + piece.len) as usize;
                let slice = &guard[lo.min(guard.len())..hi.min(guard.len())];
                let mut seen = 0u64;
                for pos in memchr_iter(b'\n', slice) {
                    seen += 1;
                    if seen == needed_in_piece {
                        return Ok(Some(piece_doc_start + pos as u64 + 1));
                    }
                }
                Ok(None)
            }
        }
    }

    pub fn byte_offset_to_line(&self, offset: u64) -> Result<u64> {
        let clamped = offset.min(self.byte_len());
        if clamped == 0 {
            return Ok(0);
        }
        if !self.index_applied && self.piece_count() == 1 {
            if let Some(piece) = self.pieces.first() {
                if piece.source == PieceSource::Original {
                    return self
                        .line_index
                        .read()
                        .newlines_before_offset(&self.original_file, clamped);
                }
            }
        }

        let mut cursor = self.pieces.cursor::<PieceSummary>(());
        cursor.seek(&ByteOffset(clamped), Bias::Right);
        let PieceSummary {
            byte_len: piece_doc_start,
            newline_count: newlines_before,
        } = *cursor.start();
        let Some(piece) = cursor.item() else {
            return Ok(self.pieces.summary().newline_count);
        };
        let within = clamped.saturating_sub(piece_doc_start);
        let extra =
            self.count_newlines_in_piece(piece.source, piece.start..piece.start + within)?;
        Ok(newlines_before + extra)
    }

    /// Reads `count` visible lines starting at 0-based `start_line`.
    /// Only touches the exact pages covering the visible viewport!
    pub fn read_lines(&self, start_line: u64, count: usize) -> Result<Vec<LineSlice>> {
        if count == 0 {
            return Ok(Vec::new());
        }
        let Some(start_offset) = self.line_to_byte_offset(start_line)? else {
            return Ok(Vec::new());
        };
        let total_len = self.byte_len();
        if start_offset > total_len {
            return Ok(Vec::new());
        }

        let mut result = Vec::with_capacity(count);
        let mut current_line = start_line;
        let mut cursor_offset = start_offset;
        let read_window = (count * 512).clamp(16 * 1024, 512 * 1024);

        while result.len() < count && cursor_offset <= total_len {
            if cursor_offset == total_len {
                if result.is_empty() && total_len == 0 {
                    result.push(LineSlice {
                        line_number: 0,
                        byte_range: 0..0,
                        text: String::new(),
                        truncated: false,
                    });
                }
                break;
            }

            let chunk = self.read_range(cursor_offset, read_window)?;
            if chunk.is_empty() {
                break;
            }

            let mut line_start_in_chunk = 0usize;
            for nl_pos in memchr_iter(b'\n', &chunk) {
                let raw_line = &chunk[line_start_in_chunk..nl_pos];
                let raw_without_cr = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
                let truncated = raw_without_cr.len() > MAX_RENDERED_LINE_BYTES;
                let visible_bytes = if truncated {
                    &raw_without_cr[..MAX_RENDERED_LINE_BYTES]
                } else {
                    raw_without_cr
                };
                let line_byte_start = cursor_offset + line_start_in_chunk as u64;
                let line_byte_end = cursor_offset + nl_pos as u64;
                result.push(LineSlice {
                    line_number: current_line,
                    byte_range: line_byte_start..line_byte_end,
                    text: String::from_utf8_lossy(visible_bytes).into_owned(),
                    truncated,
                });
                current_line += 1;
                line_start_in_chunk = nl_pos + 1;
                if result.len() >= count {
                    break;
                }
            }

            if result.len() >= count {
                break;
            }

            // Remaining tail of chunk without newline
            let tail_len = chunk.len() - line_start_in_chunk;
            let tail_doc_start = cursor_offset + line_start_in_chunk as u64;
            let chunk_end_doc = cursor_offset + chunk.len() as u64;

            if chunk_end_doc >= total_len {
                if tail_len > 0 {
                    let raw = &chunk[line_start_in_chunk..];
                    let raw_without_cr = raw.strip_suffix(b"\r").unwrap_or(raw);
                    let truncated = raw_without_cr.len() > MAX_RENDERED_LINE_BYTES;
                    let visible = if truncated {
                        &raw_without_cr[..MAX_RENDERED_LINE_BYTES]
                    } else {
                        raw_without_cr
                    };
                    result.push(LineSlice {
                        line_number: current_line,
                        byte_range: tail_doc_start..total_len,
                        text: String::from_utf8_lossy(visible).into_owned(),
                        truncated,
                    });
                }
                break;
            }

            if line_start_in_chunk == 0 {
                // Single line longer than `read_window`: emit truncated preview and skip to next newline
                let raw = &chunk[..chunk.len().min(MAX_RENDERED_LINE_BYTES)];
                let next_nl = self.find_next_newline(chunk_end_doc)?;
                let line_end = next_nl.unwrap_or(total_len);
                result.push(LineSlice {
                    line_number: current_line,
                    byte_range: cursor_offset..line_end,
                    text: String::from_utf8_lossy(raw).into_owned(),
                    truncated: true,
                });
                current_line += 1;
                cursor_offset = match next_nl {
                    Some(nl) => nl + 1,
                    None => break,
                };
            } else {
                cursor_offset = tail_doc_start;
            }
        }

        Ok(result)
    }

    fn find_next_newline(&self, start_offset: u64) -> Result<Option<u64>> {
        let total = self.byte_len();
        let mut cursor = start_offset;
        while cursor < total {
            let chunk = self.read_range(cursor, 256 * 1024)?;
            if chunk.is_empty() {
                return Ok(None);
            }
            if let Some(pos) = memchr::memchr(b'\n', &chunk) {
                return Ok(Some(cursor + pos as u64));
            }
            cursor += chunk.len() as u64;
        }
        Ok(None)
    }

    /// Streams the entire edited document to a sibling temp file in 1 MiB chunks
    /// and atomically replaces `target_path` without ever loading the file into RAM.
    pub fn save_atomic(&self, target_path: &Path) -> Result<()> {
        let parent = target_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let mut temp_file = tempfile::NamedTempFile::new_in(parent)
            .with_context(|| format!("failed to create temp file in {}", parent.display()))?;

        let total = self.byte_len();
        let mut offset = 0u64;
        while offset < total {
            let chunk = self.read_range(offset, STREAM_CHUNK_SIZE)?;
            if chunk.is_empty() {
                break;
            }
            temp_file
                .write_all(&chunk)
                .with_context(|| format!("failed to write to {}", target_path.display()))?;
            offset += chunk.len() as u64;
        }

        temp_file
            .as_file()
            .sync_all()
            .with_context(|| format!("failed to fsync {}", target_path.display()))?;
        temp_file
            .persist(target_path)
            .map_err(|error| error.error)
            .with_context(|| format!("failed to persist {}", target_path.display()))?;
        Ok(())
    }

    /// Streams across the entire PieceTree in 1 MiB chunks using SIMD `memmem`,
    /// finding up to `max_matches` hits with constant ~2 MiB RAM usage.
    pub fn search_streaming(
        &self,
        query: &str,
        case_sensitive: bool,
        max_matches: usize,
        cancel: &AtomicBool,
        on_progress: impl Fn(u64, u64),
    ) -> Result<Vec<SearchMatch>> {
        if query.is_empty() || max_matches == 0 {
            return Ok(Vec::new());
        }

        let needle_bytes: Vec<u8> = if case_sensitive {
            query.as_bytes().to_vec()
        } else {
            query.to_lowercase().into_bytes()
        };
        let needle_len = needle_bytes.len();
        let finder = memmem::Finder::new(&needle_bytes);

        let total = self.byte_len();
        let overlap = needle_len.saturating_sub(1);
        let mut matches = Vec::new();
        let mut doc_offset = 0u64;
        let mut running_line = 0u64;
        let mut carry = Vec::<u8>::new();
        let mut carry_doc_start = 0u64;

        while doc_offset < total && matches.len() < max_matches {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let chunk = self.read_range(doc_offset, STREAM_CHUNK_SIZE)?;
            if chunk.is_empty() {
                break;
            }

            let combined: Vec<u8>;
            let haystack_raw: &[u8];
            let base_offset: u64;
            let carry_len = carry.len();
            if carry.is_empty() {
                haystack_raw = &chunk;
                base_offset = doc_offset;
            } else {
                combined = [carry.as_slice(), chunk.as_slice()].concat();
                haystack_raw = &combined;
                base_offset = carry_doc_start;
            }

            let lowered: Vec<u8>;
            let haystack: &[u8] = if case_sensitive {
                haystack_raw
            } else {
                lowered = haystack_raw.iter().map(|b| b.to_ascii_lowercase()).collect();
                &lowered
            };

            let mut scan_pos = 0usize;
            while let Some(rel) = finder.find(&haystack[scan_pos..]) {
                let hit_pos = scan_pos + rel;
                let hit_doc_offset = base_offset + hit_pos as u64;

                // Deduplicate hits that fell entirely inside the carry overlap from previous chunk
                if hit_pos + needle_len > carry_len || carry_len == 0 {
                    let line_number = if hit_pos >= carry_len {
                        running_line
                            + memchr_iter(b'\n', &chunk[..(hit_pos - carry_len).min(chunk.len())])
                                .count() as u64
                    } else {
                        running_line.saturating_sub(
                            memchr_iter(b'\n', &haystack_raw[hit_pos..carry_len]).count() as u64,
                        )
                    };

                    let preview_start = haystack_raw[..hit_pos]
                        .iter()
                        .rposition(|&b| b == b'\n')
                        .map(|p| p + 1)
                        .unwrap_or(hit_pos.saturating_sub(40));
                    let preview_end = haystack_raw[hit_pos..]
                        .iter()
                        .position(|&b| b == b'\n')
                        .map(|p| hit_pos + p)
                        .unwrap_or((hit_pos + needle_len + 60).min(haystack_raw.len()));
                    let clamped_end = preview_end.min(preview_start + 160);
                    let preview = String::from_utf8_lossy(&haystack_raw[preview_start..clamped_end])
                        .trim_end_matches('\r')
                        .to_string();

                    matches.push(SearchMatch {
                        byte_offset: hit_doc_offset,
                        byte_len: needle_len,
                        line_number,
                        preview,
                    });
                    if matches.len() >= max_matches {
                        break;
                    }
                }
                scan_pos = hit_pos + needle_len.max(1);
            }

            running_line += memchr_iter(b'\n', &chunk).count() as u64;
            doc_offset += chunk.len() as u64;
            on_progress(doc_offset, total);

            if overlap > 0 {
                let keep = overlap.min(haystack_raw.len());
                carry = haystack_raw[haystack_raw.len() - keep..].to_vec();
                carry_doc_start = doc_offset - keep as u64;
            }
        }

        Ok(matches)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paged_file::DEFAULT_MAX_CACHED_PAGES;

    #[test]
    fn test_paged_piece_tree_edits_undo_redo_and_save() -> Result<()> {
        let mut temp = tempfile::NamedTempFile::new()?;
        for row in 0..5_000 {
            writeln!(temp, "id_{row},alice_{row},value_{}", row * 10)?;
        }
        temp.flush()?;

        let paged = Arc::new(PagedFile::open(temp.path(), DEFAULT_MAX_CACHED_PAGES)?);
        let mut index = SparseLineIndex::new(paged.len());
        index.index_all(&paged.file_handle())?;
        let index = Arc::new(RwLock::new(index));
        let mut tree = PieceTree::new(paged, index);

        assert_eq!(tree.line_count(), 5_001);
        let lines = tree.read_lines(4_998, 2)?;
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].text, "id_4998,alice_4998,value_49980");
        assert_eq!(lines[1].text, "id_4999,alice_4999,value_49990");

        // Replace line 100
        let line_100 = &tree.read_lines(100, 1)?[0];
        let range = line_100.byte_range.clone();
        tree.replace_range(range, "id_100,MODIFIED_ROW,999999")?;
        assert!(tree.is_dirty());
        assert_eq!(
            tree.read_lines(100, 1)?[0].text,
            "id_100,MODIFIED_ROW,999999"
        );
        assert_eq!(tree.read_lines(101, 1)?[0].text, "id_101,alice_101,value_1010");

        // Streaming search finds modified row
        let cancel = AtomicBool::new(false);
        let hits = tree.search_streaming("MODIFIED_ROW", true, 10, &cancel, |_, _| {})?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line_number, 100);

        // Undo & redo
        assert!(tree.undo());
        assert_eq!(tree.read_lines(100, 1)?[0].text, "id_100,alice_100,value_1000");
        assert!(tree.redo());
        assert_eq!(
            tree.read_lines(100, 1)?[0].text,
            "id_100,MODIFIED_ROW,999999"
        );

        // Atomic streaming save
        let out_file = tempfile::NamedTempFile::new()?;
        tree.save_atomic(out_file.path())?;
        let saved_paged = Arc::new(PagedFile::open(out_file.path(), 32)?);
        let mut saved_idx = SparseLineIndex::new(saved_paged.len());
        saved_idx.index_all(&saved_paged.file_handle())?;
        let saved_tree = PieceTree::new(saved_paged, Arc::new(RwLock::new(saved_idx)));
        assert_eq!(
            saved_tree.read_lines(100, 1)?[0].text,
            "id_100,MODIFIED_ROW,999999"
        );
        assert_eq!(saved_tree.line_count(), 5_001);
        Ok(())
    }

    #[test]
    fn test_bounded_memory_on_100mb_csv() -> Result<()> {
        let mut temp = tempfile::NamedTempFile::new()?;
        // Build a ~100 MiB CSV using repeated 1 MiB blocks
        let mut block = String::with_capacity(1024 * 1024);
        let mut row_id = 0u64;
        while block.len() < 1024 * 1024 {
            block.push_str(&format!(
                "{row_id},\"customer_{row_id}\",2026-11-26T12:00:00Z,12345.67,ACTIVE\n"
            ));
            row_id += 1;
        }
        let rows_per_block = row_id;
        for _ in 0..100 {
            temp.write_all(block.as_bytes())?;
        }
        temp.flush()?;

        // Cap cache at 16 pages = 1 MiB RAM for a 100 MiB file!
        let paged = Arc::new(PagedFile::open(temp.path(), 16)?);
        assert!(paged.len() >= 100 * 1024 * 1024);
        assert_eq!(paged.cache_stats().cached_pages, 0);

        let mut index = SparseLineIndex::new(paged.len());
        index.index_all(&paged.file_handle())?;
        assert_eq!(index.total_newlines(), rows_per_block * 100);

        let tree = PieceTree::new(Arc::clone(&paged), Arc::new(RwLock::new(index)));
        // Jump straight to line ~1,000,000 near the end of the 100 MiB file
        let target_line = rows_per_block * 90 + 7;
        let lines = tree.read_lines(target_line, 25)?;
        assert_eq!(lines.len(), 25);
        assert!(lines[0].text.starts_with("7,\"customer_7\""));
        // Verify LRU cache never exceeded the 16-page (1 MiB) RAM cap!
        assert!(paged.cache_stats().cached_pages <= 16);
        Ok(())
    }
}
