//! Seekable Zstd create format (distinct from 7z `--method zstd`).
//!
//! On-disk layout is documented in `docs/FORMAT_SEEKABLE_ZSTD.md`.
//!
//! Uncompressed payload is a length-prefixed member stream with a trailing
//! binary index; the whole payload is wrapped in the Zstd **seekable** format
//! via [`zeekstd`] (independent frames + seek table).
//!
//! **Soft-fail create:** skippable open errors skip the member. After open,
//! `data_len` is taken from post-open metadata (not selection). Early EOF or
//! skippable mid-read after the member header is **zero-padded** (warn) so the
//! declared length stays consistent. Growing files are capped at post-open size.
//! If every member is skipped, returns [`Error::EmptyArchive`].

use crate::error::{Error, Result};
use crate::select::SelectedEntry;
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::path::Path;
use tracing::debug;
use zeekstd::{Decoder, EncodeOptions, Encoder, FrameSizePolicy};

/// Magic prefix of the uncompressed member index block.
pub const INDEX_MAGIC: &[u8; 8] = b"RAZSIDX1";

/// Index format version.
pub const INDEX_VERSION: u32 = 1;

/// Default independent-frame size (uncompressed bytes) for seekable encoding.
pub const DEFAULT_FRAME_SIZE: u32 = 2 * 1024 * 1024; // 2 MiB

/// One member recorded in the trailer index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberIndexEntry {
    /// Archive-relative path (`/`-separated).
    pub name: String,
    /// Uncompressed offset of the first **data** byte (after name header).
    pub data_offset: u64,
    /// Uncompressed data length in bytes.
    pub data_len: u64,
}

/// Full member index parsed from a seekable-zstd archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberIndex {
    pub version: u32,
    pub members: Vec<MemberIndexEntry>,
}

impl MemberIndex {
    /// Look up a member by exact archive name.
    pub fn get(&self, name: &str) -> Option<&MemberIndexEntry> {
        self.members.iter().find(|m| m.name == name)
    }

    /// Member names in archive order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.members.iter().map(|m| m.name.as_str())
    }
}

/// Map CLI level 0–9 to a zstd compression level (i32).
fn zstd_level(level: u32) -> i32 {
    // Match common CLI mapping: 0 ≈ store-ish / fastest, 9 strong.
    level.min(9) as i32
}

