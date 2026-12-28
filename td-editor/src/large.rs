//! Bounded windows over a worker-owned file. Offsets here are on disk.
use crate::files::{Failure, Kind};
use std::fs::File;
use std::os::unix::fs::FileExt;
use td_ui::editor_model::Selection;

type Result<T> = std::result::Result<T, Failure>;
const BLOCK: usize = 64 * 1024;
const BOM: &[u8] = b"\xef\xbb\xbf";
const ROWS: usize = 256;
const ANCHORS: usize = 4096;

pub(crate) enum Request {
    At(u64),
    Before(u64),
    Line(usize),
    Find {
        from: u64,
        query: String,
        backward: bool,
    },
}

#[derive(Clone, Copy)]
pub(crate) struct Span {
    pub start: u64,
    pub end: u64,
    pub total: u64,
}

pub(crate) struct Page {
    pub bytes: Vec<u8>,
    pub span: Span,
    pub selection: Selection,
}

// Checkpoints are one-based multiples of stride (line zero is implicit).
#[derive(Default)]
pub(crate) struct Index {
    starts: Vec<u64>,
    shift: u32,
    scanned: u64,
    lines: u64,
}

fn limit() -> Failure {
    Failure::new(Kind::Limit, "Large file view exceeds available storage")
}

pub(crate) struct Scan<'a> {
    pub alloc: &'a dyn td_alloc::Reservations,
    pub cancel: Option<&'a std::sync::mpsc::Receiver<()>>,
}

impl Scan<'_> {
    fn check(&self) -> Result<()> {
        if self
            .cancel
            .is_some_and(|rx| !matches!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)))
        {
            return Err(Failure::new(Kind::Io, "Large file scan cancelled"));
        }
        Ok(())
    }
}

fn buffer(alloc: &dyn td_alloc::Reservations, len: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    td_alloc::resize_in(alloc, &mut bytes, len, 0).map_err(|_| limit())?;
    Ok(bytes)
}

impl Index {
    fn record(&mut self, alloc: &dyn td_alloc::Reservations, line: u64, offset: u64) -> Result<()> {
        let Some(stride) = 1u64.checked_shl(self.shift + 8) else {
            return Ok(());
        };
        if !line.is_multiple_of(stride) || line / stride != self.starts.len() as u64 + 1 {
            return Ok(());
        }
        td_alloc::push_in(alloc, &mut self.starts, offset).map_err(|_| limit())?;
        if self.starts.len() == ANCHORS {
            let mut keep = false;
            self.starts.retain(|_| {
                keep = !keep;
                !keep
            });
            self.shift += 1;
        }
        Ok(())
    }

    fn line(&mut self, scan: &Scan, file: &File, len: u64, wanted: u64) -> Result<u64> {
        let stride = 1u64.checked_shl(self.shift + 8).ok_or_else(limit)?;
        let n = (wanted / stride).min(self.starts.len() as u64);
        let mut offset = n
            .checked_sub(1)
            .and_then(|i| self.starts.get(i as usize))
            .copied()
            .unwrap_or(0);
        let mut line = n * stride;
        let mut block = [0; BLOCK];
        while line < wanted && offset < len {
            scan.check()?;
            let size = (len - offset).min(BLOCK as u64) as usize;
            let bytes = block.get_mut(..size).ok_or_else(limit)?;
            file.read_exact_at(bytes, offset)?;
            for &byte in bytes.iter() {
                offset += 1;
                if byte == b'\n' {
                    line += 1;
                    self.record(scan.alloc, line, offset)?;
                    if line == wanted {
                        break;
                    }
                }
            }
        }
        if line != wanted {
            return Err(Failure::new(Kind::InvalidPath, "No such line in this file"));
        }
        Ok(offset)
    }

