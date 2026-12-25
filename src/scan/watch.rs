//! Follow changes under one scan root. The reader rearms notifications
//! independently of metadata lookups and never waits for the window.
use super::{is_link, read_directory, Details, Progress, Tree};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io,
    os::windows::{ffi::OsStringExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::{Component, Path, PathBuf},
    sync::{atomic::Ordering::Relaxed, mpsc, Arc, Mutex},
    thread,
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{ERROR_NOTIFY_ENUM_DIR, WAIT_TIMEOUT},
    Storage::FileSystem::{
        ReadDirectoryChangesW, FILE_ACTION_MODIFIED, FILE_ACTION_REMOVED,
        FILE_ACTION_RENAMED_OLD_NAME, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED,
        FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
        FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
    },
    System::IO::{CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED},
};

pub struct Watch {
    progress: Arc<Progress>,
    pub rx: mpsc::Receiver<Changes>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.progress.cancel.store(true, Relaxed);
    }
}

#[derive(Default)]
struct Pending {
    paths: BTreeMap<PathBuf, Action>,
    missed: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Action {
    Remove,
    Replace,
    Modify,
}

#[derive(Default)]
pub struct Changes {
    // Group siblings to visit a large directory once for a batch of deletions.
    parents: BTreeMap<PathBuf, HashMap<OsString, Option<Tree>>>,
    pub missed: bool,
    pub root_missing: bool,
}

impl Watch {
    pub fn start(root: &Path) -> io::Result<Self> {
        let directory = OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED)
            .open(root)?;
        let progress = Arc::new(Progress::default());
        let pending = Arc::new(Mutex::new(Pending::default()));
        let (wake, events) = mpsc::sync_channel(1);
        let (ready, armed) = mpsc::channel();
        let (tx, rx) = mpsc::sync_channel(4);
        let cancel = progress.clone();
        let queue = pending.clone();
        let fixed_drive = super::ntfs::drive_root(root).is_some();
        thread::spawn(move || {
            let _ = listen(directory, fixed_drive, &cancel, queue, wake, ready);
        });
        // Start the scan only after Windows has accepted the first request.
        armed.recv().map_err(|_| io::ErrorKind::Unsupported)?;
        let root = root.to_owned();
        let cancel = progress.clone();
        thread::spawn(move || {
            let mut retry = BTreeMap::new();
            while !retry.is_empty() || events.recv().is_ok() {
                thread::sleep(Duration::from_millis(180));
                if cancel.cancel.load(Relaxed) {
                    return;
                }
                let batch = std::mem::take(&mut *pending.lock().unwrap());
                let changes = collect(&root, batch, &cancel, &mut retry);
                if (!changes.parents.is_empty() || changes.missed) && tx.send(changes).is_err() {
                    return;
                }
            }
            if !cancel.cancel.load(Relaxed) && matches!(root.try_exists(), Ok(false)) {
                let _ = tx.send(Changes {
                    root_missing: true,
                    ..Default::default()
                });
            }
        });
        Ok(Self { progress, rx })
    }
}

fn listen(
    directory: File,
    fixed_drive: bool,
    progress: &Progress,
    pending: Arc<Mutex<Pending>>,
    wake: mpsc::SyncSender<()>,
    ready: mpsc::Sender<()>,
) -> io::Result<()> {
    let mut ready = Some(ready);
    let handle = directory.as_raw_handle();
    // Allow bursts on busy system volumes. Network filesystems cap requests at 64 KiB.
    let kib = if fixed_drive { 256 } else { 64 };
    let mut buffer = vec![0u32; kib * 1024 / size_of::<u32>()];
    while !progress.cancel.load(Relaxed) {
        let mut op = OVERLAPPED::default();
        let mut bytes = 0;
        // SAFETY: this handle has a single outstanding operation. Both op
        // and the buffer stay live until completion, including cancellation.
        let started = unsafe {
            ReadDirectoryChangesW(
                handle,
                buffer.as_mut_ptr().cast(),
                size_of_val(&buffer[..]) as u32,
                1,
                FILE_NOTIFY_CHANGE_DIR_NAME
                    | FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_SIZE
                    | FILE_NOTIFY_CHANGE_LAST_WRITE,
                std::ptr::null_mut(),
                &mut op,
                None,
            )
        };
        if started == 0 {
            return Err(io::Error::last_os_error());
        }
        if let Some(sender) = ready.take() {
            let _ = sender.send(());
        }
        loop {
            // SAFETY: op belongs to the active request on this handle.
            if unsafe { GetOverlappedResultEx(handle, &op, &mut bytes, 200, 0) } != 0 {
                break;
            }
            let error = io::Error::last_os_error();
            match error.raw_os_error().map(|n| n as u32) {
                Some(WAIT_TIMEOUT) if !progress.cancel.load(Relaxed) => continue,
                Some(ERROR_NOTIFY_ENUM_DIR) => {
                    bytes = 0;
                    break;
                }
                _ => {
                    // SAFETY: wait even if completion raced with CancelIoEx.
                    unsafe {
                        CancelIoEx(handle, &op);
                        GetOverlappedResult(handle, &op, &mut bytes, 1);
                    }
                    return Err(error);
                }
            }
        }
        let mut queue = pending.lock().unwrap();
        if bytes == 0 || !queue.decode(&buffer, bytes as usize) {
            queue.missed = true;
        }
        drop(queue);
        let _ = wake.try_send(());
    }
    Ok(())
}