/// Write a seekable-zstd archive to `path` from selected regular files.
///
/// Streaming: each file is read in chunks into the encoder; peak RAM is
/// O(frame size + I/O buffers), not O(total archive size).
///
/// Soft-fail / size races: open → re-stat for `data_len` → write header → stream
/// exactly that many bytes (pad on short read). Soft-skip only on skippable open
/// failure. See module docs.
///
/// Returns [`CreateWriteStats`]; `members_written == 0` means no members were
/// archived (caller handles empty / all-vanished).
pub fn write_seekable_zstd(
    path: &Path,
    entries: &[SelectedEntry],
    level: u32,
) -> Result<crate::archive::CreateWriteStats> {
    use crate::archive::CreateWriteStats;

    if entries.is_empty() {
        return Err(Error::EmptyArchive);
    }

    let file = File::create_new(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            Error::Archive(format!(
                "partial {} already exists (another run in progress?)",
                path.display()
            ))
        } else {
            Error::Archive(format!("create seekable-zstd {}: {e}", path.display()))
        }
    })?;

    let opts = EncodeOptions::new()
        .compression_level(zstd_level(level))
        .checksum_flag(true)
        .frame_size_policy(FrameSizePolicy::Uncompressed(DEFAULT_FRAME_SIZE));

    let mut encoder = Encoder::with_opts(file, opts).map_err(|e| {
        Error::Compress(format!("seekable-zstd encoder init: {e}"))
    })?;

    let mut index_entries: Vec<MemberIndexEntry> = Vec::with_capacity(entries.len());
    let mut uncompressed_pos: u64 = 0;
    let mut stats = CreateWriteStats::default();

    for e in entries {
        let name_bytes = e.archive_name.as_bytes();
        let name_len = name_bytes.len() as u64;

        // Open first so vanished files skip the whole member (no orphan header).
        // Re-stat for actual size used in header + index.
        // EINTR is retried inside open_file_for_encode (not soft-skipped).
        let (mut body, data_len) = match crate::util::open_file_for_encode(&e.abs_path) {
            Ok(f) => {
                let actual = f.metadata().map(|m| m.len()).unwrap_or(e.size);
                if actual > 0 {
                    (Some(f), actual)
                } else {
                    (None, 0)
                }
            }
            Err(Error::Vanished(_)) => {
                crate::util::soft_skip_note(
                    crate::util::SoftKind::Vanished,
                    &e.archive_name,
                );
                stats.skipped_vanished += 1;
                continue;
            }
            Err(err) => return Err(err),
        };

        // Header: name_len | name | data_len
        write_all_encoded(&mut encoder, &name_len.to_le_bytes())?;
        write_all_encoded(&mut encoder, name_bytes)?;
        write_all_encoded(&mut encoder, &data_len.to_le_bytes())?;

        let data_offset = uncompressed_pos
            .checked_add(8 + name_len + 8)
            .ok_or_else(|| Error::Archive("uncompressed offset overflow".into()))?;

        if let Some(ref mut f) = body {
            if stream_reader_exact_or_pad(&mut encoder, f, data_len, &e.abs_path)? {
                stats.padded += 1;
            }
        }

        index_entries.push(MemberIndexEntry {
            name: e.archive_name.clone(),
            data_offset,
            data_len,
        });
        stats.members_written += 1;

        uncompressed_pos = data_offset
            .checked_add(data_len)
            .ok_or_else(|| Error::Archive("uncompressed offset overflow".into()))?;

        debug!(
            name = %e.archive_name,
            data_len,
            data_offset,
            "seekable-zstd member written"
        );
    }

    if stats.members_written == 0 {
        drop(encoder);
        return Ok(stats);
    }

    // Trailing index + u64 index_start (points at INDEX_MAGIC).
    let index_start = uncompressed_pos;
    let index_bytes = encode_index(&index_entries)?;
    write_all_encoded(&mut encoder, &index_bytes)?;
    write_all_encoded(&mut encoder, &index_start.to_le_bytes())?;

    encoder.finish().map_err(|e| {
        Error::Compress(format!("seekable-zstd finish: {e}"))
    })?;

    Ok(stats)
}

fn encode_index(members: &[MemberIndexEntry]) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    buf.extend_from_slice(INDEX_MAGIC);
    buf.extend_from_slice(&INDEX_VERSION.to_le_bytes());
    buf.extend_from_slice(&(members.len() as u64).to_le_bytes());
    for m in members {
        let name_bytes = m.name.as_bytes();
        buf.extend_from_slice(&(name_bytes.len() as u64).to_le_bytes());
        buf.extend_from_slice(name_bytes);
        buf.extend_from_slice(&m.data_offset.to_le_bytes());
        buf.extend_from_slice(&m.data_len.to_le_bytes());
    }
    Ok(buf)
}

fn write_all_encoded<W: Write>(encoder: &mut Encoder<'_, W>, mut data: &[u8]) -> Result<()> {
    while !data.is_empty() {
        let n = encoder
            .compress(data)
            .map_err(|e| Error::Compress(format!("seekable-zstd compress: {e}")))?;
        if n == 0 {
            return Err(Error::Compress(
                "seekable-zstd encoder made no progress".into(),
            ));
        }
        data = &data[n..];
    }
    Ok(())
}