    pub fn page(&mut self, scan: &Scan, file: &File, len: u64, request: Request) -> Result<Page> {
        let mut hit = None;
        let mut reverse = false;
        let mut origin = match request {
            Request::At(start) => start,
            Request::Before(end) => {
                reverse = true;
                end
            }
            Request::Line(line) => self.line(
                scan,
                file,
                len,
                line.checked_sub(1).ok_or_else(limit)? as u64,
            )?,
            Request::Find {
                from,
                query,
                backward,
            } => {
                let found = search(scan, file, len, from, query.as_bytes(), backward)?;
                let mut before = [0; 8192];
                let n = found.min(before.len() as u64) as usize;
                let prefix = before.get_mut(..n).ok_or_else(limit)?;
                file.read_exact_at(prefix, found - n as u64)?;
                let line = prefix
                    .iter()
                    .rposition(|&b| b == b'\n')
                    .map_or_else(|| if found == n as u64 { 0 } else { n }, |i| i + 1);
                hit = Some((n - line, query.len()));
                found - (n - line) as u64
            }
        };
        if origin > len {
            return Err(limit());
        }
        if origin == len {
            reverse = true;
        }
        let count = if reverse { origin } else { len - origin }.min(BLOCK as u64) as usize;
        if reverse {
            origin -= count as u64;
        }
        scan.check()?;
        let mut bytes = buffer(scan.alloc, count)?;
        file.read_exact_at(&mut bytes, origin)?;
        if reverse {
            let mut skip = bytes
                .iter()
                .enumerate()
                .rev()
                .filter(|(_, b)| **b == b'\n')
                .nth(ROWS)
                .map_or(0, |(i, _)| i + 1);
            if skip == 0 && origin != 0 {
                skip = split_scalar(file, origin, &bytes)?;
                if bytes.get(skip) == Some(&b'\n') && skip == 0 {
                    let mut prev = [0];
                    file.read_exact_at(&mut prev, origin - 1)?;
                    if &prev == b"\r" {
                        skip += 1;
                    }
                }
            }
            bytes.drain(..skip);
            origin += skip as u64;
        } else {
            if origin + (count as u64) < len {
                if let Err(err) = std::str::from_utf8(&bytes) {
                    if err.error_len().is_none() {
                        bytes.truncate(err.valid_up_to());
                    }
                }
                if bytes.last() == Some(&b'\r') {
                    bytes.pop();
                }
            }
            if let Some((i, _)) = bytes
                .iter()
                .enumerate()
                .filter(|(_, b)| **b == b'\n')
                .nth(ROWS - 1)
            {
                bytes.truncate(i + 1);
            }
        }
        let end = origin + bytes.len() as u64;
        if origin <= self.scanned && self.scanned < end {
            let start = (self.scanned - origin) as usize;
            for &byte in bytes.get(start..).ok_or_else(limit)? {
                if byte == b'\n' {
                    self.record(scan.alloc, self.lines + 1, self.scanned + 1)?;
                    self.lines += 1;
                }
                self.scanned += 1;
            }
        }
        // A standalone document treats leading FEFF as a signature. Keep
        // one preceding scalar in view so an interior FEFF remains text.
        let mut context = 0;
        if origin != 0 && bytes.starts_with(BOM) {
            let mut prior = [0; 256];
            let size = origin.min(prior.len() as u64) as usize;
            let prefix = prior.get_mut(..size).ok_or_else(limit)?;
            file.read_exact_at(prefix, origin - size as u64)?;
            let mut pos = size;
            while prefix.get(..pos).is_some_and(|s| s.ends_with(BOM)) {
                pos -= BOM.len();
            }
            pos = prefix
                .get(..pos)
                .and_then(|s| s.iter().rposition(|b| b & 0xc0 != 0x80))
                .ok_or_else(limit)?;
            let crlf = prefix.get(..pos + 1).is_some_and(|s| s.ends_with(b"\r\n"));
            pos -= usize::from(crlf);
            let prefix = prefix.get(pos..).ok_or_else(limit)?;
            context = prefix.len() - usize::from(crlf);
            let longer = bytes.len() + prefix.len();
            td_alloc::resize_in(scan.alloc, &mut bytes, longer, 0).map_err(|_| limit())?;
            bytes.rotate_right(prefix.len());
            bytes
                .get_mut(..prefix.len())
                .ok_or_else(limit)?
                .copy_from_slice(prefix);
            origin -= prefix.len() as u64;
        }
        let decoded = td_ui::editor_text::decode_in(&bytes, scan.alloc).map_err(|e| {
            if e == crate::Error::Limit {
                return limit();
            }
            Failure::new(Kind::InvalidText, "Invalid text in this part of the file")
        })?;
        let (anchor, caret) = if let Some((offset, len)) = hit {
            let anchor = context + offset.saturating_sub(if decoded.format.bom { 3 } else { 0 });
            (anchor, anchor + len)
        } else if reverse {
            (decoded.text.len(), decoded.text.len())
        } else {
            (context, context)
        };
        let selection = Selection { anchor, caret };
        if !decoded.text.is_char_boundary(anchor) || !decoded.text.is_char_boundary(caret) {
            return Err(limit());
        }
        Ok(Page {
            bytes,
            selection,
            span: Span {
                start: origin,
                end,
                total: len,
            },
        })
    }
}

