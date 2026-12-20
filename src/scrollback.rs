use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
#[cfg(unix)]
#[cfg(unix)]
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::config::ColorPalette;

/// Number of lines stored in each compressed disk chunk.
pub const CHUNK_SIZE: usize = 256;

/// Default maximum compressed cold scrollback bytes per pane (two 16 MiB segments).
pub const DEFAULT_MAX_COLD_BYTES: u64 = 32 * 1024 * 1024;

/// Default line cap per pane: none, the byte cap bounds the history (compressed text fits millions
/// of lines in it).
pub const DEFAULT_MAX_COLD_LINES: usize = usize::MAX;

/// Maximum number of decompressed chunks kept in the in-memory LRU cache.
const CACHE_CAPACITY: usize = 4;

/// Cap on one pane's saved scrollback file; the oldest chunks are dropped beyond it.
pub const MAX_SAVED_BYTES: u64 = 10 * 1024 * 1024;

/// Header of a saved scrollback file, followed by `[line_count u32][len u32][LZ4 chunk]` records.
const SAVED_MAGIC: &[u8] = b"BLIQSB01";

/// Upper bound on a chunk's decompressed size, so a corrupt length prefix cannot request a huge
/// allocation (256 rows of even very wide, heavily styled lines stay far below it).
const MAX_RAW_CHUNK_BYTES: usize = 16 * 1024 * 1024;
/// Saved files stay near `MAX_SAVED_BYTES`, though the newest chunk is kept whatever its size.
const MAX_LOAD_BYTES: u64 = MAX_SAVED_BYTES + 2 * MAX_RAW_CHUNK_BYTES as u64;

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RgbColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl RgbColor {
    pub const fn from_triple([r, g, b]: [u8; 3]) -> Self {
        Self { r, g, b }
    }
}

/// Palette-relative or explicit RGB color stored in scrollback so theme changes recolor history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StoredColor {
    #[default]
    Default,
    DefaultFg,
    DefaultBg,
    Ansi(u8),
    DimAnsi(u8),
    Rgb(RgbColor),
}

impl StoredColor {
    pub fn resolve(self, palette: &ColorPalette) -> Option<RgbColor> {
        match self {
            Self::Default => None,
            Self::DefaultFg => Some(RgbColor::from_triple(palette.fg)),
            Self::DefaultBg => Some(RgbColor::from_triple(palette.bg)),
            Self::Ansi(idx) => palette
                .ansi_16
                .get(usize::from(idx))
                .copied()
                .map(RgbColor::from_triple),
            Self::DimAnsi(idx) => {
                palette
                    .ansi_16
                    .get(usize::from(idx))
                    .map(|&[r, g, b]| RgbColor {
                        r: (u16::from(r) * 2 / 3) as u8,
                        g: (u16::from(g) * 2 / 3) as u8,
                        b: (u16::from(b) * 2 / 3) as u8,
                    })
            }
            Self::Rgb(rgb) => Some(rgb),
        }
    }