/// Stream exactly `declared_len` bytes. Cap at that length (ignore growth).
/// Early EOF or skippable mid-read: pad zeros for the remainder and warn.
///
/// Returns `Ok(true)` when the member is not byte-exact versus the source as
/// read (padded after early EOF / mid-read error, or tail truncated after the
/// file grew past its committed size).
fn stream_reader_exact_or_pad<W: Write, R: Read>(
    encoder: &mut Encoder<'_, W>,
    f: &mut R,
    declared_len: u64,
    path: &Path,
) -> Result<bool> {
    let mut buf = vec![0u8; 128 * 1024];
    let mut remaining = declared_len;
    while remaining > 0 {
        let chunk = remaining.min(buf.len() as u64) as usize;
        let n = match crate::util::read_retrying(f, &mut buf[..chunk]) {
            Ok(0) => {
                let got = declared_len - remaining;
                crate::util::soft_skip_note_detail(
                    crate::util::SoftKind::Padded,
                    &path.display().to_string(),
                    Some(&format!("eof got={got}/{declared_len}")),
                );
                write_zeros_encoded(encoder, remaining)?;
                return Ok(true);
            }
            Ok(n) => n,
            Err(e) if crate::util::is_droppable_read_io(&e) => {
                crate::util::soft_skip_note_detail(
                    crate::util::SoftKind::Padded,
                    &path.display().to_string(),
                    Some(&format!("io rem={remaining}: {e}")),
                );
                write_zeros_encoded(encoder, remaining)?;
                return Ok(true);
            }
            Err(e) => {
                return Err(Error::Archive(format!(
                    "read {} for seekable-zstd: {e}",
                    path.display()
                )));
            }
        };
        write_all_encoded(encoder, &buf[..n])?;
        remaining -= n as u64;
    }
    Ok(crate::util::tail_changed_after_declared(f, path))
}

fn write_zeros_encoded<W: Write>(encoder: &mut Encoder<'_, W>, mut n: u64) -> Result<()> {
    let zero = [0u8; 4096];
    while n > 0 {
        let take = n.min(zero.len() as u64) as usize;
        write_all_encoded(encoder, &zero[..take])?;
        n -= take as u64;
    }
    Ok(())
}

/// Open a seekable-zstd archive and parse the member index (seek-based; no full decompress).
pub fn list_members(path: &Path) -> Result<MemberIndex> {
    let mut file = File::open(path).map_err(|e| {
        Error::Archive(format!("open seekable-zstd {}: {e}", path.display()))
    })?;
    list_members_from_seekable(&mut file)
}

/// List members from any Read+Seek seekable-zstd source.
pub fn list_members_from_seekable<S: Read + Seek>(src: S) -> Result<MemberIndex> {
    let mut decoder = Decoder::new(src).map_err(|e| {
        Error::Archive(format!("seekable-zstd decode open: {e}"))
    })?;
    let decomp_size = decoder.seek_table().size_decomp();
    if decomp_size < 8 {
        return Err(Error::Archive(
            "seekable-zstd: uncompressed payload too small for index footer".into(),
        ));
    }

    // Last 8 bytes: index_start offset.
    decoder
        .set_offset(decomp_size - 8)
        .map_err(|e| Error::Archive(format!("seekable-zstd seek to index footer: {e}")))?;
    let mut off_buf = [0u8; 8];
    read_exact_decoder(&mut decoder, &mut off_buf)?;
    let index_start = u64::from_le_bytes(off_buf);
    if index_start >= decomp_size - 8 {
        return Err(Error::Archive(format!(
            "seekable-zstd: invalid index_start {index_start} (decomp_size={decomp_size})"
        )));
    }

    let index_len = (decomp_size - 8)
        .checked_sub(index_start)
        .ok_or_else(|| Error::Archive("seekable-zstd: index length underflow".into()))?;
    if index_len > 64 * 1024 * 1024 {
        return Err(Error::Archive(format!(
            "seekable-zstd: index too large ({index_len} bytes)"
        )));
    }

    decoder
        .set_offset(index_start)
        .map_err(|e| Error::Archive(format!("seekable-zstd seek to index: {e}")))?;
    let mut index_buf = vec![0u8; index_len as usize];
    read_exact_decoder(&mut decoder, &mut index_buf)?;
    parse_index(&index_buf)
}

/// Extract one member by name into `out` (seek + decode only needed frames).
pub fn extract_member(path: &Path, name: &str, out: &mut impl Write) -> Result<u64> {
    let mut file = File::open(path).map_err(|e| {
        Error::Archive(format!("open seekable-zstd {}: {e}", path.display()))
    })?;
    extract_member_from_seekable(&mut file, name, out)
}