impl Pending {
    fn decode(&mut self, words: &[u32], bytes: usize) -> bool {
        let mut offset = 0;
        let mut complete = true;
        while offset + 12 <= bytes {
            let Some(entry) = words.get(offset / 4..) else {
                return false;
            };
            let Some(&[next, action, length]) = entry.first_chunk::<3>() else {
                return false;
            };
            let len = length as usize;
            if len == 0
                || !len.is_multiple_of(2)
                || offset + 12 + len > bytes
                || bytes > size_of_val(words)
            {
                return false;
            }
            // SAFETY: the checked file name immediately follows three DWORDs.
            let name =
                unsafe { std::slice::from_raw_parts(entry[3..].as_ptr().cast::<u16>(), len / 2) };
            let relative = PathBuf::from(OsString::from_wide(name));
            if !relative
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
                || name.contains(&0)
                || name.contains(&(b':' as u16))
            {
                // A bad path doesn't invalidate the next well-framed record.
                complete = false;
            } else if self.paths.len() >= 65536 && !self.paths.contains_key(&relative) {
                self.missed = true;
            } else {
                match action {
                    FILE_ACTION_MODIFIED => {
                        self.paths.entry(relative).or_insert(Action::Modify);
                    }
                    FILE_ACTION_REMOVED | FILE_ACTION_RENAMED_OLD_NAME => {
                        self.paths.insert(relative, Action::Remove);
                    }
                    _ => {
                        self.paths.insert(relative, Action::Replace);
                    }
                }
            }
            if next == 0 {
                return complete;
            }
            if (next as usize) < 12 + len || !next.is_multiple_of(4) {
                return false;
            }
            offset += next as usize;
        }
        false
    }
}

// A move into the watched root may only report the top directory. Enumerate
// it on the metadata worker without starting a thread pool for each folder.
fn branch(path: &Path, meta: &fs::Metadata, progress: &Progress) -> io::Result<Tree> {
    let mut tree = Tree::empty(path);
    tree.nodes[0].details = Details::read(meta);
    let mut dirty = HashSet::new();
    let mut pending = vec![(0, path.to_owned())];
    while let Some((id, directory)) = pending.pop() {
        let start = tree.nodes.len();
        let last = read_directory(id, &directory, progress, |batch| {
            tree.append(batch, &mut dirty);
            true
        })?;
        tree.append(last, &mut dirty);
        for (i, node) in tree.nodes.iter().enumerate().skip(start) {
            if node.children.is_some() {
                pending.push((i, directory.join(&node.name)));
            }
        }
    }
    tree.order_changed(&mut dirty);
    Ok(tree)
}