    fn tag(self) -> u8 {
        match self {
            Self::Default => 0,
            Self::DefaultFg => 1,
            Self::DefaultBg => 2,
            Self::Ansi(_) => 3,
            Self::DimAnsi(_) => 4,
            Self::Rgb(_) => 5,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UnderlineStyle {
    #[default]
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

impl UnderlineStyle {
    pub const fn is_some(self) -> bool {
        !matches!(self, Self::None)
    }

    const fn code(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Single => 1,
            Self::Double => 2,
            Self::Curly => 3,
            Self::Dotted => 4,
            Self::Dashed => 5,
        }
    }

    const fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::None),
            1 => Some(Self::Single),
            2 => Some(Self::Double),
            3 => Some(Self::Curly),
            4 => Some(Self::Dotted),
            5 => Some(Self::Dashed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CellStyle {
    pub fg: StoredColor,
    pub bg: StoredColor,
    pub underline_color: StoredColor,
    pub bold: bool,
    pub italic: bool,
    pub underline: UnderlineStyle,
    pub dim: bool,
    pub strikeout: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyleRun {
    pub byte_len: u32,
    pub style: CellStyle,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredLine {
    pub text: String,
    pub runs: Vec<StyleRun>,
    pub wrapped: bool,
}

#[derive(Debug, Clone, Copy)]
struct ChunkMeta {
    offset: u64,
    compressed_len: u32,
}

/// Point-in-time copy of a pane's scrollback that can be written to disk without holding the PTY
/// lock: duplicated handles to the append-only segment files, their chunk index, and the newer
/// lines that are not compressed yet.
pub struct ScrollbackSnapshot {
    segments: Vec<(File, Vec<ChunkMeta>)>,
    tail: Vec<StoredLine>,
}

/// Cold, disk-spilled scrollback buffer backed by rotating unlinked LZ4-compressed temp files.
pub struct ColdScrollback {
    prev_file: Option<File>,
    curr_file: File,
    prev_chunks: Vec<ChunkMeta>,
    curr_chunks: Vec<ChunkMeta>,
    prev_lines: usize,
    curr_lines: usize,
    prev_bytes: u64,
    curr_bytes: u64,
    max_segment_bytes: u64,
    max_segment_lines: usize,
    pending: Vec<StoredLine>,
    /// LRU-ordered cache: index 0 is least recently used, last element is most recently used.
    cache: Vec<(usize, Vec<StoredLine>)>,
}

/// Positional read that leaves no shared cursor state behind on Unix; writes always seek first,
/// so the cursor that Windows `seek_read` moves is harmless.
fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    #[cfg(unix)]
    {
        file.read_exact_at(buf, offset)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        let mut done = 0;
        while let Some(rest) = buf.get_mut(done..).filter(|r| !r.is_empty()) {
            match file.seek_read(rest, offset + done as u64) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => done += n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }
}

fn create_unlinked_temp_file() -> io::Result<File> {
    let dir = std::env::temp_dir();
    let pid = std::process::id();

    loop {
        let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("bliq-scrollback-{pid}-{seq}.tmp"));
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        match opts.open(&path) {
            Ok(f) => {
                // Unlink immediately so the OS reclaims disk space even on crash.
                std::fs::remove_file(&path)?;
                return Ok(f);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
}

impl ColdScrollback {
    /// Creates a new cold scrollback buffer with default size and line limits.
    pub fn new() -> io::Result<Self> {
        Self::with_limits(DEFAULT_MAX_COLD_BYTES, DEFAULT_MAX_COLD_LINES)
    }

    /// Creates a new cold scrollback buffer rotating across two segments capped at `max_bytes` / `max_lines`.
    pub fn with_limits(max_bytes: u64, max_lines: usize) -> io::Result<Self> {
        let curr_file = create_unlinked_temp_file()?;
        Ok(Self {
            prev_file: None,
            curr_file,
            prev_chunks: Vec::new(),
            curr_chunks: Vec::new(),
            prev_lines: 0,
            curr_lines: 0,
            prev_bytes: 0,
            curr_bytes: 0,
            max_segment_bytes: (max_bytes / 2).max(1),
            max_segment_lines: (max_lines / 2).max(CHUNK_SIZE),
            pending: Vec::with_capacity(CHUNK_SIZE),
            cache: Vec::with_capacity(CACHE_CAPACITY),
        })
    }

    /// Appends an evicted line to the cold buffer, flushing a compressed chunk when full.
    pub fn push_line(&mut self, line: StoredLine) -> io::Result<()> {
        self.pending.push(line);
        if self.pending.len() >= CHUNK_SIZE {
            self.flush_pending()?;
        }
        Ok(())
    }

    /// Returns the total number of cold lines (spilled chunks plus pending in-memory lines).
    pub fn total_lines(&self) -> usize {
        self.spilled_lines() + self.pending.len()
    }

    /// Returns a reference to the cold line at `idx` (`0` is oldest, `total_lines() - 1` is newest).
    pub fn get_line(&mut self, idx: usize) -> Option<&StoredLine> {
        let spilled = self.spilled_lines();
        if idx >= spilled {
            return self.pending.get(idx - spilled);
        }

        let chunk_idx = idx / CHUNK_SIZE;
        let line_in_chunk = idx % CHUNK_SIZE;

        if self.ensure_chunk_cached(chunk_idx).is_err() {
            return None;
        }
        self.cache.last()?.1.get(line_in_chunk)
    }

    /// Visits cold scrollback lines from newest (`total_lines() - 1`) down to oldest (`0`)
    /// without disturbing file cursors or the LRU chunk cache. Stops early if `visit` returns
    /// `false`.
    pub fn for_each_line_text_rev(&self, mut visit: impl FnMut(usize, &str) -> bool) {
        let spilled = self.spilled_lines();
        for (i, line) in self.pending.iter().enumerate().rev() {
            if !visit(spilled + i, &line.text) {
                return;
            }
        }

        let mut compressed = Vec::new();
        let prev_len = self.prev_chunks.len();
        let total_chunks = prev_len + self.curr_chunks.len();
        for chunk_idx in (0..total_chunks).rev() {
            let base_idx = chunk_idx * CHUNK_SIZE;
            if let Some((_, cached)) = self.cache.iter().find(|(id, _)| *id == chunk_idx) {
                for (i, line) in cached.iter().enumerate().rev() {
                    if !visit(base_idx + i, &line.text) {
                        return;
                    }
                }
                continue;
            }

            let (file, meta) = if chunk_idx < prev_len {
                let (Some(file), Some(meta)) =
                    (&self.prev_file, self.prev_chunks.get(chunk_idx).copied())
                else {
                    continue;
                };
                (file, meta)
            } else {
                let Some(meta) = self.curr_chunks.get(chunk_idx - prev_len).copied() else {
                    continue;
                };
                (&self.curr_file, meta)
            };

            if !visit_compressed_chunk(file, meta, &mut compressed, base_idx, &mut visit) {
                return;
            }
        }
    }

    /// Drops all stored chunks, pending lines, and cached pages, truncating the backing file.
    pub fn clear(&mut self) {
        self.prev_file = None;
        self.prev_chunks.clear();
        self.curr_chunks.clear();
        self.prev_lines = 0;
        self.curr_lines = 0;
        self.prev_bytes = 0;
        self.curr_bytes = 0;
        self.pending.clear();
        self.cache.clear();
        // A fresh file rather than truncation: a running session save may still read the old one
        // through its dup'd descriptor.
        match create_unlinked_temp_file() {
            Ok(file) => self.curr_file = file,
            Err(_) => {
                let _ = self.curr_file.set_len(0);
                let _ = self.curr_file.seek(SeekFrom::Start(0));
            }
        }
    }

    /// Snapshots the spilled chunks plus the pending lines followed by `newer` (hot history and
    /// screen rows, oldest first) for `ScrollbackSnapshot::write_to`.
    pub fn snapshot(&self, newer: Vec<StoredLine>) -> io::Result<ScrollbackSnapshot> {
        let mut segments = Vec::with_capacity(2);
        if let Some(prev) = &self.prev_file {
            segments.push((prev.try_clone()?, self.prev_chunks.clone()));
        }
        segments.push((self.curr_file.try_clone()?, self.curr_chunks.clone()));
        let mut tail = self.pending.clone();
        tail.extend(newer);
        Ok(ScrollbackSnapshot { segments, tail })
    }

    /// Appends a file written by `ScrollbackSnapshot::write_to`. Full chunks are copied as they
    /// are; only a partial chunk is decoded, because every spilled chunk must hold `CHUNK_SIZE`
    /// lines for `get_line` to find them.
    pub fn load_saved(&mut self, path: &Path) -> io::Result<()> {
        self.load_saved_with_tail(path, 0).map(|_| ())
    }

    /// Loads a saved scrollback file into `self`, returning up to the last `tail_count` lines so
    /// the caller can replay them directly onto the visible terminal screen.
    pub fn load_saved_with_tail(
        &mut self,
        path: &Path,
        tail_count: usize,
    ) -> io::Result<Vec<StoredLine>> {
        let mut data = Vec::new();
        File::open(path)?
            .take(MAX_LOAD_BYTES + 1)
            .read_to_end(&mut data)?;
        if data.len() as u64 > MAX_LOAD_BYTES {
            return Err(invalid_data("scrollback file too large"));
        }
        let mut buf = data
            .strip_prefix(SAVED_MAGIC)
            .ok_or_else(|| invalid_data("not a bliq scrollback file"))?;

        let mut chunks: Vec<(usize, &[u8])> = Vec::new();
        let mut total_lines = 0usize;
        while !buf.is_empty() {
            let (Some(line_count), Some(len)) = (read_u32(&mut buf), read_u32(&mut buf)) else {
                return Err(invalid_data("truncated scrollback file"));
            };
            let chunk = take_bytes(&mut buf, len as usize)
                .ok_or_else(|| invalid_data("truncated scrollback file"))?;
            let line_count = line_count as usize;
            total_lines = total_lines.saturating_add(line_count);
            chunks.push((line_count, chunk));
        }

        let keep_in_cold = total_lines.saturating_sub(tail_count);
        let mut seen = 0usize;
        let mut tail = Vec::with_capacity(tail_count.min(total_lines));

        for (line_count, chunk) in chunks {
            if seen.saturating_add(line_count) <= keep_in_cold
                && line_count == CHUNK_SIZE
                && self.pending.is_empty()
            {
                // Decoded only to validate; the compressed bytes are reused as they are.
                if decompress_chunk(chunk)?.len() != CHUNK_SIZE {
                    return Err(invalid_data("scrollback chunk line count mismatch"));
                }
                self.append_chunk(chunk, CHUNK_SIZE)?;
            } else {
                let lines = decompress_chunk(chunk)?;
                if lines.len() != line_count {
                    return Err(invalid_data("scrollback chunk line count mismatch"));
                }
                let cold_take = keep_in_cold.saturating_sub(seen).min(lines.len());
                for (idx, line) in lines.into_iter().enumerate() {
                    if idx < cold_take {
                        self.push_line(line)?;
                    } else {
                        tail.push(line);
                    }
                }
            }
            seen = seen.saturating_add(line_count);
        }

        Ok(tail)
    }

    /// Returns total bytes occupied by compressed chunks on disk.
    pub fn compressed_bytes(&self) -> u64 {
        self.prev_bytes + self.curr_bytes
    }

    fn spilled_lines(&self) -> usize {
        self.prev_lines + self.curr_lines
    }

    fn flush_pending(&mut self) -> io::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }

        let compressed = compress_chunk(&self.pending)?;
        self.append_chunk(&compressed, self.pending.len())?;
        self.pending.clear();
        Ok(())
    }

    /// Writes one compressed chunk of `line_count` lines and rotates segments when one is full.
    fn append_chunk(&mut self, compressed: &[u8], line_count: usize) -> io::Result<()> {
        let compressed_len = u32::try_from(compressed.len())
            .map_err(|_| invalid_data("compressed chunk too large"))?;

        let offset = self.curr_bytes;
        self.curr_file.seek(SeekFrom::Start(offset))?;
        self.curr_file.write_all(compressed)?;

        self.curr_chunks.push(ChunkMeta {
            offset,
            compressed_len,
        });
        self.curr_bytes = offset + u64::from(compressed_len);
        self.curr_lines += line_count;

        if self.curr_bytes >= self.max_segment_bytes || self.curr_lines >= self.max_segment_lines {
            let new_curr = create_unlinked_temp_file()?;
            self.prev_file = Some(std::mem::replace(&mut self.curr_file, new_curr));
            self.prev_chunks = std::mem::take(&mut self.curr_chunks);
            self.prev_lines = std::mem::take(&mut self.curr_lines);
            self.prev_bytes = std::mem::take(&mut self.curr_bytes);
            self.cache.clear();
        }
        Ok(())
    }

    fn ensure_chunk_cached(&mut self, chunk_idx: usize) -> io::Result<()> {
        if let Some(pos) = self.cache.iter().position(|(id, _)| *id == chunk_idx) {
            if pos + 1 != self.cache.len() {
                let entry = self.cache.remove(pos);
                self.cache.push(entry);
            }
            return Ok(());
        }

        let prev_len = self.prev_chunks.len();
        let (file, meta) = if chunk_idx < prev_len {
            let file = self.prev_file.as_mut().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "missing prev scrollback file")
            })?;
            let meta = *self.prev_chunks.get(chunk_idx).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "chunk index out of bounds")
            })?;
            (file, meta)
        } else {
            let meta = *self.curr_chunks.get(chunk_idx - prev_len).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "chunk index out of bounds")
            })?;
            (&mut self.curr_file, meta)
        };

        file.seek(SeekFrom::Start(meta.offset))?;
        let mut compressed = vec![0u8; meta.compressed_len as usize];
        file.read_exact(&mut compressed)?;

        let lines = decompress_chunk(&compressed)?;

        if self.cache.len() >= CACHE_CAPACITY {
            self.cache.remove(0);
        }
        self.cache.push((chunk_idx, lines));
        Ok(())
    }
}

