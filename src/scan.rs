use std::{
    collections::HashSet,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[cfg(windows)]
mod ntfs;
#[cfg(windows)]
pub mod watch;

pub type SharedTree = std::sync::Arc<std::sync::RwLock<Tree>>;

#[derive(Default)]
pub struct Progress {
    pub cancel: AtomicBool,
    pub mft_records: AtomicUsize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Details {
    pub modified: Option<chrono::DateTime<chrono::Utc>>,
    pub attributes: u32,
}

impl Details {
    // A filesystem timestamp can exceed the representable range of a calendar.
    fn timestamp(time: SystemTime) -> Option<chrono::DateTime<chrono::Utc>> {
        let nanos = match time.duration_since(UNIX_EPOCH) {
            Ok(d) => d.as_nanos() as i128,
            Err(e) => -(e.duration().as_nanos() as i128),
        };
        chrono::DateTime::from_timestamp(
            nanos.div_euclid(1_000_000_000).try_into().ok()?,
            nanos.rem_euclid(1_000_000_000) as u32,
        )
    }

    fn read(meta: &fs::Metadata) -> Self {
        Self {
            modified: meta.modified().ok().and_then(Self::timestamp),
            #[cfg(windows)]
            attributes: std::os::windows::fs::MetadataExt::file_attributes(meta),
            #[cfg(not(windows))]
            attributes: u32::from(meta.permissions().readonly()),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Node {
    pub details: Details,
    pub name: OsString,
    pub parent: usize,
    pub bytes: u64,
    pub files: u64,
    pub folders: u64,
    pub children: Option<Vec<usize>>,
}

#[derive(Debug)]
pub struct Tree {
    pub root: PathBuf,
    pub nodes: Vec<Node>,
    pub skipped: u64,
}

impl Tree {
    pub fn path(&self, mut id: usize) -> PathBuf {
        let mut parts = vec![];
        while id != 0 {
            parts.push(&self.nodes[id].name);
            id = self.nodes[id].parent;
        }
        let mut path = self.root.clone();
        path.extend(parts.into_iter().rev());
        path
    }

    pub fn children(&self, id: usize) -> &[usize] {
        self.nodes[id].children.as_deref().unwrap_or_default()
    }

    fn resolve(&self, path: &Path) -> Option<(usize, bool)> {
        let mut parts = path.iter();
        for name in self.root.iter() {
            if !same_name(name, parts.next()?) {
                return None;
            }
        }
        let mut parent = 0;
        for name in parts {
            let candidates = self.children(parent);
            let exact = candidates.iter().find(|&&id| self.nodes[id].name == name);
            let Some(&id) = exact.or_else(|| {
                candidates
                    .iter()
                    .find(|&&id| same_name(&self.nodes[id].name, name))
            }) else {
                return Some((parent, false));
            };
            if self.nodes[id].children.is_none() {
                return Some((parent, false));
            }
            parent = id;
        }
        Some((parent, true))
    }

    pub fn directory(&self, path: &Path) -> Option<usize> {
        self.resolve(path)
            .and_then(|(id, complete)| complete.then_some(id))
    }

    pub fn nearest_directory(&self, path: &Path) -> usize {
        self.resolve(path).map_or(0, |(id, _)| id)
    }

    pub fn sort(&self, ids: &mut [usize]) {
        // During a scan most children are already ordered. A stable sort can
        // merge existing runs with newly appended entries in linear time.
        ids.sort_by(|&a, &b| {
            let (a, b) = (&self.nodes[a], &self.nodes[b]);
            b.bytes.cmp(&a.bytes).then_with(|| a.name.cmp(&b.name))
        });
    }

    pub fn find(&self, root: usize, query: &str, progress: &Progress) -> Option<Vec<usize>> {
        cancelled(progress).ok()?;
        if query.is_empty() {
            return Some(self.children(root).to_vec());
        }
        let query = query.to_lowercase();
        let mut pending = vec![root];
        let mut found = vec![];
        while let Some(parent) = pending.pop() {
            for &id in self.children(parent) {
                cancelled(progress).ok()?;
                let node = &self.nodes[id];
                if node.children.is_some() {
                    pending.push(id);
                }
                if node.name.to_string_lossy().to_lowercase().contains(&query) {
                    found.push(id);
                }
            }
        }
        cancelled(progress).ok()?;
        self.sort(&mut found);
        Some(found)
    }
}

fn same_name(a: &std::ffi::OsStr, b: &std::ffi::OsStr) -> bool {
    a == b || (cfg!(windows) && a.eq_ignore_ascii_case(b))
}

// Send ownership of new nodes in scan order. IDs never change as the map grows.
// The bounded channel limits queued memory if the window is busy or minimized.
#[derive(Default)]
pub struct Batch {
    root_details: Option<Details>,
    capacity_hint: usize,
    nodes: Vec<Node>,
    skipped: u64,
}

pub enum Update {
    #[cfg(windows)]
    Watching(Option<watch::Watch>),
    Append(Batch),
    Reset,
    Finished(io::Result<()>),
}

pub fn run(
    root: &Path,
    progress: &Progress,
    mut send: impl FnMut(Update) -> bool,
) -> io::Result<()> {
    cancelled(progress)?;
    #[cfg(windows)]
    if !send(Update::Watching(watch::Watch::start(root).ok())) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    #[cfg(windows)]
    if let Some(drive) = ntfs::drive_root(root) {
        let mut published = false;
        let result = ntfs::scan(drive, progress, |batch| {
            published = true;
            send(Update::Append(batch))
        });
        if result.is_ok() {
            return result;
        }
        #[cfg(test)]
        eprintln!("NTFS fallback: {}", result.unwrap_err());
        cancelled(progress)?;
        progress.mft_records.store(0, Relaxed);
        // The directory walk starts its own ID sequence. Discard the MFT
        // preview first, even if there are still queued batches in transit.
        if published && !send(Update::Reset) {
            return Err(io::ErrorKind::Interrupted.into());
        }
    }
    stream(root, progress, |batch| send(Update::Append(batch)))
}

impl Tree {
    pub fn empty(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
            nodes: vec![Node {
                details: Details::default(),
                name: root.file_name().unwrap_or(root.as_os_str()).to_owned(),
                parent: 0,
                bytes: 0,
                files: 0,
                folders: 0,
                children: Some(vec![]),
            }],
            skipped: 0,
        }
    }

    pub fn append(&mut self, batch: Batch, dirty: &mut HashSet<usize>) {
        if batch.capacity_hint > 0 {
            let _ = self.nodes.try_reserve_exact(batch.capacity_hint);
        }
        if let Some(details) = batch.root_details {
            self.nodes[0].details = details;
        }
        self.skipped += batch.skipped;
        // Aggregate consecutive siblings once, even when a directory spans batches.
        let start = self.nodes.len();
        self.nodes.extend(batch.nodes);
        let mut next = start;
        while next < self.nodes.len() {
            let parent = self.nodes[next].parent;
            let first = next;
            let (mut bytes, mut files, mut folders) = (0u64, 0, 0);
            while next < self.nodes.len() && self.nodes[next].parent == parent {
                let node = &self.nodes[next];
                bytes = bytes.saturating_add(node.bytes);
                files += node.files;
                folders += u64::from(node.children.is_some());
                next += 1;
            }
            self.nodes[parent]
                .children
                .as_mut()
                .unwrap()
                .extend(first..next);
            let mut id = parent;
            let mut mark = true;
            loop {
                // An already marked directory has all its ancestors marked too.
                mark = mark && dirty.insert(id);
                let n = &mut self.nodes[id];
                n.bytes = n.bytes.saturating_add(bytes);
                n.files += files;
                n.folders += folders;
                if id == 0 {
                    break;
                }
                id = n.parent;
            }
        }
    }

    pub fn order_changed(&mut self, dirty: &mut HashSet<usize>) {
        for id in dirty.drain() {
            let mut children = self.nodes[id].children.take().unwrap();
            self.sort(&mut children);
            self.nodes[id].children = Some(children);
        }
    }
}

fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Includes junctions and cloud placeholders. Never descend through a reparse point.
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    metadata.is_symlink()
}

fn cancelled(progress: &Progress) -> io::Result<()> {
    if progress.cancel.load(Relaxed) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok(())
}

fn stream(root: &Path, progress: &Progress, mut send: impl FnMut(Batch) -> bool) -> io::Result<()> {
    cancelled(progress)?;
    let meta = fs::symlink_metadata(root)?;
    if is_link(&meta) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "请选择非链接的实际目录",
        ));
    }
    use std::sync::{mpsc, Mutex};

    let workers = std::thread::available_parallelism()
        .map_or(4, usize::from)
        .clamp(1, 12);
    let (tasks, work) = mpsc::channel::<(usize, PathBuf)>();
    let work = Mutex::new(work);
    std::thread::scope(|scope| {
        // Workers only enumerate. The coordinator assigns stable IDs before
        // dispatching children, so every parent arrives before its descendants.
        let (tx, rx) = mpsc::sync_channel(workers * 2);
        for _ in 0..workers {
            let tx = tx.clone();
            let work = &work;
            scope.spawn(move || loop {
                let task = work.lock().unwrap().recv();
                let Ok((id, path)) = task else { break };
                let result = read_directory(id, &path, progress, |chunk| {
                    tx.send(Ok((path.clone(), chunk, false))).is_ok()
                });
                if tx.send(result.map(|chunk| (path, chunk, true))).is_err() {
                    break;
                }
            });
        }
        drop(tx);
        let mut pending = vec![(0, root.to_owned())];
        let mut active = 0;
        let mut next_id = 1;
        let mut batch = Batch {
            root_details: Some(Details::read(&meta)),
            ..Batch::default()
        };
        let mut last = Instant::now();
        while active > 0 || !pending.is_empty() {
            cancelled(progress)?;
            while active < workers * 2 {
                let Some(task) = pending.pop() else { break };
                tasks.send(task).unwrap();
                active += 1;
            }
            let (path, chunk, done) = rx.recv().map_err(|_| io::ErrorKind::Interrupted)??;
            active -= usize::from(done);
            batch.skipped += chunk.skipped;
            for node in chunk.nodes {
                if node.children.is_some() {
                    pending.push((next_id, path.join(&node.name)));
                }
                next_id += 1;
                batch.nodes.push(node);
            }
            if batch.nodes.len() >= 4096 || last.elapsed() >= Duration::from_millis(60) {
                if !send(std::mem::take(&mut batch)) {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                last = Instant::now();
            }
        }
        // Close both channels before the scope joins idle or blocked workers.
        drop(tasks);
        drop(rx);
        cancelled(progress)?;
        if !send(batch) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(())
    })
}

fn read_directory(
    id: usize,
    path: &Path,
    progress: &Progress,
    mut emit: impl FnMut(Batch) -> bool,
) -> io::Result<Batch> {
    cancelled(progress)?;
    let mut chunk = Batch::default();
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(e) if id == 0 => return Err(e),
        Err(_) => {
            chunk.skipped = 1;
            return Ok(chunk);
        }
    };
    let mut last = Instant::now();
    for item in entries {
        cancelled(progress)?;
        let Ok((name, meta)) = item.and_then(|e| Ok((e.file_name(), e.metadata()?))) else {
            chunk.skipped += 1;
            continue;
        };
        if is_link(&meta) || !(meta.is_dir() || meta.is_file()) {
            chunk.skipped += 1;
            continue;
        }
        chunk.nodes.push(Node {
            details: Details::read(&meta),
            name,
            parent: id,
            bytes: if meta.is_file() { meta.len() } else { 0 },
            files: u64::from(meta.is_file()),
            folders: 0,
            children: meta.is_dir().then(Vec::new),
        });
        if chunk.nodes.len() >= 4096
            || (chunk.nodes.len().is_multiple_of(128)
                && last.elapsed() >= Duration::from_millis(60))
        {
            if !emit(std::mem::take(&mut chunk)) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            last = Instant::now();
        }
    }
    Ok(chunk)
}