fn collect(
    root: &Path,
    mut pending: Pending,
    progress: &Progress,
    retry: &mut BTreeMap<PathBuf, Action>,
) -> Changes {
    // Retry unreadable paths once on the next batch, even on an idle volume.
    // A later remove or replace wins over any older notification.
    let previous = std::mem::take(retry);
    for (path, &action) in &previous {
        let current = pending.paths.entry(path.clone()).or_insert(action);
        if *current == Action::Modify {
            *current = action;
        }
    }
    let mut changes = Changes {
        missed: pending.missed,
        ..Default::default()
    };
    let mut covered: Option<PathBuf> = None;
    for (relative, action) in pending.paths {
        if progress.cancel.load(Relaxed) {
            break;
        }
        // A moved directory can arrive with thousands of child notifications.
        if covered
            .as_ref()
            .is_some_and(|dir| relative.starts_with(dir))
        {
            continue;
        }
        let path = root.join(&relative);
        let replacement = if action == Action::Remove {
            None
        } else {
            let result = match fs::symlink_metadata(&path) {
                Ok(meta) if is_link(&meta) => Ok(None),
                Ok(meta) if meta.is_file() => {
                    let mut tree = Tree::empty(&path);
                    let file = &mut tree.nodes[0];
                    file.details = Details::read(&meta);
                    file.bytes = meta.len();
                    file.files = 1;
                    file.children = None;
                    Ok(Some(tree))
                }
                Ok(_) if action == Action::Modify => continue,
                // Skipped children (including junctions) are normal during a scan.
                Ok(meta) => branch(&path, &meta, progress).map(Some),
                Err(e) => Err(e),
            };
            match result {
                Ok(tree) => tree,
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(_) => {
                    if previous.contains_key(&relative) {
                        changes.missed = true;
                    } else {
                        retry.insert(relative, action);
                    }
                    continue;
                }
            }
        };
        covered = Some(relative);
        if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
            changes
                .parents
                .entry(parent.to_owned())
                .or_default()
                .insert(name.to_owned(), replacement);
        }
    }
    changes
}

impl Tree {
    // IDs are also held by UI callbacks. Leave removed slots empty until the
    // next model rebuild so a stale click cannot open an unrelated new file.
    pub fn present(&self, id: usize) -> bool {
        self.nodes.get(id).is_some_and(|node| !node.name.is_empty())
    }

    fn detach(&mut self, id: usize) {
        let mut stack = vec![id];
        while let Some(current) = stack.pop() {
            let node = &mut self.nodes[current];
            node.name = OsString::new();
            if let Some(children) = node.children.take() {
                stack.extend(children);
            }
        }
    }

    fn attach(&mut self, parent: usize, subtree: Tree) {
        let base = self.nodes.len();
        self.nodes[parent].children.as_mut().unwrap().push(base);
        for (i, mut node) in subtree.nodes.into_iter().enumerate() {
            node.parent = if i == 0 { parent } else { base + node.parent };
            if let Some(children) = &mut node.children {
                for id in children {
                    *id += base;
                }
            }
            self.nodes.push(node);
        }
    }

    // Old lazy row models may still reference the original tree. Keep their
    // IDs valid and build a separate, dense index without touching the disk.
    pub fn compacted(&self) -> (Self, Vec<usize>) {
        let mut ids = Vec::with_capacity(self.nodes.len() + 1);
        let mut count = 0;
        for node in &self.nodes {
            ids.push(count);
            count += usize::from(!node.name.is_empty());
        }
        ids.push(count);
        let mut nodes = Vec::with_capacity(count);
        for node in self.nodes.iter().filter(|node| !node.name.is_empty()) {
            let mut node = node.clone();
            node.parent = ids[node.parent];
            if let Some(children) = &mut node.children {
                for child in children {
                    *child = ids[*child];
                }
            }
            nodes.push(node);
        }
        (
            Self {
                root: self.root.clone(),
                nodes,
                skipped: self.skipped,
            },
            ids,
        )
    }