impl ScrollbackSnapshot {
    /// Writes the snapshot as a saved scrollback file (0600, atomically replaced), keeping the
    /// newest chunks that fit in `max_bytes` (at least the newest one). Spilled chunks are copied
    /// compressed with positional reads, which leave the live buffer's file offset alone.
    pub fn write_to(&self, path: &Path, max_bytes: u64) -> io::Result<()> {
        let mut newest_first: Vec<(usize, Vec<u8>)> = Vec::new();
        let mut used = 0u64;
        let mut fits = |len: usize, kept: usize| {
            let fits = kept == 0 || used + len as u64 <= max_bytes;
            if fits {
                used += len as u64;
            }
            fits
        };

        'collect: {
            for lines in self.tail.chunks(CHUNK_SIZE).rev() {
                let compressed = compress_chunk(lines)?;
                if !fits(compressed.len(), newest_first.len()) {
                    break 'collect;
                }
                newest_first.push((lines.len(), compressed));
            }
            for (file, chunks) in self.segments.iter().rev() {
                for meta in chunks.iter().rev() {
                    if !fits(meta.compressed_len as usize, newest_first.len()) {
                        break 'collect;
                    }
                    let mut compressed = vec![0u8; meta.compressed_len as usize];
                    read_exact_at(file, &mut compressed, meta.offset)?;
                    newest_first.push((CHUNK_SIZE, compressed));
                }
            }
        }

