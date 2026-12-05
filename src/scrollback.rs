use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::config::ColorPalette;

/// Number of lines stored in each compressed disk chunk.
pub const CHUNK_SIZE: usize = 256;

/// Default maximum compressed cold scrollback bytes per pane (two 16 MiB segments).
pub const DEFAULT_MAX_COLD_BYTES: u64 = 32 * 1024 * 1024;

/// Default maximum spilled cold scrollback lines per pane.
pub const DEFAULT_MAX_COLD_LINES: usize = 100_000;

/// Maximum number of decompressed chunks kept in the in-memory LRU cache.
const CACHE_CAPACITY: usize = 4;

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
pub struct CellStyle {
    pub fg: StoredColor,
    pub bg: StoredColor,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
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
        let _ = self.curr_file.set_len(0);
        let _ = self.curr_file.seek(SeekFrom::Start(0));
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

        let raw = encode_chunk(&self.pending)?;
        let compressed = lz4_flex::compress_prepend_size(&raw);
        let compressed_len = u32::try_from(compressed.len()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "compressed chunk too large")
        })?;
        let line_count = u32::try_from(self.pending.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "chunk line count overflow"))?;

        let offset = self.curr_bytes;
        self.curr_file.seek(SeekFrom::Start(offset))?;
        self.curr_file.write_all(&compressed)?;

        self.curr_chunks.push(ChunkMeta {
            offset,
            compressed_len,
        });
        self.curr_bytes = offset + u64::from(compressed_len);
        self.curr_lines += line_count as usize;
        self.pending.clear();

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

        let raw = lz4_flex::decompress_size_prepended(&compressed)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        let lines = decode_chunk(&raw).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "corrupt scrollback chunk")
        })?;

        if self.cache.len() >= CACHE_CAPACITY {
            self.cache.remove(0);
        }
        self.cache.push((chunk_idx, lines));
        Ok(())
    }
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
            let flags = u8::from(s.bold)
                | (u8::from(s.italic) << 1)
                | (u8::from(s.underline) << 2)
                | (u8::from(s.dim) << 3)
                | (u8::from(s.strikeout) << 4);
            let color_tags = s.fg.tag() | (s.bg.tag() << 4);
            out.push(flags);
            out.push(color_tags);
            write_stored_color(&mut out, s.fg);
            write_stored_color(&mut out, s.bg);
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
            runs.push(StyleRun {
                byte_len,
                style: CellStyle {
                    fg,
                    bg,
                    bold: flags & 1 != 0,
                    italic: flags & (1 << 1) != 0,
                    underline: flags & (1 << 2) != 0,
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
                    bold: i.is_multiple_of(2),
                    italic: i % 3 == 1,
                    underline: i % 5 == 2,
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
}