// Skip trailing bytes only when they finish a scalar across the boundary.
fn split_scalar(file: &File, origin: u64, bytes: &[u8]) -> Result<usize> {
    let count = bytes
        .iter()
        .take(3)
        .take_while(|b| **b & 0xc0 == 0x80)
        .count();
    if count == 0 {
        return Ok(0);
    }
    let invalid = || Failure::new(Kind::InvalidText, "Invalid UTF-8 at page boundary");
    let mut scalar = [0; 4];
    let prior = origin.min((scalar.len() - count) as u64) as usize;
    let prefix = scalar.get_mut(..prior).ok_or_else(limit)?;
    file.read_exact_at(prefix, origin - prior as u64)?;
    let lead = prefix
        .iter()
        .rposition(|b| b & 0xc0 != 0x80)
        .ok_or_else(invalid)?;
    let end = prior + count;
    scalar
        .get_mut(prior..end)
        .ok_or_else(limit)?
        .copy_from_slice(bytes.get(..count).ok_or_else(limit)?);
    std::str::from_utf8(scalar.get(lead..end).ok_or_else(limit)?).map_err(|_| invalid())?;
    Ok(count)
}

// Each block owns exactly BLOCK candidate starts. The overlap includes
// every needle that begins there, also when scanning backwards.
fn search(
    scan: &Scan,
    file: &File,
    len: u64,
    from: u64,
    query: &[u8],
    backward: bool,
) -> Result<u64> {
    if query.is_empty()
        || query.len() > td_ui::editor_search::QUERY_BYTES
        || query.contains(&b'\n')
        || from > len
    {
        return Err(Failure::new(
            Kind::InvalidText,
            "Find needs a single line of text",
        ));
    }
    let overlap = query.len() - 1;
    let mut block = buffer(scan.alloc, BLOCK + overlap)?;
    let mut edge = from;
    loop {
        scan.check()?;
        let (start, end) = if backward {
            (edge.saturating_sub(BLOCK as u64 + overlap as u64), edge)
        } else {
            (
                edge,
                len.min(edge.saturating_add(BLOCK as u64 + overlap as u64)),
            )
        };
        let part = block.get_mut(..(end - start) as usize).ok_or_else(limit)?;
        file.read_exact_at(part, start)?;
        let skip = if start == 0 && part.starts_with(BOM) {
            BOM.len()
        } else {
            0
        };
        let mut matches = part.get(skip..).ok_or_else(limit)?.windows(query.len());
        let found = if backward {
            matches.rposition(|w| w == query)
        } else {
            matches.position(|w| w == query)
        };
        if let Some(i) = found {
            return Ok(start + skip as u64 + i as u64);
        }
        if (backward && start == 0) || (!backward && end == len) {
            break;
        }
        edge = if backward {
            start + overlap as u64
        } else {
            end - overlap as u64
        };
    }
    Err(Failure::new(
        Kind::InvalidPath,
        "No further match in this direction",
    ))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    #[test]
    fn search_in_both_directions_covers_block_edges_and_preserves_utf8() {
        let dir = td_fs::TempDir::new("editor-search").unwrap();
        let path = dir.path().join("log");
        let mut raw = vec![b'a'; BLOCK - 1];
        raw.extend_from_slice("λneedle\n".as_bytes());
        raw.extend_from_slice(&vec![b'x'; BLOCK - 3]);
        let len = raw.len() as u64;
        std::fs::write(&path, &raw).unwrap();
        let file = File::open(&path).unwrap();
        let mut index = Index::default();
        let alloc = td_alloc::Alloc::UNLIMITED;
        let scan = Scan {
            alloc: &alloc,
            cancel: None,
        };
        let first = index.page(&scan, &file, len, Request::At(0)).unwrap();
        assert_eq!(first.span.end, BLOCK as u64 - 1);
        let last = index.page(&scan, &file, len, Request::Before(len)).unwrap();
        assert_eq!(last.span.end, len);
        for (from, backward) in [(0, false), (len, true)] {
            let hit = index
                .page(
                    &scan,
                    &file,
                    len,
                    Request::Find {
                        from,
                        query: "λneedle".into(),
                        backward,
                    },
                )
                .unwrap();
            assert_eq!(
                hit.bytes.get(hit.selection.range()),
                Some("λneedle".as_bytes())
            );
            assert_eq!(hit.span.start, BLOCK as u64 - 1);
        }
    }

    #[test]
    fn interior_feff_is_text_even_when_a_page_starts_there() {
        let dir = td_fs::TempDir::new("editor-feff").unwrap();
        let path = dir.path().join("log");
        let raw = "\u{feff}λ\r\n\u{feff}text".as_bytes();
        std::fs::write(&path, raw).unwrap();
        let file = File::open(&path).unwrap();
        let alloc = td_alloc::Alloc::UNLIMITED;
        let scan = Scan {
            alloc: &alloc,
            cancel: None,
        };
        let len = raw.len() as u64;
        for (from, backward) in [(0, false), (len, true)] {
            assert_eq!(search(&scan, &file, len, from, BOM, backward).unwrap(), 7);
            let page = Index::default()
                .page(
                    &scan,
                    &file,
                    len,
                    Request::Find {
                        from,
                        query: "\u{feff}".into(),
                        backward,
                    },
                )
                .unwrap();
            let decoded = td_ui::editor_text::decode_in(&page.bytes, &alloc).unwrap();
            assert_eq!(decoded.text.get(page.selection.range()), Some("\u{feff}"));
            assert_eq!(page.span.start, 5);
        }
    }

    #[test]
    fn reverse_pages_skip_only_a_valid_split_scalar() {
        let dir = td_fs::TempDir::new("editor-reverse").unwrap();
        let path = dir.path().join("log");
        let alloc = td_alloc::Alloc::UNLIMITED;
        let scan = Scan {
            alloc: &alloc,
            cancel: None,
        };
        let len = (BLOCK + 1) as u64;
        let read = |bytes: &[u8]| {
            std::fs::write(&path, bytes).unwrap();
            let file = File::open(&path).unwrap();
            Index::default().page(&scan, &file, len, Request::Before(len))
        };
        for n in [BLOCK, 4, 1] {
            let mut raw = vec![b'x'];
            raw.extend_from_slice(&vec![0x80; n]);
            raw.resize(BLOCK + 1, b'z');
            assert_eq!(read(&raw).err().unwrap().kind, Kind::InvalidText);
        }
        let mut raw = "𐀀".as_bytes().to_vec();
        raw.resize(BLOCK + 1, b'z');
        let page = read(&raw).unwrap();
        assert_eq!(page.span.start, 4);
        assert_eq!(page.bytes.len(), BLOCK - 3);
    }

    #[test]
    fn refused_storage_and_cancelled_scans_allow_a_retry() {
        let dir = td_fs::TempDir::new("editor-cancel").unwrap();
        let path = dir.path().join("log");
        let raw = b"line\n".repeat(20000);
        let len = raw.len() as u64;
        std::fs::write(&path, &raw).unwrap();
        let file = File::open(path).unwrap();
        let mut index = Index::default();
        let find = || Request::Find {
            from: 0,
            query: "missing".into(),
            backward: false,
        };
        let empty = td_alloc::Alloc::new(0);
        let refused = Scan {
            alloc: &empty,
            cancel: None,
        };
        for request in [Request::At(0), find(), Request::Line(500)] {
            assert_eq!(
                index
                    .page(&refused, &file, len, request)
                    .err()
                    .unwrap()
                    .kind,
                Kind::Limit
            );
            assert!(index.starts.is_empty());
        }
        let alloc = td_alloc::Alloc::UNLIMITED;
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        drop(tx);
        let cancelled = Scan {
            alloc: &alloc,
            cancel: Some(&rx),
        };
        for request in [find(), Request::Line(18000)] {
            assert!(index
                .page(&cancelled, &file, len, request)
                .err()
                .unwrap()
                .to_string()
                .contains("cancelled"));
        }
        let scan = Scan {
            alloc: &alloc,
            cancel: None,
        };
        let result = index.page(&scan, &file, len, Request::Line(18000)).unwrap();
        assert_eq!(result.span.start, 17999 * 5);
    }

    #[test]
    fn anchors_thin_without_forgetting_where_lines_begin() {
        let mut index = Index::default();
        let alloc = td_alloc::Alloc::UNLIMITED;
        for i in 1..=ANCHORS as u64 {
            index.record(&alloc, i * 256, i * 512).unwrap();
        }
        assert_eq!(index.starts.len(), ANCHORS / 2);
        assert_eq!(index.starts.first(), Some(&1024));
        assert_eq!(index.starts.last(), Some(&(ANCHORS as u64 * 512)));
    }
}