        let mut out =
            Vec::with_capacity(SAVED_MAGIC.len() + used as usize + 8 * newest_first.len());
        out.extend_from_slice(SAVED_MAGIC);
        for (line_count, compressed) in newest_first.iter().rev() {
            let line_count = u32::try_from(*line_count)
                .map_err(|_| invalid_data("chunk line count overflow"))?;
            let len = u32::try_from(compressed.len())
                .map_err(|_| invalid_data("compressed chunk too large"))?;
            out.extend_from_slice(&line_count.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(compressed);
        }
        crate::config::write_private_file(path, &out)
    }

    /// Visits lines in this snapshot from newest to oldest without blocking the live terminal.
    /// Stops early if `visit` returns `false`.
    pub fn for_each_line_text_rev(&self, mut visit: impl FnMut(usize, &str) -> bool) {
        let spilled: usize = self
            .segments
            .iter()
            .map(|(_, chunks)| chunks.len() * CHUNK_SIZE)
            .sum();
        for (i, line) in self.tail.iter().enumerate().rev() {
            if !visit(spilled + i, &line.text) {
                return;
            }
        }

        let mut compressed = Vec::new();
        let mut seg_end = spilled;
        for (file, chunks) in self.segments.iter().rev() {
            let seg_base = seg_end.saturating_sub(chunks.len() * CHUNK_SIZE);
            for (c_idx, &meta) in chunks.iter().enumerate().rev() {
                let base_idx = seg_base + c_idx * CHUNK_SIZE;
                if !visit_compressed_chunk(file, meta, &mut compressed, base_idx, &mut visit) {
                    return;
                }
            }
            seg_end = seg_base;
        }
    }
}

fn visit_compressed_chunk(
    file: &File,
    meta: ChunkMeta,
    compressed: &mut Vec<u8>,
    base_idx: usize,
    visit: &mut impl FnMut(usize, &str) -> bool,
) -> bool {
    compressed.resize(meta.compressed_len as usize, 0);
    if read_exact_at(file, compressed, meta.offset).is_err() || raw_chunk_len(compressed).is_err() {
        return true;
    }
    let Ok(raw) = lz4_flex::decompress_size_prepended(compressed) else {
        return true;
    };
    let Some(texts) = extract_chunk_texts(&raw) else {
        return true;
    };
    for (i, text) in texts.into_iter().enumerate().rev() {
        if !visit(base_idx + i, text) {
            return false;
        }
    }
    true
}

fn invalid_data(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

fn compress_chunk(lines: &[StoredLine]) -> io::Result<Vec<u8>> {
    Ok(lz4_flex::compress_prepend_size(&encode_chunk(lines)?))
}

/// Decompressed size from the chunk's LZ4 length prefix, rejected above `MAX_RAW_CHUNK_BYTES`.
fn raw_chunk_len(compressed: &[u8]) -> io::Result<usize> {
    let mut prefix = compressed;
    match read_u32(&mut prefix) {
        Some(len) if (len as usize) <= MAX_RAW_CHUNK_BYTES => Ok(len as usize),
        _ => Err(invalid_data("corrupt scrollback chunk")),
    }
}

fn decompress_chunk(compressed: &[u8]) -> io::Result<Vec<StoredLine>> {
    raw_chunk_len(compressed)?;
    let raw = lz4_flex::decompress_size_prepended(compressed)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    decode_chunk(&raw).ok_or_else(|| invalid_data("corrupt scrollback chunk"))
}

fn encode_chunk(lines: &[StoredLine]) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let count = u32::try_from(lines.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "chunk line count overflow"))?;
    out.extend_from_slice(&count.to_le_bytes());

    for line in lines {
        out.push(u8::from(line.wrapped));
        let text_bytes = line.text.as_bytes();
        let text_len = u32::try_from(text_bytes.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "line text too large"))?;
        out.extend_from_slice(&text_len.to_le_bytes());
        out.extend_from_slice(text_bytes);

        let runs_len = u32::try_from(line.runs.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "style runs overflow"))?;
        out.extend_from_slice(&runs_len.to_le_bytes());

        for run in &line.runs {
            out.extend_from_slice(&run.byte_len.to_le_bytes());
            let s = run.style;
            let ul_code = s.underline.code();
            let has_ul_color = s.underline_color != StoredColor::Default;
            // Pack `ul_code` (0..=5) across bit 2 (LSB) and bits 5..=6 so `0`/`1` remain
            // binary-compatible with legacy `BLIQSB01` bool underline flags.
            let flags = u8::from(s.bold)
                | (u8::from(s.italic) << 1)
                | ((ul_code & 1) << 2)
                | (u8::from(s.dim) << 3)
                | (u8::from(s.strikeout) << 4)
                | (((ul_code >> 1) & 0x03) << 5)
                | (u8::from(has_ul_color) << 7);
            let color_tags = s.fg.tag() | (s.bg.tag() << 4);
            out.push(flags);
            out.push(color_tags);
            write_stored_color(&mut out, s.fg);
            write_stored_color(&mut out, s.bg);
            if has_ul_color {
                out.push(s.underline_color.tag());
                write_stored_color(&mut out, s.underline_color);
            }
        }
    }

    Ok(out)
}