#[cfg(test)]
pub fn scan(root: &Path, progress: &Progress) -> io::Result<Tree> {
    let mut tree = Tree::empty(root);
    let mut dirty = HashSet::new();
    stream(root, progress, |batch| {
        tree.append(batch, &mut dirty);
        true
    })?;
    tree.order_changed(&mut dirty);
    Ok(tree)
}

pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut i = 0;
    while value >= 1024.0 {
        value /= 1024.0;
        i += 1;
    }
    format!("{value:.2} {}", UNITS[i])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregates_and_searches_within_current_directory() {
        let root = std::env::temp_dir().join(format!("diskfold-test-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let sub = root.join("子目录");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("Large.MP4"), [0; 1500]).unwrap();
        fs::write(root.join("other.mp4"), [0; 500]).unwrap();
        fs::write(root.join("empty"), []).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&root, sub.join("loop")).unwrap();
        let progress = Progress::default();
        let t = scan(&root, &progress).unwrap();
        fs::remove_dir_all(&root).unwrap();
        assert_eq!((t.nodes[0].bytes, t.nodes[0].files), (2000, 3));
        assert_eq!(t.nodes.len() - 1, 4);
        assert!(t.nodes[0].details.modified.is_some());
        let dir = t.children(0)[0];
        assert_eq!(t.path(dir), sub);
        assert_eq!(t.directory(&sub), Some(dir));
        #[cfg(windows)]
        assert_eq!(
            t.directory(Path::new(&root.to_string_lossy().to_ascii_uppercase())),
            Some(0)
        );
        assert_eq!(t.directory(&root.join("other.mp4")), None);
        assert_eq!(t.directory(&root.join("missing")), None);
        assert_eq!(t.nodes[0].folders, 1);
        let find = |id, query| t.find(id, query, &progress).unwrap();
        assert_eq!(find(0, ".mp4").len(), 2);
        assert_eq!(find(dir, "large"), t.children(dir));
        assert_eq!(find(0, "子目"), [dir]);
        assert_eq!(t.path(find(0, ".mp4")[0]), sub.join("Large.MP4"));
        assert_eq!(t.nodes[*t.children(0).last().unwrap()].bytes, 0);
        #[cfg(unix)]
        assert_eq!(t.skipped, 1);
        assert!(scan(&root, &progress).is_err());
    }

    #[test]
    fn refresh_finds_surviving_parent_when_a_directory_becomes_a_file() {
        let root = std::env::temp_dir().join(format!("diskfold-refresh-{}", std::process::id()));
        let nested = root.join("parent").join("nested");
        fs::create_dir_all(&nested).unwrap();
        let before = scan(&root, &Progress::default()).unwrap();
        let id = before.nearest_directory(&nested);
        assert_eq!(before.path(id), nested);
        fs::remove_dir(&nested).unwrap();
        fs::write(&nested, []).unwrap();
        let after = scan(&root, &Progress::default()).unwrap();
        fs::remove_dir_all(&root).unwrap();
        let restored = after.nearest_directory(&before.path(id));
        assert_eq!(after.path(restored), root.join("parent"));
        assert_eq!(after.nearest_directory(&root.join("other")), 0);
    }

    #[test]
    fn timestamps_before_epoch_and_outside_calendar_are_safe() {
        let before = UNIX_EPOCH - Duration::from_nanos(100);
        assert_eq!(Details::timestamp(before).unwrap().timestamp_millis(), -1);
        if let Some(future) = UNIX_EPOCH.checked_add(Duration::from_secs(10_000_000_000_000)) {
            assert!(Details::timestamp(future).is_none());
        }
    }

    #[test]
    fn cancelled_search_does_not_produce_results() {
        let tree = Tree::empty(Path::new("root"));
        let progress = Progress::default();
        assert_eq!(tree.find(0, "missing", &progress), Some(vec![]));
        progress.cancel.store(true, Relaxed);
        assert!(tree.find(0, "missing", &progress).is_none());
    }

    #[test]
    fn cancellation_precedes_io() {
        let p = Progress::default();
        p.cancel.store(true, Relaxed);
        assert_eq!(
            scan(Path::new("missing"), &p).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
    }

    #[test]
    fn parallel_scan_preserves_paths_hard_links_and_counts() {
        let root = std::env::temp_dir().join(format!("diskfold-pool-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let source = root.join("source");
        fs::write(&source, [1; 17]).unwrap();
        for i in 0..64 {
            let dir = root.join(i.to_string()).join("nested");
            fs::create_dir_all(&dir).unwrap();
            fs::hard_link(&source, dir.join("link")).unwrap();
        }
        let tree = scan(&root, &Progress::default()).unwrap();
        let n = &tree.nodes[0];
        assert_eq!(
            (n.bytes, n.files, n.folders, tree.skipped),
            (65 * 17, 65, 128, 0)
        );
        for i in 0..64 {
            let path = root.join(i.to_string()).join("nested");
            let id = tree.directory(&path).unwrap();
            assert_eq!(tree.path(tree.children(id)[0]), path.join("link"));
        }
        let err = stream(&root, &Progress::default(), |_| false).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn live_batches_keep_ids_when_ancestor_ranks_change() {
        let mut tree = Tree::empty(Path::new("root"));
        let mut dirty = HashSet::new();
        let node = |name: &str, parent, bytes: Option<u64>| Node {
            details: Details::default(),
            name: name.into(),
            parent,
            bytes: bytes.unwrap_or(0),
            files: u64::from(bytes.is_some()),
            folders: 0,
            children: bytes.is_none().then(Vec::new),
        };
        tree.append(
            Batch {
                nodes: vec![
                    node("large", 0, Some(40)),
                    node("folder", 0, None),
                    node("first", 2, Some(5)),
                ],
                skipped: 1,
                ..Batch::default()
            },
            &mut dirty,
        );
        tree.order_changed(&mut dirty);
        assert_eq!(tree.children(0), &[1, 2]);
        let selected = tree.path(3);
        tree.append(
            Batch {
                nodes: vec![
                    node("second", 2, Some(50)),
                    node("sub", 2, None),
                    node("third", 5, Some(10)),
                ],
                skipped: 2,
                ..Batch::default()
            },
            &mut dirty,
        );
        tree.order_changed(&mut dirty);
        assert_eq!(tree.children(0), &[2, 1]);
        assert_eq!(tree.children(2), &[4, 5, 3]);
        assert_eq!(selected, tree.path(3));
        assert_eq!(
            (
                tree.nodes[0].bytes,
                tree.nodes[0].files,
                tree.nodes[0].folders,
                tree.skipped
            ),
            (105, 4, 2, 3)
        );
    }

    #[test]
    fn binary_units() {
        assert_eq!(size(0), "0 B");
        assert_eq!(size(1024), "1.00 KiB");
        assert_eq!(size(u64::MAX), "16.00 EiB");
    }
}