    pub fn apply(&mut self, changes: Changes) -> HashSet<usize> {
        let mut dirty = HashSet::new();
        for (path, mut entries) in changes.parents {
            let Some(parent) = self.directory(&path) else {
                continue;
            };
            let mut ids = self.nodes[parent].children.take().unwrap();
            let mut changed = false;
            ids.retain(|&id| {
                let Some(new) = entries.remove(&self.nodes[id].name) else {
                    return true;
                };
                if let Some(mut subtree) = new {
                    let node = &mut self.nodes[id];
                    if node.children.is_none() && subtree.nodes[0].children.is_none() {
                        let mut replacement = subtree.nodes.pop().unwrap();
                        replacement.parent = parent;
                        if node.bytes != replacement.bytes || node.details != replacement.details {
                            *node = replacement;
                            changed = true;
                        }
                        return true;
                    }
                    entries.insert(node.name.clone(), Some(subtree));
                }
                self.detach(id);
                changed = true;
                false
            });
            self.nodes[parent].children = Some(ids);
            for subtree in entries.into_values().flatten() {
                self.attach(parent, subtree);
                changed = true;
            }
            if changed {
                let mut id = parent;
                while dirty.insert(id) && id != 0 {
                    id = self.nodes[id].parent;
                }
            }
        }
        // Parent IDs precede descendants, so a single bottom-up pass suffices
        // even when several changes affect the same ancestors.
        let mut order: Vec<_> = dirty.iter().copied().collect();
        order.sort_unstable();
        for id in order.into_iter().rev() {
            let mut children = self.nodes[id].children.take().unwrap();
            self.sort(&mut children);
            let (mut bytes, mut files, mut folders) = (0u64, 0, 0);
            for &child in &children {
                let node = &self.nodes[child];
                bytes = bytes.saturating_add(node.bytes);
                files += node.files;
                folders += node.folders + u64::from(node.children.is_some());
            }
            let node = &mut self.nodes[id];
            node.children = Some(children);
            node.bytes = bytes;
            node.files = files;
            node.folders = folders;
        }
        dirty
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::ComponentHandle;

    #[test]
    fn repeated_gaps_keep_the_view_and_apply_other_changes() {
        let (ui, _) = crate::tests::test_window();
        ui.show().unwrap();
        let root = std::env::temp_dir().join(format!("diskfold-gaps-{}", std::process::id()));
        let dir = root.join("folder");
        fs::create_dir_all(&dir).unwrap();
        let progress = Arc::new(Progress::default());
        let tree = super::super::scan(&root, &progress).unwrap();
        let folder = tree.directory(&dir).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut state = crate::State {
            tree: Some(Arc::new(tree.into())),
            watch: Some(Watch {
                progress: progress.clone(),
                rx,
            }),
            ..Default::default()
        };
        state.navigate(&ui, 0);
        state.open(&ui, folder);
        let file = PathBuf::from("folder/test.txt");
        for (missed, size) in [(true, 10), (true, 20), (false, 30)] {
            fs::write(root.join(&file), vec![1; size]).unwrap();
            let batch = Pending {
                missed,
                paths: BTreeMap::from([(file.clone(), Action::Modify)]),
            };
            tx.send(collect(&root, batch, &progress, &mut BTreeMap::new()))
                .unwrap();
            state.tick(&ui);
            assert!(state.job.is_none(), "{}", ui.get_status());
            assert_eq!(state.root, folder);
            assert_eq!(state.history, [0]);
            assert_eq!(state.active().unwrap().nodes[folder].bytes, size as u64);
            assert!(ui.get_status().contains("F5"));
        }
        fs::remove_file(root.join(file)).unwrap();
        fs::remove_dir(dir).unwrap();
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn locked_directory_is_retried_once_without_discarding_siblings() {
        let root = std::env::temp_dir().join(format!("diskfold-retry-{}", std::process::id()));
        let dir = root.join("locked");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("child"), [1; 12]).unwrap();
        fs::write(root.join("other"), [1; 8]).unwrap();
        let lock = || {
            OpenOptions::new()
                .access_mode(FILE_LIST_DIRECTORY)
                .share_mode(0)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(&dir)
                .unwrap()
        };
        let batch = || Pending {
            paths: BTreeMap::from([
                ("locked".into(), Action::Replace),
                ("other".into(), Action::Modify),
            ]),
            ..Default::default()
        };
        let progress = Progress::default();
        let mut retry = BTreeMap::new();
        let mut tree = Tree::empty(&root);
        let handle = lock();
        let changes = collect(&root, batch(), &progress, &mut retry);
        assert!(!changes.missed);
        assert_eq!(retry.len(), 1);
        tree.apply(changes);
        assert_eq!(tree.nodes[0].bytes, 8);
        drop(handle);
        let changes = collect(&root, Pending::default(), &progress, &mut retry);
        assert!(!changes.missed && retry.is_empty());
        tree.apply(changes);
        assert_eq!(tree.nodes[0].bytes, 20);
        let handle = lock();
        assert!(!collect(&root, batch(), &progress, &mut retry).missed);
        assert!(collect(&root, Pending::default(), &progress, &mut retry).missed);
        assert!(retry.is_empty());
        drop(handle);
        fs::remove_file(dir.join("child")).unwrap();
        fs::remove_file(root.join("other")).unwrap();
        fs::remove_dir(dir).unwrap();
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn compaction_preserves_navigation_and_search_without_a_scan() {
        let (ui, _) = crate::tests::test_window();
        ui.show().unwrap();
        let root = std::env::temp_dir().join(format!("diskfold-compact-{}", std::process::id()));
        let dir = root.join("keep");
        fs::create_dir_all(&dir).unwrap();
        let progress = Arc::new(Progress::default());
        let mut tree = Tree::empty(&root);
        let mut empty = tree.nodes[0].clone();
        empty.name.clear();
        empty.children = None;
        tree.nodes.resize(66_000, empty);
        let folder = tree.nodes.len();
        tree.attach(0, Tree::empty(&dir));
        tree.nodes[0].folders = 1;
        let (tx, rx) = mpsc::channel();
        let mut state = crate::State {
            tree: Some(Arc::new(tree.into())),
            watch: Some(Watch {
                progress: progress.clone(),
                rx,
            }),
            ..Default::default()
        };
        state.navigate(&ui, 0);
        state.open(&ui, folder);
        ui.set_query("test".into());
        ui.set_show_list(true);
        fs::write(dir.join("test.txt"), [1; 30]).unwrap();
        let batch = Pending {
            paths: BTreeMap::from([("keep/test.txt".into(), Action::Replace)]),
            ..Default::default()
        };
        tx.send(collect(&root, batch, &progress, &mut BTreeMap::new()))
            .unwrap();
        state.tick(&ui);
        assert!(state.job.is_none() && state.watch.is_some());
        assert_eq!(state.history, [0]);
        assert_eq!(state.active().unwrap().nodes.len(), 3);
        assert_eq!(state.active().unwrap().path(state.root), dir);
        assert_eq!(ui.get_selected(), state.root as i32);
        assert!(state.expanded.contains(&state.root));
        assert_eq!(state.listing, [2]);
        assert_eq!(state.active().unwrap().path(2), dir.join("test.txt"));
        fs::remove_file(dir.join("test.txt")).unwrap();
        fs::remove_dir(dir).unwrap();
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn batched_deletions_reduce_totals_in_steps_and_match_a_rescan() {
        let root = std::env::temp_dir().join(format!("diskfold-bulk-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let dir = root.join("folder");
        fs::create_dir(&dir).unwrap();
        for i in 0..1200 {
            fs::write(dir.join(i.to_string()), [0; 256]).unwrap();
        }
        let progress = Progress::default();
        let mut tree = super::super::scan(&root, &progress).unwrap();
        let folder = tree.directory(&dir).unwrap();
        let watch = Watch::start(&root).unwrap();
        for step in 0..3 {
            let begin = std::time::Instant::now();
            for index in 400 * step..400 * (step + 1) {
                fs::remove_file(dir.join(index.to_string())).unwrap();
            }
            let remaining = 1200 - (step + 1) * 400;
            while tree.nodes[0].files > remaining {
                let changes = watch.rx.recv_timeout(Duration::from_secs(5)).unwrap();
                assert!(!changes.missed);
                tree.apply(changes);
            }
            println!(
                "remaining={} bytes={} update={:?}",
                remaining,
                tree.nodes[0].bytes,
                begin.elapsed()
            );
            assert_eq!(tree.nodes[0].bytes, remaining * 256);
            assert_eq!(tree.nodes[folder].files, remaining);
            assert_eq!(tree.children(folder).len(), remaining as usize);
            assert_eq!(tree.nodes[0].folders, 1);
        }
        fs::remove_dir(&dir).unwrap();
        while tree.nodes[0].folders != 0 {
            tree.apply(watch.rx.recv_timeout(Duration::from_secs(5)).unwrap());
        }
        let current = super::super::scan(&root, &progress).unwrap();
        assert_eq!(tree.nodes[0].bytes, current.nodes[0].bytes);
        assert_eq!(tree.children(0), current.children(0));
        drop(watch);
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn rejects_truncated_notifications_and_paths_outside_the_root() {
        let mut pending = Pending::default();
        assert!(!pending.decode(&[0, 1, 30], 12));
        assert!(!pending.decode(&[0, 1, 4, 0x002e002e], 16));
        assert!(pending.paths.is_empty());
        assert!(!pending.decode(&[16, 1, 4, 0x002e002e, 0, 1, 2, 0x0061], 32));
        assert_eq!(pending.paths.len(), 1);
        assert!(pending.paths.contains_key(Path::new("a")));
    }
}