fn write_stored_color(out: &mut Vec<u8>, color: StoredColor) {
    match color {
        StoredColor::Default | StoredColor::DefaultFg | StoredColor::DefaultBg => {}
        StoredColor::Ansi(idx) | StoredColor::DimAnsi(idx) => out.push(idx),
        StoredColor::Rgb(c) => out.extend_from_slice(&[c.r, c.g, c.b]),
    }
}

fn read_stored_color(buf: &mut &[u8], tag: u8) -> Option<StoredColor> {
    match tag {
        0 => Some(StoredColor::Default),
        1 => Some(StoredColor::DefaultFg),
        2 => Some(StoredColor::DefaultBg),
        3 => {
            let idx = read_u8(buf)?;
            (idx < 16).then_some(StoredColor::Ansi(idx))
        }
        4 => {
            let idx = read_u8(buf)?;
            (idx < 16).then_some(StoredColor::DimAnsi(idx))
        }
        5 => Some(StoredColor::Rgb(read_rgb(buf)?)),
        _ => None,
    }
}

fn decode_chunk(mut data: &[u8]) -> Option<Vec<StoredLine>> {
    let line_count = read_u32(&mut data)? as usize;
    let mut lines = Vec::with_capacity(line_count.min(CHUNK_SIZE));

    for _ in 0..line_count {
        let wrapped = read_u8(&mut data)? != 0;
        let text_len = read_u32(&mut data)? as usize;
        let text_bytes = take_bytes(&mut data, text_len)?;
        let text = String::from_utf8(text_bytes.to_vec()).ok()?;

        let runs_len = read_u32(&mut data)? as usize;
        let mut runs = Vec::with_capacity(runs_len.min(256));

        for _ in 0..runs_len {
            let byte_len = read_u32(&mut data)?;
            let flags = read_u8(&mut data)?;
            let color_tags = read_u8(&mut data)?;
            let fg = read_stored_color(&mut data, color_tags & 0x0f)?;
            let bg = read_stored_color(&mut data, (color_tags >> 4) & 0x0f)?;
            let ul_code = ((flags >> 2) & 1) | (((flags >> 5) & 0x03) << 1);
            let underline = UnderlineStyle::from_code(ul_code)?;
            let underline_color = if flags & (1 << 7) != 0 {
                let ul_tag = read_u8(&mut data)?;
                read_stored_color(&mut data, ul_tag)?
            } else {
                StoredColor::Default
            };
            runs.push(StyleRun {
                byte_len,
                style: CellStyle {
                    fg,
                    bg,
                    underline_color,
                    bold: flags & 1 != 0,
                    italic: flags & (1 << 1) != 0,
                    underline,
                    dim: flags & (1 << 3) != 0,
                    strikeout: flags & (1 << 4) != 0,
                },
            });
        }

        lines.push(StoredLine {
            text,
            runs,
            wrapped,
        });
    }

    if !data.is_empty() {
        return None;
    }

    Some(lines)
}

fn extract_chunk_texts(mut data: &[u8]) -> Option<Vec<&str>> {
    let line_count = read_u32(&mut data)? as usize;
    let mut texts = Vec::with_capacity(line_count.min(CHUNK_SIZE));

    for _ in 0..line_count {
        let _wrapped = read_u8(&mut data)?;
        let text_len = read_u32(&mut data)? as usize;
        let text_bytes = take_bytes(&mut data, text_len)?;
        let text = std::str::from_utf8(text_bytes).ok()?;
        texts.push(text);

        let runs_len = read_u32(&mut data)? as usize;
        for _ in 0..runs_len {
            let _byte_len = read_u32(&mut data)?;
            let flags = read_u8(&mut data)?;
            let color_tags = read_u8(&mut data)?;
            read_stored_color(&mut data, color_tags & 0x0f)?;
            read_stored_color(&mut data, (color_tags >> 4) & 0x0f)?;
            if flags & (1 << 7) != 0 {
                let ul_tag = read_u8(&mut data)?;
                read_stored_color(&mut data, ul_tag)?;
            }
        }
    }

    data.is_empty().then_some(texts)
}

fn take_bytes<'a>(buf: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    let head = buf.get(..n)?;
    *buf = buf.get(n..)?;
    Some(head)
}

fn read_u8(buf: &mut &[u8]) -> Option<u8> {
    take_bytes(buf, 1)?.first().copied()
}

fn read_u32(buf: &mut &[u8]) -> Option<u32> {
    let bytes = take_bytes(buf, 4)?;
    let arr: [u8; 4] = bytes.try_into().ok()?;
    Some(u32::from_le_bytes(arr))
}