/// Extract one member from a seekable source.
pub fn extract_member_from_seekable<S: Read + Seek>(
    src: S,
    name: &str,
    out: &mut impl Write,
) -> Result<u64> {
    // Need two passes on same source: list then extract. Re-open via rewind.
    // DecodeOptions takes ownership of src; we list first with a separate open
    // for File paths — for generic S we require Seek::rewind.
    let mut src = src;
    let index = {
        let index = list_members_from_seekable(&mut src)?;
        index
    };
    let entry = index.get(name).ok_or_else(|| {
        Error::Archive(format!("seekable-zstd: member not found: {name}"))
    })?;

    src.rewind().map_err(|e| {
        Error::Archive(format!("seekable-zstd rewind for extract: {e}"))
    })?;

    let mut decoder = Decoder::new(src).map_err(|e| {
        Error::Archive(format!("seekable-zstd decode open: {e}"))
    })?;
    decoder
        .set_offset(entry.data_offset)
        .map_err(|e| Error::Archive(format!("seekable-zstd seek to member: {e}")))?;
    let limit = entry
        .data_offset
        .checked_add(entry.data_len)
        .ok_or_else(|| Error::Archive("seekable-zstd: member range overflow".into()))?;
    decoder
        .set_offset_limit(limit)
        .map_err(|e| Error::Archive(format!("seekable-zstd set limit: {e}")))?;

    let mut remaining = entry.data_len;
    let mut buf = vec![0u8; 128 * 1024];
    while remaining > 0 {
        let chunk = remaining.min(buf.len() as u64) as usize;
        let n = decoder.decompress(&mut buf[..chunk]).map_err(|e| {
            Error::Archive(format!("seekable-zstd decompress member: {e}"))
        })?;
        if n == 0 {
            return Err(Error::Archive(format!(
                "seekable-zstd: unexpected EOF extracting {name} ({remaining} bytes left)"
            )));
        }
        out.write_all(&buf[..n])?;
        remaining -= n as u64;
    }
    Ok(entry.data_len)
}

/// Extract one member fully into a `Vec<u8>`.
pub fn extract_member_bytes(path: &Path, name: &str) -> Result<Vec<u8>> {
    let index = list_members(path)?;
    let entry = index.get(name).ok_or_else(|| {
        Error::Archive(format!("seekable-zstd: member not found: {name}"))
    })?;
    if entry.data_len > usize::MAX as u64 {
        return Err(Error::Archive("member too large to buffer".into()));
    }
    let mut out = Vec::with_capacity(entry.data_len as usize);
    extract_member(path, name, &mut out)?;
    Ok(out)
}

/// Verify archive: index parses and each member extracts to `data_len` bytes
/// (content check optional via `expected` names/lens).
pub fn verify_archive(path: &Path, expected_count: usize) -> Result<()> {
    let index = list_members(path)?;
    if index.members.len() != expected_count {
        return Err(Error::Archive(format!(
            "seekable-zstd verify: expected {expected_count} members, got {}",
            index.members.len()
        )));
    }
    for m in &index.members {
        let mut sink = io::sink();
        let n = extract_member(path, &m.name, &mut sink)?;
        if n != m.data_len {
            return Err(Error::Archive(format!(
                "seekable-zstd verify: {} length mismatch: index {} extract {n}",
                m.name, m.data_len
            )));
        }
    }
    Ok(())
}

fn parse_index(buf: &[u8]) -> Result<MemberIndex> {
    if buf.len() < 8 + 4 + 8 {
        return Err(Error::Archive(
            "seekable-zstd: index truncated (header)".into(),
        ));
    }
    if &buf[0..8] != INDEX_MAGIC {
        return Err(Error::Archive(format!(
            "seekable-zstd: bad index magic (expected RAZSIDX1)"
        )));
    }
    let version = u32::from_le_bytes(buf[8..12].try_into().unwrap());
    if version != INDEX_VERSION {
        return Err(Error::Archive(format!(
            "seekable-zstd: unsupported index version {version}"
        )));
    }
    let count = u64::from_le_bytes(buf[12..20].try_into().unwrap());
    // Guard against corrupt/huge counts before pre-allocating: each member is
    // at least name_len(8) + 16 bytes of fixed fields.
    let max_possible = (buf.len().saturating_sub(20)) / 24;
    if count > max_possible as u64 {
        return Err(Error::Archive(format!(
            "seekable-zstd: member count {count} exceeds index capacity"
        )));
    }
    let mut pos = 20usize;
    let mut members = Vec::with_capacity(count as usize);
    for i in 0..count {
        if pos + 8 > buf.len() {
            return Err(Error::Archive(format!(
                "seekable-zstd: index truncated at member {i} name_len"
            )));
        }
        let name_len = u64::from_le_bytes(buf[pos..pos + 8].try_into().unwrap()) as usize;
        pos += 8;
        if pos + name_len + 16 > buf.len() {
            return Err(Error::Archive(format!(
                "seekable-zstd: index truncated at member {i} body"
            )));
        }
        let name = std::str::from_utf8(&buf[pos..pos + name_len])
            .map_err(|e| Error::Archive(format!("seekable-zstd: invalid UTF-8 name: {e}")))?
            .to_string();
        pos += name_len;
        let data_offset = u64::from_le_bytes(buf[pos..pos + 8].try_into().unwrap());
        pos += 8;
        let data_len = u64::from_le_bytes(buf[pos..pos + 8].try_into().unwrap());
        pos += 8;
        members.push(MemberIndexEntry {
            name,
            data_offset,
            data_len,
        });
    }
    if pos != buf.len() {
        return Err(Error::Archive(format!(
            "seekable-zstd: index has {} trailing bytes",
            buf.len() - pos
        )));
    }
    Ok(MemberIndex {
        version,
        members,
    })
}

