//! Read-only NTFS fast path. Read the data runs of $MFT in logical order,
//! keeping only names and metadata. Never open a path obtained from the MFT.
use super::{cancelled, Batch, Details, Node, Progress};
use std::{
    ffi::OsString,
    fs::{File, OpenOptions},
    io::{self, ErrorKind, Read, Seek, SeekFrom},
    os::windows::{ffi::OsStringExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
    ptr,
    sync::atomic::Ordering::Relaxed,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Storage::FileSystem::{GetDriveTypeW, FILE_SHARE_READ, FILE_SHARE_WRITE},
    System::{
        Ioctl::{FSCTL_GET_NTFS_VOLUME_DATA, NTFS_VOLUME_DATA_BUFFER},
        IO::DeviceIoControl,
    },
};

const ROOT: usize = 5;
const FIRST_USER: usize = 16;
const REF_MASK: u64 = (1 << 48) - 1;
const INVALID: ErrorKind = ErrorKind::InvalidData;
const CHUNK: usize = 4 * 1024 * 1024;

pub(super) fn drive_root(root: &Path) -> Option<char> {
    let [letter, b':', b'\\' | b'/'] = *root.as_os_str().as_encoded_bytes() else {
        return None;
    };
    if !letter.is_ascii_alphabetic() {
        return None;
    }
    let path = [letter as u16, b':' as u16, b'\\' as u16, 0];
    // Fixed volumes only. Do not probe remote shares or removable media.
    (unsafe { GetDriveTypeW(path.as_ptr()) } == 3).then_some(letter as char)
}

fn volume_data(volume: &File) -> io::Result<NTFS_VOLUME_DATA_BUFFER> {
    let mut data = NTFS_VOLUME_DATA_BUFFER::default();
    let mut bytes = 0;
    let len = size_of_val(&data) as u32;
    // SAFETY: synchronous device control, no input, writable output of exactly len bytes.
    let ok = unsafe {
        DeviceIoControl(
            volume.as_raw_handle(),
            FSCTL_GET_NTFS_VOLUME_DATA,
            ptr::null(),
            0,
            ptr::from_mut(&mut data).cast(),
            len,
            &mut bytes,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    if bytes < len {
        return Err(INVALID.into());
    }
    Ok(data)
}

fn field<const N: usize>(b: &[u8], off: usize) -> io::Result<[u8; N]> {
    b.get(off..)
        .and_then(|s| s.first_chunk())
        .copied()
        .ok_or(INVALID.into())
}
fn word(b: &[u8], off: usize) -> io::Result<u16> {
    field(b, off).map(u16::from_le_bytes)
}
fn dword(b: &[u8], off: usize) -> io::Result<u32> {
    field(b, off).map(u32::from_le_bytes)
}
fn qword(b: &[u8], off: usize) -> io::Result<u64> {
    field(b, off).map(u64::from_le_bytes)
}

// Restore the two bytes at the end of every 512-byte transfer unit. A
// mismatched update sequence number means the record may be a torn read.
fn fixup(record: &mut [u8]) -> io::Result<()> {
    let off = word(record, 4)? as usize;
    let count = word(record, 6)? as usize;
    if !record.starts_with(b"FILE")
        || count != record.len() / 512 + 1
        || off < 42
        || off + count * 2 > 510
    {
        return Err(INVALID.into());
    }
    let tag = word(record, off)?;
    for i in 1..count {
        let tail = i * 512 - 2;
        if word(record, tail)? != tag {
            return Err(io::Error::other("NTFS update sequence mismatch"));
        }
        record.copy_within(off + i * 2..off + i * 2 + 2, tail);
    }
    Ok(())
}

fn attributes(
    record: &[u8],
    mut visit: impl FnMut(u32, &[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let used = dword(record, 24)? as usize;
    let mut rest = record
        .get(word(record, 20)? as usize..used)
        .ok_or(INVALID)?;
    loop {
        let kind = dword(rest, 0)?;
        if kind == u32::MAX {
            return Ok(());
        }
        let len = dword(rest, 4)? as usize;
        if len < 24 || !len.is_multiple_of(8) || len > rest.len() {
            return Err(INVALID.into());
        }
        let (attr, next) = rest.split_at(len);
        visit(kind, attr)?;
        rest = next;
    }
}

fn resident(attr: &[u8]) -> io::Result<&[u8]> {
    if attr[8] != 0 {
        return Err(INVALID.into());
    }
    let start = word(attr, 20)? as usize;
    let len = dword(attr, 16)? as usize;
    attr.get(start..)
        .and_then(|s| s.get(..len))
        .ok_or(INVALID.into())
}

// Each run encodes an unsigned length and a signed delta from the previous
// logical cluster number. Never assume $MFT is contiguous.
fn runs(mut list: &[u8], cluster: u64, total: u64) -> io::Result<Vec<(u64, u64)>> {
    let mut result = vec![];
    let mut lcn = 0u64;
    loop {
        let (&header, tail) = list.split_first().ok_or(INVALID)?;
        if header == 0 {
            return Ok(result);
        }
        let n = (header & 15) as usize;
        let m = (header >> 4) as usize;
        if !(1..=8).contains(&n) || !(1..=8).contains(&m) || tail.len() < n + m {
            return Err(INVALID.into());
        }
        let mut length = [0; 8];
        length[..n].copy_from_slice(&tail[..n]);
        let length = u64::from_le_bytes(length);
        let mut delta = [if tail[n + m - 1] >= 128 { 255 } else { 0 }; 8];
        delta[..m].copy_from_slice(&tail[n..n + m]);
        lcn = lcn
            .checked_add_signed(i64::from_le_bytes(delta))
            .ok_or(INVALID)?;
        if length == 0 || lcn >= total || length > total - lcn {
            return Err(INVALID.into());
        }
        result.push((
            lcn.checked_mul(cluster).ok_or(INVALID)?,
            length.checked_mul(cluster).ok_or(INVALID)?,
        ));
        list = &tail[n + m..];
    }
}

fn extents(first: &mut [u8], data: &NTFS_VOLUME_DATA_BUFFER) -> io::Result<Vec<(u64, u64)>> {
    fixup(first)?;
    let mut ranges = vec![];
    attributes(first, |kind, attr| {
        if kind == 0x80 && attr[9] == 0 && attr[8] == 1 && qword(attr, 16)? == 0 {
            let list = attr.get(word(attr, 32)? as usize..).ok_or(INVALID)?;
            ranges = runs(list, data.BytesPerCluster as u64, data.TotalClusters as u64)?;
        }
        Ok(())
    })?;
    let length = ranges
        .iter()
        .try_fold(0u64, |n, &(_, len)| n.checked_add(len))
        .ok_or(INVALID)?;
    if length < data.MftValidDataLength as u64 {
        return Err(io::Error::other("incomplete $MFT run list"));
    }
    Ok(ranges)
}

// A record can have several names (hard links), possibly stored in extension
// records. Link names to their parent slots even when the parent comes later.
#[derive(Default, Clone)]
struct Record {
    sequence: u16,
    directory: bool,
    has_data: bool,
    has_list: bool,
    // Stable tree ID for a reachable directory. Zero denotes the root or
    // a slot whose ancestors have not been resolved yet.
    node: u32,
    details: Option<Details>,
    size: u64,
    child: u32,
}

struct Name {
    name: OsString,
    file: u64,
    parent_sequence: u16,
    next: u32,
}

struct Index {
    records: Vec<Record>,
    names: Vec<Name>,
    // Only non-base records need a deferred check of the base sequence number.
    extra_sizes: Vec<(u64, u64)>,
    pending: Vec<usize>,
    deferred: Vec<(usize, u32)>,
    next_id: u32,
}

fn filetime(ticks: u64) -> Option<chrono::DateTime<chrono::Utc>> {
    let seconds = i64::try_from(ticks / 10_000_000).ok()? - 11_644_473_600;
    chrono::DateTime::from_timestamp(seconds, (ticks % 10_000_000) as u32 * 100)
}

impl Index {
    fn new(count: usize) -> io::Result<Self> {
        let mut records = Vec::new();
        records.try_reserve_exact(count).map_err(io::Error::other)?;
        records.resize(count, Record::default());
        Ok(Self {
            records,
            names: vec![],
            extra_sizes: vec![],
            pending: vec![],
            deferred: vec![],
            next_id: 1,
        })
    }

    fn add_name(&mut self, file: u64, value: &[u8]) -> io::Result<()> {
        if value.len() < 66 {
            return Err(INVALID.into());
        }
        // Namespace 2 is the DOS-only alias. Namespace 3 is also the long name.
        if value[65] == 2 {
            return Ok(());
        }
        let parent = qword(value, 0)?;
        let index = (parent & REF_MASK) as usize;
        let slot = self.records.get_mut(index).ok_or(INVALID)?;
        let len = value[64] as usize;
        let raw = value.get(66..66 + 2 * len).ok_or(INVALID)?;
        let mut wide = [0u16; 255];
        for (dst, pair) in wide.iter_mut().zip(raw.as_chunks::<2>().0) {
            *dst = u16::from_le_bytes(*pair);
        }
        let wide = &wide[..len];
        if wide.is_empty()
            || wide == [46]
            || wide == [46, 46]
            || wide.iter().any(|c| matches!(c, 0 | 47 | 58 | 92))
        {
            return Err(INVALID.into());
        }
        if slot.child == 0 && (index == ROOT || slot.node != 0) {
            self.pending.push(index);
        }
        self.names.push(Name {
            name: OsString::from_wide(wide),
            file,
            parent_sequence: (parent >> 48) as u16,
            next: slot.child,
        });
        slot.child = self.names.len().try_into().map_err(|_| INVALID)?;
        Ok(())
    }

    fn parse(&mut self, id: usize, record: &mut [u8]) -> io::Result<()> {
        let flags = word(record, 22)?;
        if flags & 1 == 0 || (id < FIRST_USER && id != ROOT) {
            return Ok(());
        }
        fixup(record)?;
        let base = qword(record, 32)?;
        let sequence = word(record, 16)?;
        let file = if base == 0 {
            self.records[id].sequence = sequence;
            self.records[id].directory = flags & 2 != 0;
            id as u64 | ((sequence as u64) << 48)
        } else {
            if base & REF_MASK < FIRST_USER as u64 {
                return Ok(());
            }
            base
        };
        attributes(record, |kind, attr| {
            match kind {
                0x10 if base == 0 => {
                    let info = resident(attr)?;
                    let mut attributes = dword(info, 32)? & !0x3000_0000;
                    if flags & 2 != 0 {
                        attributes |= 0x10;
                    }
                    self.records[id].details = Some(Details {
                        modified: filetime(qword(info, 8)?),
                        attributes,
                    });
                }
                0x20 if base == 0 => self.records[id].has_list = true,
                0x30 if id != ROOT => self.add_name(file, resident(attr)?)?,
                // Unnamed $DATA only. Logical size lives in the first extent.
                0x80 if attr[9] == 0 => {
                    let size = match attr[8] {
                        0 => resident(attr)?.len() as u64,
                        1 if qword(attr, 16)? == 0 => qword(attr, 48)?,
                        1 => return Ok(()),
                        _ => return Err(INVALID.into()),
                    };
                    if base == 0 {
                        self.records[id].has_data = true;
                        self.records[id].size = size;
                    } else {
                        self.extra_sizes.push((base, size));
                    }
                }
                _ => {}
            }
            Ok(())
        })
    }

    // Walk only new edges of reachable directories. Children of an unseen
    // directory stay linked to its slot until it gets a stable tree ID.
    fn publish(
        &mut self,
        complete: bool,
        progress: &Progress,
        send: &mut impl FnMut(Batch) -> bool,
    ) -> io::Result<()> {
        let Some(root) = self.records[ROOT].details else {
            return if complete {
                Err(INVALID.into())
            } else {
                Ok(())
            };
        };
        if complete {
            for (file, size) in self.extra_sizes.drain(..) {
                if let Some(rec) = self.records.get_mut((file & REF_MASK) as usize) {
                    if rec.sequence == (file >> 48) as u16 {
                        rec.size = size;
                    }
                }
            }
            for (slot, link) in self.deferred.drain(..) {
                let head = &mut self.records[slot].child;
                if *head == 0 {
                    self.pending.push(slot);
                }
                self.names[link as usize - 1].next = std::mem::replace(head, link);
            }
        }
        let mut batch = Batch {
            root_details: Some(root),
            capacity_hint: if self.next_id == 1 {
                self.records.len()
            } else {
                0
            },
            ..Batch::default()
        };
        while let Some(slot) = self.pending.pop() {
            cancelled(progress)?;
            let seq = self.records[slot].sequence;
            let parent = self.records[slot].node as usize;
            let mut link = std::mem::take(&mut self.records[slot].child);
            while link != 0 {
                let current = link;
                let name = &mut self.names[current as usize - 1];
                link = name.next;
                let index = (name.file & REF_MASK) as usize;
                let rec = self.records.get_mut(index).ok_or(INVALID)?;
                // An extension may precede its base record or supply the
                // unnamed data size later. Publish such files only once.
                if !complete
                    && (rec.details.is_none()
                        || (!rec.directory && (!rec.has_data || rec.has_list)))
                {
                    self.deferred.push((slot, current));
                    continue;
                }
                let Some(details) = rec.details else {
                    batch.skipped += 1;
                    continue;
                };
                if name.parent_sequence != seq
                    || rec.sequence != (name.file >> 48) as u16
                    || details.attributes & 0x400 != 0
                    || (rec.directory && rec.node != 0)
                {
                    #[cfg(test)]
                    if details.attributes & 0x400 != 0 {
                        tests::REPARSE.with_borrow_mut(|paths| {
                            if let Some(paths) = paths {
                                paths.push((parent, name.name.clone()));
                            }
                        });
                    }
                    batch.skipped += 1;
                    continue;
                }
                if rec.directory {
                    rec.node = self.next_id;
                    if rec.child != 0 {
                        self.pending.push(index);
                    }
                }
                self.next_id = self.next_id.checked_add(1).ok_or(INVALID)?;
                batch.nodes.push(Node {
                    name: std::mem::take(&mut name.name),
                    parent,
                    details,
                    bytes: if rec.directory { 0 } else { rec.size },
                    files: u64::from(!rec.directory),
                    folders: 0,
                    children: rec.directory.then(Vec::new),
                });
                if batch.nodes.len() >= 32768 {
                    cancelled(progress)?;
                    if !send(std::mem::take(&mut batch)) {
                        return Err(ErrorKind::Interrupted.into());
                    }
                }
            }
        }
        if (complete || !batch.nodes.is_empty() || batch.skipped > 0) && !send(batch) {
            return Err(ErrorKind::Interrupted.into());
        }
        Ok(())
    }
}

// Volume handles can require sector-aligned reads. Reuse aligned buffers
// so parsing one batch overlaps the following disk read.
struct Buffer {
    bytes: Vec<u8>,
    offset: usize,
}

impl Buffer {
    fn new(alignment: usize) -> Self {
        let bytes = vec![0; CHUNK + alignment];
        let offset = bytes.as_ptr().align_offset(alignment);
        Self { bytes, offset }
    }
    fn slice(&mut self, len: usize) -> &mut [u8] {
        &mut self.bytes[self.offset..self.offset + len]
    }
}

pub(super) fn scan(
    drive: char,
    progress: &Progress,
    mut emit: impl FnMut(Batch) -> bool,
) -> io::Result<()> {
    let open = || {
        OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(format!(r"\\.\{drive}:"))
    };
    let mut volume = open()?;
    let data = volume_data(&volume)?;
    let cluster = data.BytesPerCluster as usize;
    let sector = data.BytesPerSector as usize;
    let record = data.BytesPerFileRecordSegment as usize;
    let length = usize::try_from(data.MftValidDataLength).map_err(|_| INVALID)?;
    if !sector.is_power_of_two()
        || !(512..=4096).contains(&sector)
        || !cluster.is_power_of_two()
        || !(sector..=CHUNK).contains(&cluster)
        || !record.is_power_of_two()
        || !(sector..=cluster).contains(&record)
        || !length.is_multiple_of(record)
        || length / record <= FIRST_USER
        || data.MftStartLcn < 0
        || data.MftStartLcn >= data.TotalClusters
    {
        return Err(INVALID.into());
    }
    let start = (data.MftStartLcn as u64)
        .checked_mul(cluster as u64)
        .ok_or(INVALID)?;
    let mut first = Buffer::new(4096);
    volume.seek(SeekFrom::Start(start))?;
    volume.read_exact(first.slice(record))?;
    let ranges = extents(first.slice(record), &data)?;
    if ranges.first().map(|p| p.0) != Some(start) {
        return Err(INVALID.into());
    }
    let mut index = Index::new(length / record)?;
    let mut chunks = std::collections::VecDeque::new();
    let mut position = 0;
    for &(mut offset, bytes) in &ranges {
        let mut remaining = (length - position).min(bytes as usize);
        while remaining > 0 {
            let len = remaining.min(CHUNK);
            chunks.push_back((position / record, offset, len));
            offset = offset.checked_add(len as u64).ok_or(INVALID)?;
            remaining -= len;
            position += len;
        }
    }
    let readers = chunks.len().min(4);
    let chunks = std::sync::Mutex::new(chunks);
    let (recycle, buffers) = std::sync::mpsc::channel();
    let buffers = std::sync::Mutex::new(buffers);
    std::thread::scope(|scope| -> io::Result<()> {
        let (send, batches) = std::sync::mpsc::channel();
        recycle.send(first).unwrap();
        // Separate handles keep seek positions independent. Each job carries
        // its original slot number, so out-of-order completion is harmless.
        for _ in 0..readers {
            let mut handle = open()?;
            let info = volume_data(&handle)?;
            if info.VolumeSerialNumber != data.VolumeSerialNumber
                || info.MftStartLcn != data.MftStartLcn
            {
                return Err(INVALID.into());
            }
            recycle.send(Buffer::new(4096)).unwrap();
            let send = send.clone();
            let buffers = &buffers;
            let chunks = &chunks;
            scope.spawn(move || loop {
                let job = chunks.lock().unwrap().pop_front();
                let Some((start, offset, len)) = job else {
                    break;
                };
                let Ok(mut buf) = buffers.lock().unwrap().recv() else {
                    break;
                };
                if cancelled(progress).is_err() {
                    break;
                }
                let result = handle
                    .seek(SeekFrom::Start(offset))
                    .and_then(|_| handle.read_exact(buf.slice(len)))
                    .map(|_| (start, buf, len));
                if send.send(result).is_err() {
                    break;
                }
            });
        }
        drop(send);
        let mut count = 0;
        let mut last = Instant::now();
        for batch in batches {
            cancelled(progress)?;
            let (start, mut buf, len) = batch?;
            for (i, entry) in buf.slice(len).chunks_exact_mut(record).enumerate() {
                index.parse(start + i, entry)?;
            }
            count += len / record;
            progress.mft_records.store(count, Relaxed);
            let _ = recycle.send(buf);
            if last.elapsed() >= Duration::from_millis(60) {
                index.publish(false, progress, &mut emit)?;
                last = Instant::now();
            }
        }
        // Dropping the sender on every exit wakes any readers awaiting a buffer.
        drop(recycle);
        cancelled(progress)?;
        if count != length / record {
            return Err(INVALID.into());
        }
        Ok(())
    })?;
    // Avoid publishing an index from a changed run list.
    volume.seek(SeekFrom::Start(start))?;
    let mut check = Buffer::new(4096);
    volume.read_exact(check.slice(record))?;
    if extents(check.slice(record), &data)? != ranges {
        return Err(io::Error::other("$MFT moved during scan"));
    }
    index.publish(true, progress, &mut emit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::Tree;
    use std::collections::HashSet;

    thread_local! {
        pub(super) static REPARSE: std::cell::RefCell<Option<Vec<(usize, OsString)>>> = const { std::cell::RefCell::new(None) };
    }

    fn publish(index: &mut Index, tree: &mut Tree, complete: bool) {
        let mut dirty = HashSet::new();
        index
            .publish(complete, &Progress::default(), &mut |batch| {
                tree.append(batch, &mut dirty);
                true
            })
            .unwrap();
        tree.order_changed(&mut dirty);
    }

    #[test]
    fn extension_supplies_logical_size_but_named_streams_do_not() {
        let mut index = Index::new(19).unwrap();
        let mut tree = Tree::empty(Path::new("C:\\"));
        let seq = 1 << 48;
        index
            .parse(ROOT, &mut record(3, &[(0x10, vec![0; 48])]))
            .unwrap();
        index
            .parse(
                16,
                &mut record(1, &[(0x10, vec![0; 48]), (0x30, name(seq + 5, "large"))]),
            )
            .unwrap();
        publish(&mut index, &mut tree, false);
        assert!(tree.children(0).is_empty());
        let mut extension = record(1, &[(0x80, vec![0; 48])]);
        extension[32..40].copy_from_slice(&(seq + 16).to_le_bytes());
        extension[56 + 8] = 1;
        extension[56 + 16..56 + 24].fill(0);
        let bytes = 5_000_000_000u64;
        extension[56 + 48..56 + 56].copy_from_slice(&bytes.to_le_bytes());
        index.parse(17, &mut extension.clone()).unwrap();
        extension[56 + 9] = 1;
        extension[56 + 48..56 + 56].fill(0);
        index.parse(18, &mut extension).unwrap();
        publish(&mut index, &mut tree, true);
        assert_eq!((tree.nodes[0].bytes, tree.nodes[0].files), (bytes, 1));
    }

    #[test]
    fn signed_runs_and_bad_mapping_pairs() {
        let runs = |list: &[u8]| super::runs(list, 4096, 32);
        assert_eq!(
            runs(&[0x11, 2, 10, 0x11, 4, 0xfd, 0]).unwrap(),
            [(40960, 8192), (28672, 16384)]
        );
        for bad in [
            &[0x11, 2][..],
            &[1, 1, 0],
            &[0x11, 2, 31, 0],
            &[0x11, 1, 255, 0],
        ] {
            assert!(runs(bad).is_err());
        }
    }

    fn name(parent: u64, text: &str) -> Vec<u8> {
        let mut value = vec![0; 66];
        value[..8].copy_from_slice(&parent.to_le_bytes());
        value[64] = text.encode_utf16().count() as u8;
        value[65] = 1;
        value.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        value
    }

    fn record(flags: u16, attrs: &[(u32, Vec<u8>)]) -> Vec<u8> {
        let mut b = vec![0; 1024];
        b[..4].copy_from_slice(b"FILE");
        b[4] = 48;
        b[6] = 3;
        b[16] = 1;
        b[20] = 56;
        b[22..24].copy_from_slice(&flags.to_le_bytes());
        let mut pos = 56;
        for (kind, value) in attrs {
            let size = (24 + value.len()).next_multiple_of(8);
            b[pos..pos + 4].copy_from_slice(&kind.to_le_bytes());
            b[pos + 4..pos + 8].copy_from_slice(&(size as u32).to_le_bytes());
            b[pos + 16..pos + 20].copy_from_slice(&(value.len() as u32).to_le_bytes());
            b[pos + 20] = 24;
            b[pos + 24..pos + 24 + value.len()].copy_from_slice(value);
            pos += size;
        }
        b[pos..pos + 4].fill(255);
        b[24..28].copy_from_slice(&(pos as u32 + 8).to_le_bytes());
        b[48] = 7;
        b.copy_within(510..512, 50);
        b.copy_within(1022..1024, 52);
        b[510..512].copy_from_slice(&[7, 0]);
        b[1022] = 7;
        b
    }

    #[test]
    fn previews_resolve_late_parents_and_keep_ids_as_siblings_arrive() {
        const SEQ: u64 = 1 << 48;
        let root = Path::new("C:\\");
        let mut tree = Tree::empty(root);
        let mut index = Index::new(21).unwrap();
        let info = || (0x10, vec![0; 48]);
        let file = |parent, text, bytes| {
            record(
                1,
                &[
                    info(),
                    (0x30, name(SEQ + parent, text)),
                    (0x80, vec![0; bytes]),
                ],
            )
        };
        index.parse(16, &mut file(17, "first", 8)).unwrap();
        index.parse(18, &mut file(5, "top", 12)).unwrap();
        publish(&mut index, &mut tree, false);
        assert_eq!(tree.nodes.len(), 1);
        index.parse(ROOT, &mut record(3, &[info()])).unwrap();
        publish(&mut index, &mut tree, false);
        assert_eq!(tree.nodes[0].bytes, 12);
        assert_eq!(tree.children(0), [1]);
        index
            .parse(17, &mut record(3, &[info(), (0x30, name(SEQ + 5, "dir"))]))
            .unwrap();
        publish(&mut index, &mut tree, false);
        let dir = tree.directory(&root.join("dir")).unwrap();
        let first = tree.children(dir)[0];
        assert_eq!(tree.nodes[0].bytes, 20);
        assert_eq!(tree.children(0), [1, dir]);
        index.parse(19, &mut file(17, "second", 24)).unwrap();
        publish(&mut index, &mut tree, false);
        assert_eq!(tree.children(0), [dir, 1]);
        assert_eq!(tree.path(first), root.join("dir/first"));
        index.parse(20, &mut file(17, "last", 32)).unwrap();
        publish(&mut index, &mut tree, true);
        assert_eq!(tree.children(dir)[2], first);
        let total = &tree.nodes[0];
        assert_eq!(
            (total.bytes, total.files, total.folders, tree.skipped),
            (76, 4, 1, 0)
        );
    }

    #[test]
    fn out_of_order_records_links_reparse_points_and_stale_names() {
        const SEQ: u64 = 1 << 48;
        let mut index = Index::new(21).unwrap();
        let info = || (0x10, vec![0; 48]);
        let mut alias = name(SEQ + 17, "ALIAS~1");
        alias[65] = 2;
        index
            .parse(
                16,
                &mut record(
                    1,
                    &[
                        info(),
                        (0x30, name(SEQ + 17, "数据.bin")),
                        (0x30, alias),
                        (0x30, name(SEQ + 5, "link")),
                        (0x80, vec![0; 123]),
                    ],
                ),
            )
            .unwrap();
        index
            .parse(17, &mut record(3, &[info(), (0x30, name(SEQ + 5, "dir"))]))
            .unwrap();
        index.parse(ROOT, &mut record(3, &[info()])).unwrap();
        let mut junction = info();
        junction.1[33] = 4;
        index
            .parse(
                18,
                &mut record(3, &[junction, (0x30, name(SEQ + 5, "junction"))]),
            )
            .unwrap();
        index
            .parse(19, &mut record(1, &[info(), (0x30, name(5, "old"))]))
            .unwrap();
        index
            .parse(
                20,
                &mut record(1, &[info(), (0x30, name(SEQ + 18, "hidden"))]),
            )
            .unwrap();
        let root = Path::new("C:\\");
        let mut tree = Tree::empty(root);
        publish(&mut index, &mut tree, true);
        let n = &tree.nodes[0];
        assert_eq!((n.bytes, n.files, n.folders, tree.skipped), (246, 2, 1, 2));
        let dir = tree.directory(&root.join("dir")).unwrap();
        assert_eq!(tree.path(tree.children(dir)[0]), root.join("dir/数据.bin"));
        assert_eq!(filetime(116444736000000000).unwrap().timestamp(), 0);
    }

    #[test]
    fn incomplete_records_and_invalid_paths_fail_closed() {
        let mut index = Index::new(17).unwrap();
        let mut b = record(1, &[(0x80, vec![42; 500])]);
        b[510] = 0;
        assert!(index.parse(16, &mut b).is_err());
        let mut b = record(1, &[(0x80, vec![42; 500])]);
        b[60..64].fill(0);
        assert!(index.parse(16, &mut b).is_err());
        for text in ["..", "/", "C:", "a\\b"] {
            assert!(index.add_name(16, &name(5, text)).is_err());
        }
        assert_eq!(drive_root(Path::new("C:\\Windows")), None);
        assert_eq!(drive_root(Path::new("\\\\server\\share")), None);
    }

    #[test]
    #[ignore = "requires an elevated token and DISKFOLD_BENCH_ROOT on NTFS"]
    fn compare_mft_with_directories() {
        let path = std::path::PathBuf::from(std::env::var_os("DISKFOLD_BENCH_ROOT").unwrap());
        let progress = Progress::default();
        REPARSE.set(Some(Default::default()));
        let start = std::time::Instant::now();
        let mut fast = Tree::empty(&path);
        let mut dirty = HashSet::new();
        scan(drive_root(&path).unwrap(), &progress, |batch| {
            fast.append(batch, &mut dirty);
            true
        })
        .unwrap();
        fast.order_changed(&mut dirty);
        println!(
            "MFT {:?} records={}",
            start.elapsed(),
            progress.mft_records.load(Relaxed)
        );
        let excluded: HashSet<_> = REPARSE
            .take()
            .unwrap()
            .into_iter()
            .map(|(parent, name)| fast.path(parent).join(name))
            .collect();
        let normal = crate::scan::scan(&path, &progress).unwrap();
        for tree in [&fast, &normal] {
            let n = &tree.nodes[0];
            println!(
                "files={} folders={} bytes={} skipped={}",
                n.files, n.folders, n.bytes, tree.skipped
            );
        }
        // Directory ACLs and ongoing writes can cause legitimate differences.
        // Compare only paths visible to normal enumeration, without logging names.
        let (mut missing, mut sizes, mut checked) = (0, 0, 0);
        let (mut recent, mut fast_matches, mut normal_matches) = (0, 0, 0);
        let mut missing_recent = 0;
        let mut reparse = 0;
        let is_recent = |n: &Node| {
            n.details.modified.is_some_and(|t| {
                chrono::Utc::now()
                    .signed_duration_since(t)
                    .num_minutes()
                    .abs()
                    < 10
            })
        };
        let mut pending = vec![(0, 0)];
        while let Some((a, b)) = pending.pop() {
            let entries: std::collections::HashMap<_, _> = fast
                .children(a)
                .iter()
                .map(|&i| (&fast.nodes[i].name, i))
                .collect();
            for &j in normal.children(b) {
                let n = &normal.nodes[j];
                let Some(&i) = entries.get(&n.name) else {
                    reparse += usize::from(excluded.contains(&normal.path(j)));
                    missing += 1;
                    missing_recent += usize::from(is_recent(n));
                    continue;
                };
                if n.children.is_some() {
                    pending.push((i, j));
                } else {
                    checked += 1;
                    if n.bytes != fast.nodes[i].bytes {
                        sizes += 1;
                        recent += usize::from(is_recent(n));
                        if let Ok(meta) = std::fs::symlink_metadata(normal.path(j)) {
                            fast_matches += usize::from(meta.len() == fast.nodes[i].bytes);
                            normal_matches += usize::from(meta.len() == n.bytes);
                        }
                    }
                }
            }
        }
        println!("checked files={checked} missing entries={missing} including reparse points={reparse} different sizes={sizes}");
        println!("recently modified: missing={missing_recent} sizes={recent}; subsequent metadata matches: MFT={fast_matches} directory={normal_matches}");
        assert!(checked > 0);
    }
}