fn read_rgb(buf: &mut &[u8]) -> Option<RgbColor> {
    let b = take_bytes(buf, 3)?;
    Some(RgbColor {
        r: *b.first()?,
        g: *b.get(1)?,
        b: *b.get(2)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_line(i: usize) -> StoredLine {
        let text = match i % 4 {
            0 => format!("[{i:04}] Příliš žluťoučký kůň úpěl ďábelské ódy — ASCII pad"),
            1 => format!("[{i:04}] ┌──┬──┐ │ box-drawing │ └──┴──┘ repeated padding text"),
            2 => format!("[{i:04}] 🚀 Terminal emoji ✨🔥🦀 test line with repeated text"),
            _ => format!(
                "[{i:04}] Plain log output: status=OK latency=12ms worker={}",
                i % 8
            ),
        };

        let fg = if i.is_multiple_of(3) {
            StoredColor::Rgb(RgbColor {
                r: (i % 255) as u8,
                g: ((i * 7) % 255) as u8,
                b: ((i * 13) % 255) as u8,
            })
        } else if i.is_multiple_of(2) {
            StoredColor::Ansi((i % 16) as u8)
        } else {
            StoredColor::Default
        };
        let bg = if i.is_multiple_of(5) {
            StoredColor::Rgb(RgbColor {
                r: 20,
                g: 24,
                b: 32,
            })
        } else {
            StoredColor::Default
        };

        let total_bytes = text.len() as u32;
        let split = total_bytes / 2;
        let runs = vec![
            StyleRun {
                byte_len: split,
                style: CellStyle {
                    fg,
                    bg,
                    underline_color: StoredColor::Default,
                    bold: i.is_multiple_of(2),
                    italic: i % 3 == 1,
                    underline: if i % 5 == 2 {
                        UnderlineStyle::Single
                    } else {
                        UnderlineStyle::None
                    },
                    dim: i % 7 == 3,
                    strikeout: i % 11 == 4,
                },
            },
            StyleRun {
                byte_len: total_bytes - split,
                style: CellStyle::default(),
            },
        ];

        StoredLine {
            text,
            runs,
            wrapped: i.is_multiple_of(6),
        }
    }

    #[test]
    fn push_readback_compression_and_clear() {
        let mut sb = ColdScrollback::new().unwrap();
        let count = 2_200; // 8 full chunks (2048) + 152 pending lines
        let mut expected = Vec::with_capacity(count);
        let mut raw_text_bytes: u64 = 0;

        for i in 0..count {
            let line = sample_line(i);
            raw_text_bytes += line.text.len() as u64;
            expected.push(line.clone());
            sb.push_line(line).unwrap();
        }

        assert_eq!(sb.total_lines(), count);
        assert_eq!(sb.curr_chunks.len(), 8);
        assert_eq!(sb.pending.len(), 152);
        assert!(sb.compressed_bytes() > 0);
        assert!(
            sb.compressed_bytes() < raw_text_bytes,
            "expected compressed {} < raw {}",
            sb.compressed_bytes(),
            raw_text_bytes
        );

        // Random-access readback across chunk boundaries and inside pending.
        let probe_indices = [
            0, 1, 255, 256, 257, 511, 512, 1023, 1024, 1791, 2047, // last spilled line
            2048, // first pending line
            2199, // newest line
        ];
        for &idx in &probe_indices {
            assert_eq!(sb.get_line(idx), expected.get(idx), "mismatch at {idx}");
        }
        assert_eq!(sb.get_line(count), None);

        // Verify clear resets everything.
        sb.clear();
        assert_eq!(sb.total_lines(), 0);
        assert_eq!(sb.compressed_bytes(), 0);
        assert_eq!(sb.get_line(0), None);

        // Pushing after clear still works cleanly.
        let fresh = sample_line(42);
        sb.push_line(fresh.clone()).unwrap();
        assert_eq!(sb.total_lines(), 1);
        assert_eq!(sb.get_line(0), Some(&fresh));
    }

    #[test]
    fn lru_cache_eviction() {
        let mut sb = ColdScrollback::new().unwrap();
        // Push 6 full chunks (1536 lines) so all 6 are on disk.
        let total = CHUNK_SIZE * 6;
        for i in 0..total {
            sb.push_line(sample_line(i)).unwrap();
        }
        assert_eq!(sb.curr_chunks.len(), 6);
        assert!(sb.cache.is_empty());

        // Access chunks 0, 1, 2, 3 -> fills cache in order [0, 1, 2, 3].
        for chunk in 0..4 {
            let idx = chunk * CHUNK_SIZE + 5;
            assert_eq!(sb.get_line(idx), Some(&sample_line(idx)));
        }
        let cached_ids: Vec<usize> = sb.cache.iter().map(|(id, _)| *id).collect();
        assert_eq!(cached_ids, vec![0, 1, 2, 3]);

        // Re-access chunk 0 -> promotes 0 to MRU: [1, 2, 3, 0].
        assert_eq!(sb.get_line(10), Some(&sample_line(10)));
        let cached_ids: Vec<usize> = sb.cache.iter().map(|(id, _)| *id).collect();
        assert_eq!(cached_ids, vec![1, 2, 3, 0]);

        // Access chunk 4 -> evicts LRU (chunk 1), cache becomes [2, 3, 0, 4].
        let c4_idx = 4 * CHUNK_SIZE + 7;
        assert_eq!(sb.get_line(c4_idx), Some(&sample_line(c4_idx)));
        let cached_ids: Vec<usize> = sb.cache.iter().map(|(id, _)| *id).collect();
        assert_eq!(cached_ids, vec![2, 3, 0, 4]);

        // Access chunk 5 -> evicts chunk 2, cache becomes [3, 0, 4, 5].
        let c5_idx = 5 * CHUNK_SIZE + 12;
        assert_eq!(sb.get_line(c5_idx), Some(&sample_line(c5_idx)));
        let cached_ids: Vec<usize> = sb.cache.iter().map(|(id, _)| *id).collect();
        assert_eq!(cached_ids, vec![3, 0, 4, 5]);

        // Re-reading evicted chunk 1 reloads from disk accurately.
        let c1_idx = CHUNK_SIZE + 99;
        assert_eq!(sb.get_line(c1_idx), Some(&sample_line(c1_idx)));
    }

    #[test]
    fn stored_color_roundtrip_and_dynamic_palette_resolution() {
        use crate::config::ColorScheme;

        let mut sb = ColdScrollback::new().unwrap();
        let variants = [
            StoredColor::Default,
            StoredColor::DefaultFg,
            StoredColor::DefaultBg,
            StoredColor::Ansi(1),
            StoredColor::DimAnsi(2),
            StoredColor::Rgb(RgbColor { r: 7, g: 8, b: 9 }),
        ];
        for i in 0..CHUNK_SIZE {
            let fg = variants[i % variants.len()];
            let bg = variants[(i + 1) % variants.len()];
            sb.push_line(StoredLine {
                text: "x".to_owned(),
                runs: vec![StyleRun {
                    byte_len: 1,
                    style: CellStyle {
                        fg,
                        bg,
                        ..CellStyle::default()
                    },
                }],
                wrapped: false,
            })
            .unwrap();
        }

        for (i, &expected_fg) in variants.iter().enumerate() {
            let loaded = sb.get_line(i).expect("loaded line");
            assert_eq!(loaded.runs[0].style.fg, expected_fg);
            assert_eq!(loaded.runs[0].style.bg, variants[(i + 1) % variants.len()]);
        }

        let red = StoredColor::Ansi(1);
        assert_eq!(
            red.resolve(ColorScheme::MacosTerminal.palette()),
            Some(RgbColor::from_triple(
                ColorScheme::MacosTerminal.palette().ansi_16[1]
            ))
        );
        assert_eq!(
            red.resolve(ColorScheme::YakuakeBreeze.palette()),
            Some(RgbColor::from_triple(
                ColorScheme::YakuakeBreeze.palette().ansi_16[1]
            ))
        );
        assert_ne!(
            red.resolve(ColorScheme::MacosTerminal.palette()),
            red.resolve(ColorScheme::YakuakeBreeze.palette())
        );
    }

    #[test]
    fn rotation_caps_disk_bytes_and_preserves_newest_lines() {
        // Segment limit: 256 lines (1 chunk) per segment -> max 2 segments = 512 spilled lines.
        let mut sb = ColdScrollback::with_limits(10 * 1024 * 1024, CHUNK_SIZE * 2).unwrap();
        let total = CHUNK_SIZE * 3 + 10; // 778 lines -> rotates at 256, 512, 768
        for i in 0..total {
            sb.push_line(sample_line(i)).unwrap();
        }

        // After 3rd flush (line 767), segment rotated: prev has chunk [512..768), curr is empty + 10 pending.
        assert_eq!(sb.total_lines(), CHUNK_SIZE + 10);
        assert!(sb.compressed_bytes() < 64 * 1024);
        assert_eq!(sb.get_line(0), Some(&sample_line(CHUNK_SIZE * 2)));
        assert_eq!(sb.get_line(CHUNK_SIZE + 9), Some(&sample_line(total - 1)));
    }

    #[test]
    fn saved_scrollback_round_trips_and_caps_to_newest_lines() {
        let dir = std::env::temp_dir().join(format!("bliq-sb-test-{}", std::process::id()));
        let path = dir.join("pane.lz4");
        let mut sb = ColdScrollback::new().unwrap();
        for i in 0..1_000 {
            sb.push_line(sample_line(i)).unwrap();
        }
        let newer: Vec<StoredLine> = (1_000..1_100).map(sample_line).collect();
        let snapshot = sb.snapshot(newer).unwrap();

        snapshot.write_to(&path, u64::MAX).unwrap();
        let mut loaded = ColdScrollback::new().unwrap();
        loaded.load_saved(&path).unwrap();
        assert_eq!(loaded.total_lines(), 1_100);
        for i in 0..1_100 {
            assert_eq!(loaded.get_line(i), Some(&sample_line(i)), "line {i}");
        }

        // A cap below one chunk still keeps the newest chunk, as a contiguous suffix.
        snapshot.write_to(&path, 1).unwrap();
        let mut capped = ColdScrollback::new().unwrap();
        capped.load_saved(&path).unwrap();
        let kept = capped.total_lines();
        assert!(kept > 0 && kept < 1_100, "kept {kept}");
        for i in 0..kept {
            assert_eq!(capped.get_line(i), Some(&sample_line(1_100 - kept + i)));
        }

        // Corrupt files fail without panicking.
        let body = std::fs::read(&path).unwrap();
        std::fs::write(&path, &body[..body.len() - 5]).unwrap();
        assert!(ColdScrollback::new().unwrap().load_saved(&path).is_err());
        std::fs::write(&path, b"NOTBLIQ!").unwrap();
        assert!(ColdScrollback::new().unwrap().load_saved(&path).is_err());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reverse_text_scan_covers_pending_and_rotated_chunks_without_mutating_cache() {
        let mut sb = ColdScrollback::with_limits(10 * 1024 * 1024, CHUNK_SIZE * 2).unwrap();
        let total = CHUNK_SIZE * 3 + 12; // 780 lines -> prev has [512..768), curr empty + 12 pending
        for i in 0..total {
            sb.push_line(sample_line(i)).unwrap();
        }
        // Populate cache with one chunk to cover the cached branch too.
        let _ = sb.get_line(5);
        let cache_snapshot: Vec<usize> = sb.cache.iter().map(|(id, _)| *id).collect();

        let mut visited = Vec::new();
        sb.for_each_line_text_rev(|idx, text| {
            visited.push((idx, text.to_owned()));
            true
        });

        let expected_len = CHUNK_SIZE + 12;
        assert_eq!(visited.len(), expected_len);
        for (pos, (idx, text)) in visited.iter().enumerate() {
            let expected_idx = expected_len - 1 - pos;
            assert_eq!(*idx, expected_idx);
            let expected_line = sample_line(CHUNK_SIZE * 2 + expected_idx);
            assert_eq!(text, &expected_line.text);
        }

        // Early stop works and cache was untouched.
        let mut count = 0usize;
        sb.for_each_line_text_rev(|_, _| {
            count += 1;
            count < 5
        });
        assert_eq!(count, 5);
        assert_eq!(
            sb.cache.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            cache_snapshot
        );

        // Snapshot reverse scan produces the identical sequence across prev + curr + pending.
        let mut sb2 = ColdScrollback::with_limits(10 * 1024 * 1024, CHUNK_SIZE * 4).unwrap();
        for i in 0..(CHUNK_SIZE * 2 + 7) {
            sb2.push_line(sample_line(i)).unwrap();
        }
        let mut live_visited = Vec::new();
        sb2.for_each_line_text_rev(|idx, text| {
            live_visited.push((idx, text.to_owned()));
            true
        });
        let snap = sb2.snapshot(Vec::new()).unwrap();
        let mut snap_visited = Vec::new();
        snap.for_each_line_text_rev(|idx, text| {
            snap_visited.push((idx, text.to_owned()));
            true
        });
        assert_eq!(snap_visited, live_visited);
    }

    #[test]
    fn load_saved_with_tail_splits_cold_and_tail_across_chunk_boundaries() {
        let dir = std::env::temp_dir().join(format!(
            "bliq-scrollback-tail-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        // 1) Total lines fewer than tail_count -> cold stays empty, all lines returned in tail.
        let small_path = dir.join("small.lz4");
        let small_sb = ColdScrollback::new().unwrap();
        let small_lines: Vec<StoredLine> = (0..5).map(sample_line).collect();
        small_sb
            .snapshot(small_lines.clone())
            .unwrap()
            .write_to(&small_path, u64::MAX)
            .unwrap();

        let mut loaded_small = ColdScrollback::new().unwrap();
        let tail_small = loaded_small.load_saved_with_tail(&small_path, 20).unwrap();
        assert_eq!(loaded_small.total_lines(), 0);
        assert_eq!(tail_small, small_lines);

        // 2) Tail crosses a CHUNK_SIZE boundary (CHUNK_SIZE + 5 lines, tail_count = 20).
        let cross_path = dir.join("cross.lz4");
        let cross_total = CHUNK_SIZE + 5;
        let mut cross_sb = ColdScrollback::new().unwrap();
        for i in 0..CHUNK_SIZE {
            cross_sb.push_line(sample_line(i)).unwrap();
        }
        let cross_newer: Vec<StoredLine> = (CHUNK_SIZE..cross_total).map(sample_line).collect();
        cross_sb
            .snapshot(cross_newer)
            .unwrap()
            .write_to(&cross_path, u64::MAX)
            .unwrap();

        let mut loaded_cross = ColdScrollback::new().unwrap();
        let tail_cross = loaded_cross.load_saved_with_tail(&cross_path, 20).unwrap();
        assert_eq!(loaded_cross.total_lines(), cross_total - 20);
        assert_eq!(tail_cross.len(), 20);
        for i in 0..loaded_cross.total_lines() {
            assert_eq!(loaded_cross.get_line(i), Some(&sample_line(i)), "cold {i}");
        }
        for (j, line) in tail_cross.iter().enumerate() {
            assert_eq!(line, &sample_line(cross_total - 20 + j), "tail {j}");
        }

        // 3) Exact multiple of CHUNK_SIZE (2 * CHUNK_SIZE lines, tail_count = 10):
        // first chunk stays compressed in cold, second chunk splits cleanly.
        let exact_path = dir.join("exact.lz4");
        let exact_total = 2 * CHUNK_SIZE;
        let mut exact_sb = ColdScrollback::new().unwrap();
        for i in 0..exact_total {
            exact_sb.push_line(sample_line(i)).unwrap();
        }
        exact_sb
            .snapshot(Vec::new())
            .unwrap()
            .write_to(&exact_path, u64::MAX)
            .unwrap();

        let mut loaded_exact = ColdScrollback::new().unwrap();
        let tail_exact = loaded_exact.load_saved_with_tail(&exact_path, 10).unwrap();
        assert_eq!(loaded_exact.total_lines(), exact_total - 10);
        assert_eq!(tail_exact.len(), 10);
        for i in 0..loaded_exact.total_lines() {
            assert_eq!(loaded_exact.get_line(i), Some(&sample_line(i)), "cold {i}");
        }
        for (j, line) in tail_exact.iter().enumerate() {
            assert_eq!(line, &sample_line(exact_total - 10 + j), "tail {j}");
        }

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn underline_styles_and_color_roundtrip_and_legacy_compat() {
        let styles = [
            UnderlineStyle::None,
            UnderlineStyle::Single,
            UnderlineStyle::Double,
            UnderlineStyle::Curly,
            UnderlineStyle::Dotted,
            UnderlineStyle::Dashed,
        ];
        let lines: Vec<StoredLine> = styles
            .iter()
            .enumerate()
            .map(|(i, &underline)| StoredLine {
                text: format!("ul-{i}"),
                runs: vec![StyleRun {
                    byte_len: format!("ul-{i}").len() as u32,
                    style: CellStyle {
                        fg: StoredColor::Default,
                        bg: StoredColor::Default,
                        underline_color: if i % 2 == 0 {
                            StoredColor::Default
                        } else {
                            StoredColor::Rgb(RgbColor {
                                r: 220,
                                g: 40 + (i as u8) * 10,
                                b: 60,
                            })
                        },
                        bold: false,
                        italic: false,
                        underline,
                        dim: false,
                        strikeout: false,
                    },
                }],
                wrapped: false,
            })
            .collect();

        let encoded = encode_chunk(&lines).unwrap();
        let decoded = decode_chunk(&encoded).unwrap();
        assert_eq!(decoded, lines);
        let texts = extract_chunk_texts(&encoded).unwrap();
        assert_eq!(texts, vec!["ul-0", "ul-1", "ul-2", "ul-3", "ul-4", "ul-5"]);

        // Verify legacy BLIQSB01 flags = 1 << 2 (single underline, no underline_color) decodes cleanly.
        let mut legacy = Vec::new();
        legacy.extend_from_slice(&1u32.to_le_bytes()); // line_count
        legacy.push(0); // wrapped
        legacy.extend_from_slice(&3u32.to_le_bytes()); // text_len
        legacy.extend_from_slice(b"old");
        legacy.extend_from_slice(&1u32.to_le_bytes()); // runs_len
        legacy.extend_from_slice(&3u32.to_le_bytes()); // byte_len
        legacy.push(1 << 2); // legacy underline=true
        legacy.push(0); // default fg/bg
        let legacy_decoded = decode_chunk(&legacy).unwrap();
        assert_eq!(
            legacy_decoded[0].runs[0].style.underline,
            UnderlineStyle::Single
        );
        assert_eq!(
            legacy_decoded[0].runs[0].style.underline_color,
            StoredColor::Default
        );
    }
}