fn read_exact_decoder<S: zeekstd::Seekable>(
    decoder: &mut Decoder<'_, S>,
    buf: &mut [u8],
) -> Result<()> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = decoder.decompress(&mut buf[filled..]).map_err(|e| {
            Error::Archive(format!("seekable-zstd decompress: {e}"))
        })?;
        if n == 0 {
            return Err(Error::Archive(
                "seekable-zstd: unexpected EOF while reading".into(),
            ));
        }
        filled += n;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    /// Corrupt index with absurd member count errors instead of pre-allocating.
    #[test]
    fn parse_index_rejects_absurd_count() {
        let mut buf = Vec::new();
        buf.extend_from_slice(INDEX_MAGIC);
        buf.extend_from_slice(&INDEX_VERSION.to_le_bytes());
        buf.extend_from_slice(&u64::MAX.to_le_bytes());
        buf.extend_from_slice(&[0u8; 32]);
        let err = parse_index(&buf).unwrap_err();
        assert!(format!("{err}").contains("count"), "{err}");
    }

    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn entry(dir: &Path, rel: &str, data: &[u8]) -> SelectedEntry {
        let abs = dir.join(rel);
        if let Some(p) = abs.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(&abs, data).unwrap();
        SelectedEntry {
            abs_path: abs,
            archive_name: rel.replace('\\', "/"),
            size: data.len() as u64,
            mtime_unix: None,
            mode: 0o644,
            uid: 0,
            gid: 0,
            uname: String::new(),
            gname: String::new(),
            kind: crate::select::MemberKind::File,
        }
    }

    #[test]
    fn roundtrip_multi_member() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("src");
        let entries = vec![
            entry(&root, "a.txt", b"hello seekable"),
            entry(&root, "sub/b.txt", b"nested data"),
            entry(&root, "empty.dat", b""),
        ];
        let out = dir.path().join("out.zst");
        write_seekable_zstd(&out, &entries, 1).unwrap();
        assert!(out.exists());

        let index = list_members(&out).unwrap();
        assert_eq!(index.members.len(), 3);
        let mut names: Vec<_> = index.names().map(|s| s.to_string()).collect();
        names.sort();
        assert_eq!(names, vec!["a.txt", "empty.dat", "sub/b.txt"]);

        assert_eq!(
            extract_member_bytes(&out, "a.txt").unwrap(),
            b"hello seekable"
        );
        assert_eq!(
            extract_member_bytes(&out, "sub/b.txt").unwrap(),
            b"nested data"
        );
        assert_eq!(extract_member_bytes(&out, "empty.dat").unwrap(), b"");
        verify_archive(&out, 3).unwrap();
    }

    #[test]
    fn missing_member_errors() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("src");
        let entries = vec![entry(&root, "only.txt", b"x")];
        let out = dir.path().join("out.zst");
        write_seekable_zstd(&out, &entries, 1).unwrap();
        let err = extract_member_bytes(&out, "nope").unwrap_err();
        assert!(matches!(err, Error::Archive(_)));
    }
}
