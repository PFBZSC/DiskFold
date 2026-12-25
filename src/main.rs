#![windows_subsystem = "windows"]

mod drives;
mod permissions;
mod scan;
mod theme;
mod treemap;
mod view;

use scan::{size, Progress, SharedTree, Tree};
use slint::winit_030::{winit::dpi::PhysicalPosition, WinitWindowAccessor};
use slint::{ComponentHandle, Model, ModelRc, Timer, TimerMode};
use std::{
    cell::RefCell,
    collections::HashSet,
    path::{Path, PathBuf},
    process::Command,
    rc::Rc,
    sync::{atomic::Ordering::Relaxed, mpsc, Arc},
    time::{Duration, Instant},
};
use view::{fraction, percent, rows};

slint::include_modules!();

fn address_path(input: &str) -> Option<PathBuf> {
    let input = input.trim();
    let path = input
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(input);
    if path.trim().is_empty() || path.contains(['"', '\n', '\r', '\0']) {
        return None;
    }
    std::path::absolute(path).ok()
}

fn explorer(ui: &AppWindow, path: &Path) {
    let mut cmd = Command::new("explorer.exe");
    if path.parent().is_some() {
        cmd.arg("/select,");
    }
    if let Err(e) = cmd.arg(path).spawn() {
        ui.set_status(format!("无法打开资源管理器，{e}").into());
    }
}

struct Job {
    #[cfg(windows)]
    watch: Option<scan::watch::Watch>,
    progress: Arc<Progress>,
    rx: mpsc::Receiver<scan::Update>,
    start: Instant,
    painted: Instant,
    painted_root: Option<(usize, u64, u64, u64)>,
    live: Tree,
    previous: Box<State>,
    refresh: bool,
    tree_mode: bool,
    query: slint::SharedString,
    interacted: bool,
}

enum Drain {
    Reset,
    Finished(std::io::Result<()>),
    Pending,
}

impl Job {
    fn drain(&mut self) -> Drain {
        // Bound index work per turn. No metadata reads or blocking receives here.
        let begin = Instant::now();
        let mut dirty = HashSet::new();
        let result = loop {
            match self.rx.try_recv() {
                #[cfg(windows)]
                Ok(scan::Update::Watching(watch)) => self.watch = watch,
                Ok(scan::Update::Append(batch)) => self.live.append(batch, &mut dirty),
                Ok(scan::Update::Reset) => return Drain::Reset,
                Ok(scan::Update::Finished(result)) => break Drain::Finished(result),
                Err(mpsc::TryRecvError::Empty) => break Drain::Pending,
                Err(mpsc::TryRecvError::Disconnected) => {
                    break Drain::Finished(Err(std::io::Error::other("扫描线程意外退出")))
                }
            }
            if begin.elapsed() >= Duration::from_millis(3) {
                break Drain::Pending;
            }
        };
        self.live.order_changed(&mut dirty);
        result
    }
}

struct Search {
    progress: Arc<Progress>,
    rx: mpsc::Receiver<Vec<usize>>,
}

impl Drop for Search {
    fn drop(&mut self) {
        self.progress.cancel.store(true, Relaxed);
    }
}

#[derive(Default)]
struct State {
    tree: Option<SharedTree>,
    #[cfg(windows)]
    watch: Option<scan::watch::Watch>,
    #[cfg(windows)]
    root_check: Option<Instant>,
    listing: Vec<usize>,
    root: usize,
    history: Vec<usize>,
    job: Option<Job>,
    future: Vec<usize>,
    expanded: HashSet<usize>,
    branch: Vec<usize>,
    report: String,
    search_due: Option<Instant>,
    results: Option<Search>,
    pending_outline: Option<mpsc::Receiver<view::Outline>>,
}

enum Active<'a> {
    Preview(&'a Tree),
    Indexed(std::sync::RwLockReadGuard<'a, Tree>),
}

impl std::ops::Deref for Active<'_> {
    type Target = Tree;
    fn deref(&self) -> &Tree {
        match self {
            Self::Preview(tree) => tree,
            Self::Indexed(tree) => tree,
        }
    }
}

impl State {
    fn active(&self) -> Option<Active<'_>> {
        if let Some(job) = &self.job {
            return Some(Active::Preview(&job.live));
        }
        self.tree
            .as_ref()
            .map(|tree| Active::Indexed(tree.read().unwrap()))
    }

    fn start(&mut self, ui: &AppWindow, target: Option<PathBuf>) {
        if self.job.is_some() {
            self.stop(ui, "");
        }
        let refresh = target.is_none();
        let Some(path) = target.or_else(|| self.active().map(|t| t.root.clone())) else {
            return;
        };
        let progress = Arc::new(Progress::default());
        let tx = self.begin_scan(ui, &path, refresh, progress.clone());
        std::thread::spawn(move || {
            let result = scan::run(&path, &progress, |update| tx.send(update).is_ok());
            let _ = tx.send(scan::Update::Finished(result));
        });
    }

    fn begin_scan(
        &mut self,
        ui: &AppWindow,
        path: &Path,
        refresh: bool,
        progress: Arc<Progress>,
    ) -> mpsc::SyncSender<scan::Update> {
        let (tx, rx) = mpsc::sync_channel(16);
        self.results = None;
        let previous = Box::new(std::mem::take(self));
        self.job = Some(Job {
            #[cfg(windows)]
            watch: None,
            progress,
            rx,
            start: Instant::now(),
            painted: Instant::now(),
            painted_root: None,
            live: Tree::empty(path),
            previous,
            refresh,
            tree_mode: ui.get_tree_mode(),
            query: ui.get_query(),
            interacted: false,
        });
        ui.set_blocks(ModelRc::default());
        ui.set_rows(ModelRc::default());
        ui.set_results(ModelRc::default());
        ui.set_query("".into());
        ui.set_tree_mode(false);
        ui.set_show_list(false);
        ui.set_scan_root(path.display().to_string().into());
        ui.set_progress_text("正在读取目录…".into());
        ui.set_busy(true);
        ui.set_ready(false);
        self.report = format!("正在扫描 {}", path.display());
        self.navigate(ui, 0);
        tx
    }

    fn stop(&mut self, ui: &AppWindow, reason: &str) {
        let Some(job) = self.job.take() else {
            return;
        };
        job.progress.cancel.store(true, Relaxed);
        *self = *job.previous;
        std::thread::spawn(move || drop(job.live));
        ui.set_busy(false);
        ui.set_ready(self.tree.is_some());
        ui.set_tree_mode(job.tree_mode);
        if let Some(tree) = &self.tree {
            ui.set_scan_root(tree.read().unwrap().root.display().to_string().into());
            self.navigate(ui, self.root);
            ui.set_query(job.query);
            self.filter(ui);
        } else {
            ui.set_current_path("".into());
            ui.set_show_list(false);
            ui.set_results(ModelRc::default());
            ui.set_blocks(ModelRc::default());
        }
        ui.set_status(reason.into());
    }

    fn finish(&mut self, ui: &AppWindow) {
        let job = self.job.take().unwrap();
        self.report = format!(
            "{}扫描用时 {:.2} 秒    ·    跳过 {} 项    ·    双击进入目录或定位文件",
            if job.progress.mft_records.load(Relaxed) > 0 {
                "NTFS MFT "
            } else {
                ""
            },
            job.start.elapsed().as_secs_f32(),
            job.live.skipped
        );
        let restore = job.refresh && !job.interacted;
        let directory = if restore {
            job.previous.tree.as_ref().map_or(0, |old| {
                job.live
                    .nearest_directory(&old.read().unwrap().path(job.previous.root))
            })
        } else {
            self.root
        };
        let branch = std::mem::take(&mut self.branch);
        let selected = ui.get_selected();
        let group = ui.get_show_list();
        let listing = std::mem::take(&mut self.listing);
        let group_rows = ui.get_results();
        let title = ui.get_table_title();
        #[cfg(windows)]
        {
            self.watch = job.watch;
            self.root_check = Some(Instant::now());
            self.report.push_str(if self.watch.is_some() {
                "    ·    实时更新"
            } else {
                "    ·    请按 F5 手动刷新"
            });
        }
        self.tree = Some(Arc::new(job.live.into()));
        ui.set_ready(true);
        ui.set_busy(false);
        ui.set_tree_mode(restore && job.tree_mode);
        self.navigate(ui, directory);
        if restore && !job.query.is_empty() {
            ui.set_query(job.query);
            self.filter(ui);
        } else if group {
            self.listing = listing;
            ui.set_table_title(title);
            ui.set_show_list(true);
            ui.set_results(group_rows);
        } else if !restore {
            if !branch.is_empty() {
                self.branch = branch;
                self.map(ui);
            }
            if selected >= 0 {
                self.select(ui, selected as usize);
            }
        }
        std::thread::spawn(move || drop(job.previous));
    }

    fn tick(&mut self, ui: &AppWindow) {
        if let Some(job) = &mut self.job {
            match job.drain() {
                Drain::Reset => {
                    let empty = Tree::empty(&job.live.root);
                    let preview = std::mem::replace(&mut job.live, empty);
                    std::thread::spawn(move || drop(preview));
                    job.painted_root = None;
                    job.interacted = false;
                    self.history.clear();
                    self.future.clear();
                    ui.invoke_dismiss();
                    ui.set_progress_text("正在读取目录…".into());
                    self.navigate(ui, 0);
                }
                Drain::Finished(Ok(())) => self.finish(ui),
                Drain::Finished(Err(e)) => {
                    let message = format!("扫描失败，{e}    ·    {}", job.live.root.display());
                    self.stop(ui, &message);
                    ui.set_failed(true);
                }
                Drain::Pending
                    if job.painted.elapsed() >= Duration::from_millis(140)
                        || (job.live.nodes[self.root].bytes > 0
                            && job.painted_root.is_none_or(|(_, bytes, ..)| bytes == 0)) =>
                {
                    job.painted = Instant::now();
                    let records = job.progress.mft_records.load(Relaxed);
                    let count = if records > 0 {
                        format!("已读取 {records} 条 MFT 记录")
                    } else {
                        format!("已扫描 {} 项", job.live.nodes.len() - 1)
                    };
                    ui.set_progress_text(
                        format!(
                            "{count}    ·    {}    ·    {:.1} 秒",
                            size(job.live.nodes[0].bytes),
                            job.start.elapsed().as_secs_f32()
                        )
                        .into(),
                    );
                    let n = &job.live.nodes[self.root];
                    let key = (self.root, n.bytes, n.files, n.folders);
                    if job.painted_root != Some(key) {
                        job.painted_root = Some(key);
                        if !ui.get_show_list() {
                            self.map(ui);
                        }
                        self.preview_panel(ui);
                    }
                }
                Drain::Pending => {}
            }
        }

        #[cfg(windows)]
        self.poll_changes(ui);
        if let Some(rows) = self
            .pending_outline
            .as_ref()
            .and_then(|rx| rx.try_recv().ok())
        {
            self.pending_outline = None;
            if let Some(tree) = &self.tree {
                ui.set_results(view::outline_model(tree.clone(), self.root, rows));
            }
        }

        if self.search_due.is_some_and(|time| time <= Instant::now()) {
            self.search_due = None;
            if let Some(tree) = self.tree.clone() {
                let root = self.root;
                let query = ui.get_query().trim().to_owned();

                let (tx, rx) = mpsc::channel();
                let progress = Arc::new(Progress::default());
                self.results = Some(Search {
                    progress: progress.clone(),
                    rx,
                });
                std::thread::spawn(move || {
                    let ids = tree.read().unwrap().find(root, &query, &progress);
                    if let Some(ids) = ids {
                        let _ = tx.send(ids);
                    }
                });
            }
        }
        if let Some(ids) = self
            .results
            .as_ref()
            .and_then(|search| search.rx.try_recv().ok())
        {
            self.results = None;
            if let Some(tree) = &self.tree {
                ui.set_table_title(format!("搜索结果  ·  {} 项", ids.len()).into());
                self.listing = ids.clone();
                ui.set_results(rows(tree.clone(), self.root, ids, true));
            }
        }
    }

    #[cfg(windows)]
    fn poll_changes(&mut self, ui: &AppWindow) {
        let (Some(watch), Some(mut shared)) = (&self.watch, self.tree.clone()) else {
            return;
        };
        if self
            .root_check
            .is_some_and(|last| last.elapsed() >= Duration::from_millis(500))
        {
            self.root_check = Some(Instant::now());
            let exists = shared.read().unwrap().root.try_exists().unwrap_or(true);
            if !exists {
                self.watch = None;
                self.tree = None;
                self.history.clear();
                self.future.clear();
                self.root = 0;
                self.report = "扫描目录已移动或移除，请重新选择扫描位置".into();
                ui.invoke_dismiss();
                ui.set_rows(ModelRc::default());
                ui.set_results(ModelRc::default());
                ui.set_blocks(ModelRc::default());
                ui.set_current_path("".into());
                ui.set_query("".into());
                ui.set_tree_mode(false);
                ui.set_show_list(false);
                ui.set_ready(false);
                ui.set_can_back(false);
                ui.set_can_forward(false);
                ui.set_can_up(false);
                ui.set_status(self.report.as_str().into());
                return;
            }
        }
        // A search or outline may still be reading the index. Its result must
        // be installed before a newer change can invalidate the returned IDs.
        if self.results.is_some() || self.pending_outline.is_some() {
            return;
        }
        let Ok(mut tree) = shared.try_write() else {
            return;
        };
        let changes = match watch.rx.try_recv() {
            Ok(batch) => batch,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.watch = None;
                drop(tree);
                self.report = "实时更新已停止，请按 F5 重新扫描".into();
                ui.set_status(self.report.as_str().into());
                return;
            }
        };
        if changes.root_missing {
            drop(tree);
            self.watch = None;
            self.report = "扫描目录已移除，请重新选择扫描位置".into();
            ui.invoke_dismiss();
            ui.set_rows(ModelRc::default());
            ui.set_results(ModelRc::default());
            ui.set_blocks(ModelRc::default());
            ui.set_current_path("".into());
            ui.set_query("".into());
            ui.set_tree_mode(false);
            ui.set_show_list(false);
            ui.set_ready(false);
            ui.set_status(self.report.as_str().into());
            self.tree = None;
            self.history.clear();
            self.future.clear();
            self.root = 0;
            ui.set_can_back(false);
            ui.set_can_forward(false);
            ui.set_can_up(false);
            return;
        }
        let missed = changes.missed;
        let mut start = tree.nodes.len();
        let dirty = tree.apply(changes);
        let compact = u64::try_from(tree.nodes.len()).unwrap_or(u64::MAX)
            > (tree.nodes[0].files + tree.nodes[0].folders + 1).saturating_mul(2) + 65_536;
        drop(tree);
        // Restarting here would replay the same gap on every scan of a busy drive.
        const INCOMPLETE: &str = "实时更新中，部分变更未能确认，可按 F5 重新扫描";
        if missed && self.report != INCOMPLETE {
            self.report = INCOMPLETE.into();
            ui.set_status(INCOMPLETE.into());
        }
        if dirty.is_empty() {
            return;
        }
        let tree = shared.read().unwrap();
        self.history.retain(|&id| tree.present(id));
        self.future.retain(|&id| tree.present(id));
        self.expanded.retain(|&id| tree.present(id));
        self.branch.retain(|&id| tree.present(id));
        ui.set_can_back(!self.history.is_empty());
        ui.set_can_forward(!self.future.is_empty());
        if !tree.present(self.root) {
            let mut id = self.root;
            while !tree.present(id) {
                id = tree.nodes[id].parent;
            }
            if self.history.last() == Some(&id) {
                self.history.pop();
            }
            drop(tree);
            self.navigate(ui, id);
            return;
        }
        if !compact && !dirty.contains(&self.root) {
            return;
        }
        let mut selected = ui.get_selected() as usize;
        if compact {
            let (dense, ids) = tree.compacted();
            self.listing.retain(|&id| tree.present(id));
            selected = if tree.present(selected) {
                ids[selected]
            } else {
                ids[self.root]
            };
            drop(tree);
            for list in [
                &mut self.history,
                &mut self.future,
                &mut self.branch,
                &mut self.listing,
            ] {
                for id in list {
                    *id = ids[*id];
                }
            }
            self.expanded = self.expanded.iter().map(|&id| ids[id]).collect();
            self.root = ids[self.root];
            start = ids[start];
            shared = Arc::new(dense.into());
            self.tree = Some(shared.clone());
            ui.invoke_dismiss();
            ui.set_directory(self.root as i32);
            self.select(ui, selected);
        } else {
            drop(tree);
        }
        let tree = shared.read().unwrap();
        self.summary(ui, &tree);
        if tree.present(selected) {
            self.selection_details(ui, selected);
        } else {
            self.select(ui, self.root);
        }
        self.map(ui);
        if !ui.get_query().is_empty() && self.search_due.is_none() {
            let query = ui.get_query().trim().to_lowercase();
            self.listing.retain(|&id| tree.present(id));
            for id in start..tree.nodes.len() {
                if !tree.nodes[id]
                    .name
                    .to_string_lossy()
                    .to_lowercase()
                    .contains(&query)
                {
                    continue;
                }
                let mut ancestor = tree.nodes[id].parent;
                while ancestor != self.root && ancestor != 0 {
                    ancestor = tree.nodes[ancestor].parent;
                }
                if ancestor == self.root {
                    self.listing.push(id);
                }
            }
            tree.sort(&mut self.listing);
            ui.set_table_title(format!("搜索结果  ·  {} 项", self.listing.len()).into());
            ui.set_results(rows(shared.clone(), self.root, self.listing.clone(), true));
        } else if ui.get_query().is_empty() && ui.get_tree_mode() {
            drop(tree);
            self.outline(ui);
        } else if ui.get_query().is_empty() && ui.get_show_list() {
            self.listing.retain(|&id| tree.present(id));
            ui.set_table_title(format!("小项明细  ·  {} 项", self.listing.len()).into());
            ui.set_results(rows(shared.clone(), self.root, self.listing.clone(), true));
        }
    }

    fn map(&self, ui: &AppWindow) {
        if let Some(tree) = self.active() {
            view::map(ui, &tree, self.root, &self.branch);
        } else {
            ui.set_blocks(ModelRc::default());
        }
    }

    fn visit(&mut self, ui: &AppWindow, path: PathBuf) {
        let target = self.active().and_then(|tree| tree.directory(&path));
        if let Some(id) = target {
            if self.root == id {
                self.switch(ui, false);
            } else {
                self.open(ui, id);
            }
            return;
        }
        self.start(ui, Some(path));
    }

    fn expand(&mut self, ui: &AppWindow, id: usize) {
        let Some(tree) = self.active() else { return };
        if id >= tree.nodes.len() || ui.get_show_list() {
            return;
        }
        let branch = focused_branch(&tree, self.root, &self.branch, id, ui.get_levels() as usize);
        drop(tree);
        if self.branch != branch {
            self.branch = branch;
            self.map(ui);
        }
    }

    fn collapse(&mut self, ui: &AppWindow) {
        if !self.branch.is_empty() {
            self.branch.clear();
            self.map(ui);
        }
    }

    fn outline(&mut self, ui: &AppWindow) {
        let Some(shared) = self.tree.clone() else {
            return;
        };
        self.pending_outline = None;
        let root = self.root;
        let sort = view::Sort {
            column: ui.get_sort_column(),
            descending: ui.get_descending(),
        };
        let tree = shared.read().unwrap();
        ui.set_table_title(tree.nodes[root].name.to_string_lossy().as_ref().into());
        if self
            .expanded
            .iter()
            .map(|&id| tree.children(id).len())
            .sum::<usize>()
            < 8192
        {
            let rows = view::outline(&tree, root, &self.expanded, sort);
            drop(tree);
            ui.set_results(view::outline_model(shared, root, rows));
        } else {
            drop(tree);
            let open = self.expanded.clone();
            let (tx, rx) = mpsc::channel();
            self.pending_outline = Some(rx);
            std::thread::spawn(move || {
                let outline = view::outline(&shared.read().unwrap(), root, &open, sort);
                let _ = tx.send(outline);
            });
        }
    }

    fn select(&self, ui: &AppWindow, id: usize) {
        let Some(tree) = self.active() else { return };
        let Some(node) = tree.nodes.get(id) else {
            return;
        };
        ui.set_selected(id as i32);
        ui.set_can_enter(node.children.is_some() && id != self.root);
        ui.set_selection(node.name.to_string_lossy().as_ref().into());
        ui.set_selection_path(tree.path(id).display().to_string().into());
        self.selection_details(ui, id);
        ui.set_failed(false);
        ui.set_status(self.report.as_str().into());
    }

    fn selection_details(&self, ui: &AppWindow, id: usize) {
        let Some(tree) = self.active() else {
            return;
        };
        let Some(node) = tree.nodes.get(id) else {
            return;
        };
        ui.set_selection_size(size(node.bytes).into());
        let kind = if node.children.is_some() {
            format!("{} 个文件", node.files)
        } else {
            "文件".to_string()
        };
        let ratio = percent(fraction(node.bytes, tree.nodes[self.root].bytes));
        ui.set_selection_info(format!("{kind}    ·    占当前目录 {ratio}").into());
    }

    fn preview_panel(&self, ui: &AppWindow) {
        let Some(job) = &self.job else {
            return;
        };
        let tree = &job.live;
        let ids = tree.children(self.root);
        // Keep the preview bounded, and don't replace identical rows on each tick.
        let current = ui.get_rows();
        let top = &ids[..ids.len().min(12)];
        let total = tree.nodes[self.root].bytes;
        if current.row_count() != top.len()
            || top.iter().enumerate().any(|(i, &id)| {
                let bytes = tree.nodes[id].bytes;
                current.row_data(i).is_none_or(|row| {
                    row.id != id as i32
                        || row.size != size(bytes).as_str()
                        || row.share != fraction(bytes, total)
                })
            })
        {
            ui.set_rows(view::snapshot(tree, self.root, top));
        }
        self.selection_details(ui, ui.get_selected() as usize);
    }

    fn navigate(&mut self, ui: &AppWindow, id: usize) {
        self.root = id;
        self.expanded.clear();
        self.expanded.insert(id);
        self.branch.clear();
        ui.set_directory(id as i32);
        ui.set_can_forward(!self.future.is_empty());
        ui.set_can_up(id != 0);
        ui.set_can_back(!self.history.is_empty());
        let Some(tree) = self.active() else {
            return;
        };
        let node = &tree.nodes[id];
        ui.set_current_title(node.name.to_string_lossy().as_ref().into());
        ui.set_current_path(tree.path(id).display().to_string().into());
        self.summary(ui, &tree);
        drop(tree);
        self.select(ui, id);
        self.preview_panel(ui);
        self.switch(ui, ui.get_tree_mode());
        self.map(ui);
    }

    fn summary(&self, ui: &AppWindow, tree: &Tree) {
        let id = self.root;
        let node = &tree.nodes[id];
        ui.set_summary(
            format!(
                "{}    ·    {} 个文件    ·    当前层 {} 项",
                size(node.bytes),
                node.files,
                tree.children(id).len()
            )
            .into(),
        );
        if let Some(shared) = &self.tree {
            ui.set_rows(rows(shared.clone(), id, tree.children(id).to_vec(), false));
        }
    }

    fn open(&mut self, ui: &AppWindow, id: usize) {
        if let Some(job) = &mut self.job {
            job.interacted = true;
        }
        let Some(tree) = self.active() else { return };
        let Some(node) = tree.nodes.get(id) else {
            return;
        };
        if node.name.is_empty() {
            return;
        }
        if node.children.is_none() {
            explorer(ui, &tree.path(id));
        } else if self.root != id {
            drop(tree);
            self.history.push(self.root);
            self.future.clear();
            self.navigate(ui, id);
        }
    }

    fn switch(&mut self, ui: &AppWindow, tree_mode: bool) {
        let resume_preview = self.job.is_some() && ui.get_show_list() && !tree_mode;
        ui.set_query("".into());
        ui.set_tree_mode(tree_mode);
        self.filter(ui);
        if resume_preview {
            self.map(ui);
        }
    }

    fn group(&mut self, ui: &AppWindow, id: usize, offset: usize) {
        let Some(tree) = self.active() else {
            return;
        };
        let Some(children) = tree.nodes.get(id).and_then(|node| node.children.as_deref()) else {
            return;
        };
        let end = children.partition_point(|&child| tree.nodes[child].bytes > 0);
        let Some(ids) = children.get(offset..end).filter(|ids| !ids.is_empty()) else {
            return;
        };
        let count = ids.len();
        let items = if let Some(complete) = &self.tree {
            rows(complete.clone(), id, ids.to_vec(), true)
        } else {
            view::snapshot(&tree, id, ids)
        };
        let listing = ids.to_vec();
        drop(tree);
        if let Some(job) = &mut self.job {
            job.interacted = true;
        }
        if self.root != id {
            self.open(ui, id);
        } else {
            self.switch(ui, false);
        }
        self.select(ui, id);
        self.listing = listing;
        ui.set_show_list(true);
        ui.set_table_title(format!("小项明细  ·  {count} 项").into());
        ui.set_results(items);
    }

    fn filter(&mut self, ui: &AppWindow) {
        self.listing.clear();
        self.results = None;
        self.pending_outline = None;
        self.search_due = None;
        ui.set_hovered("".into());
        ui.set_results(ModelRc::default());
        let searching = !ui.get_query().is_empty();
        ui.set_show_list(ui.get_tree_mode() || searching);
        if ui.get_show_list() {
            self.collapse(ui);
        }
        if !searching && ui.get_tree_mode() {
            self.outline(ui);
        }
        if searching {
            ui.set_table_title("正在整理结果…".into());
            self.search_due = Some(Instant::now() + Duration::from_millis(120));
        }
    }

    fn external(&self, ui: &AppWindow, action: &str, id: usize) {
        let Some(tree) = self.active() else {
            return;
        };
        if tree.nodes.get(id).is_none_or(|n| n.name.is_empty()) {
            return;
        }
        ui.set_failed(false);
        ui.set_hovered("".into());
        let path = tree.path(id);
        if action == "copy" {
            let result =
                arboard::Clipboard::new().and_then(|mut c| c.set_text(path.display().to_string()));
            ui.set_status(
                if result.is_ok() {
                    "已复制完整路径"
                } else {
                    "剪贴板不可用，请重试"
                }
                .into(),
            );
        } else {
            explorer(ui, &path);
        }
    }

    fn command(&mut self, ui: &AppWindow, action: &str) {
        if self.job.is_some() && matches!(action, "tree" | "refresh") {
            return;
        }
        match action {
            "close" => {
                self.stop(ui, "");
                let _ = slint::quit_event_loop();
            }
            "choose" => {
                let dialog = ui
                    .window()
                    .with_winit_window(|w| rfd::FileDialog::new().set_parent(w))
                    .unwrap_or_default();
                if let Some(path) = dialog.set_title("选择要分析的文件夹或磁盘").pick_folder()
                {
                    self.visit(ui, path);
                }
            }
            "scan" if self.job.is_some() => self.stop(ui, "已停止扫描"),
            "refresh" => self.start(ui, None),
            "home" => self.open(ui, 0),
            "forward" => {
                if let Some(id) = self.future.pop() {
                    self.history.push(self.root);
                    self.navigate(ui, id);
                }
            }
            "collapse" => self.collapse(ui),
            "up" if self.root != 0 => {
                let parent = self.active().unwrap().nodes[self.root].parent;
                self.open(ui, parent);
            }
            "back" => {
                if let Some(id) = self.history.pop() {
                    self.future.push(self.root);
                    self.navigate(ui, id);
                }
            }
            "map" | "tree" => self.switch(ui, action == "tree"),
            "less" | "more" => {
                self.branch.clear();
                let delta = if action == "less" { -1 } else { 1 };
                ui.set_levels((ui.get_levels() + delta).clamp(1, 5));
                self.map(ui);
            }
            "copy" | "reveal" => self.external(ui, action, ui.get_selected() as usize),
            _ => {}
        }
    }
}

fn focused_branch(
    tree: &Tree,
    root: usize,
    previous: &[usize],
    id: usize,
    levels: usize,
) -> Vec<usize> {
    // Clicking an open ancestor trims the path at that level. Siblings diverge
    // at their common ancestor, leaving unrelated branches at the base depth.
    let folder = tree.nodes[id].children.is_some();
    if folder {
        if let Some(index) = previous.iter().position(|&node| node == id) {
            return if index >= levels {
                previous[..index].to_vec()
            } else {
                vec![]
            };
        }
    }
    let mut path = vec![];
    let mut current = id;
    while current != root && current != 0 {
        if tree.nodes[current].children.is_some() {
            path.push(current);
        }
        current = tree.nodes[current].parent;
    }
    path.reverse();
    if !folder && path.len() < levels {
        path.clear();
    }
    path
}

fn install_hit_test(ui: &AppWindow) {
    let canvas = ui.as_weak();
    ui.on_hit_test(move |x, y| {
        let Some(ui) = canvas.upgrade() else {
            return -1;
        };
        let blocks = ui.get_blocks();
        (0..blocks.row_count())
            .rev()
            .find(|&i| {
                blocks.row_data(i).is_some_and(|b| {
                    x >= b.left && y >= b.top && x < b.left + b.w && y < b.top + b.h
                })
            })
            .map_or(-1, |i| i as i32)
    });
}

fn permission_status(err: &std::io::Error) -> slint::SharedString {
    if err.raw_os_error() == Some(1223) {
        "已取消授权，继续以普通权限运行".into()
    } else {
        format!("无法以管理员身份启动，继续以普通权限运行（{err}）").into()
    }
}

fn install_permissions(
    ui: &AppWindow,
    pref: permissions::Preference,
    elevated: bool,
    preference: Option<PathBuf>,
    relaunch: impl Fn(Option<&Path>) -> std::io::Result<()> + 'static,
) {
    use permissions::Preference;
    ui.set_permissions_enabled(cfg!(windows));
    ui.set_elevated(elevated);
    ui.set_always_admin(pref == Preference::Always);
    ui.set_suggest_admin(pref == Preference::Ask);
    let weak = ui.as_weak();
    ui.on_permission_action(move |action| {
        let Some(ui) = weak.upgrade() else { return };
        let path = preference.as_deref();
        let restart = matches!(action.as_str(), "restart" | "enable-restart");
        if restart && (ui.get_busy() || elevated) {
            return;
        }
        let previous = Preference::load(path);
        let next = match action.as_str() {
            "dismiss" | "disable" => Preference::Dismissed,
            "enable" | "enable-restart" => Preference::Always,
            "restart" => previous,
            _ => return,
        };
        if next != previous && next.save(path).is_err() {
            ui.set_status("无法保存启动偏好，请检查本地应用数据目录的写入权限".into());
            return;
        }
        if restart {
            let target = ui
                .get_ready()
                .then(|| PathBuf::from(ui.get_scan_root().as_str()));
            match relaunch(target.as_deref()) {
                Ok(()) => {
                    let _ = slint::quit_event_loop();
                }
                Err(err) => {
                    if next != previous && previous.save(path).is_err() {
                        ui.set_always_admin(true);
                        ui.set_suggest_admin(false);
                        ui.set_status("重启未完成，无法还原启动偏好。请点击盾牌检查设置".into());
                    } else {
                        ui.set_status(permission_status(&err));
                    }
                }
            }
            return;
        }
        ui.set_always_admin(next == Preference::Always);
        ui.set_suggest_admin(false);
        if action == "dismiss" {
            ui.invoke_show_permission_guide();
        }
    });
}

fn main() -> Result<(), slint::PlatformError> {
    let elevated = permissions::elevated();
    let preference = permissions::preference_path();
    let pref = permissions::Preference::load(preference.as_deref());
    let startup = permissions::Startup::new(std::env::args_os().skip(1), elevated, pref);
    let mut initial_status = "选择磁盘或文件夹开始扫描".into();
    if startup.request {
        match permissions::restart(startup.target.as_deref()) {
            Ok(()) => return Ok(()),
            Err(err) => initial_status = permission_status(&err),
        }
    }
    let ui = AppWindow::new()?;
    install_permissions(&ui, pref, elevated, preference, permissions::restart);
    ui.set_version(env!("CARGO_PKG_VERSION").into());
    let preference = theme::preference_path();
    if let Some(dark) = preference.as_deref().and_then(theme::load) {
        ui.set_dark(dark);
    }
    let weak = ui.as_weak();
    ui.on_save_theme(move |dark| {
        if !preference
            .as_deref()
            .is_some_and(|path| theme::save(path, dark).is_ok())
        {
            if let Some(ui) = weak.upgrade() {
                ui.set_status("已切换外观，但无法保存到本机".into());
            }
        }
    });
    let weak = ui.as_weak();
    Timer::single_shot(Duration::from_millis(60), move || {
        if let Some(ui) = weak.upgrade() {
            ui.window().with_winit_window(|window| {
                #[cfg(windows)]
                {
                    use slint::winit_030::winit::platform::windows::{
                        CornerPreference, WindowExtWindows,
                    };
                    window.set_corner_preference(CornerPreference::Round);
                }
                if let Some(screen) = window.current_monitor() {
                    let origin = screen.position();
                    let area = screen.size();
                    let size = window.outer_size();
                    let height = size.height.min(area.height.saturating_sub(88));
                    let width = size.width.min(area.width.saturating_sub(32));
                    if height < size.height || width < size.width {
                        let _ = window.request_inner_size(
                            slint::winit_030::winit::dpi::PhysicalSize::new(width, height),
                        );
                    }
                    window.set_outer_position(PhysicalPosition::new(
                        origin.x + (area.width.saturating_sub(width) / 2) as i32,
                        origin.y + (area.height.saturating_sub(height + 48) / 2) as i32,
                    ));
                }
            });
        }
    });
    let state = Rc::new(RefCell::new(State::default()));
    install_hit_test(&ui);
    drives::load(&ui);
    ui.set_status(initial_status);
    if let Some(path) = startup.target {
        state.borrow_mut().start(&ui, Some(path));
    }
    let with_state = {
        let weak = ui.as_weak();
        move |f: &dyn Fn(&mut State, &AppWindow)| {
            if let (Some(ui), Ok(mut state)) = (weak.upgrade(), state.try_borrow_mut()) {
                f(&mut state, &ui);
            }
        }
    };
    let run = with_state.clone();
    ui.on_dispatch(move |s| run(&|state, ui| state.command(ui, &s)));
    let run = with_state.clone();
    ui.on_scan_path(move |path| {
        run(&|state, ui| {
            if let Some(path) = address_path(&path) {
                state.visit(ui, path);
            } else {
                ui.set_hovered("".into());
                ui.set_failed(true);
                ui.set_status("请输入一个有效的目录路径".into());
            }
        })
    });
    let run = with_state.clone();
    ui.on_pick(move |id| {
        run(&|state, ui| {
            if let Some(job) = &mut state.job {
                job.interacted = true;
            }
            state.select(ui, id as usize)
        })
    });
    let run = with_state.clone();
    ui.on_sort(move |column| {
        run(&|state, ui| {
            let descending = if ui.get_sort_column() == column {
                !ui.get_descending()
            } else {
                !matches!(column, 0 | 7)
            };
            ui.set_sort_column(column);
            ui.set_descending(descending);
            state.outline(ui);
        })
    });
    let run = with_state.clone();
    ui.on_toggle(move |id| {
        run(&|state, ui| {
            let id = id as usize;
            if !state.expanded.remove(&id) {
                state.expanded.insert(id);
            }
            state.outline(ui);
        })
    });
    let run = with_state.clone();
    ui.on_external(move |action, id| run(&|state, ui| state.external(ui, &action, id as usize)));
    let run = with_state.clone();
    ui.on_expand(move |id| run(&|state, ui| state.expand(ui, id as usize)));
    let run = with_state.clone();
    ui.on_open(move |id| run(&|state, ui| state.open(ui, id as usize)));
    let run = with_state.clone();
    ui.on_group(move |id, start| run(&|state, ui| state.group(ui, id as usize, start as usize)));
    let run = with_state.clone();
    ui.on_search(move |_| run(&|state, ui| state.filter(ui)));
    let run = with_state.clone();
    ui.on_resize_map(move || run(&|state, ui| state.map(ui)));
    let run = with_state.clone();
    ui.on_hover(move |id| {
        run(&|state, ui| {
            let msg = state
                .active()
                .and_then(|t| {
                    t.nodes.get(id as usize).map(|n| {
                        format!(
                            "{}    ·    {}",
                            size(n.bytes),
                            t.path(id as usize).display()
                        )
                    })
                })
                .unwrap_or_default();
            ui.set_hovered(msg.into());
        })
    });
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(20), move || {
        with_state(&|state, ui| state.tick(ui))
    });
    ui.run()
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn test_window() -> (AppWindow, Rc<std::cell::Cell<Duration>>) {
        use slint::platform::{
            self,
            software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
            Platform, WindowAdapter,
        };
        use std::cell::Cell;

        struct TestPlatform(Rc<Cell<Duration>>);
        impl Platform for TestPlatform {
            fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
                Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
            }
            fn duration_since_start(&self) -> Duration {
                self.0.get()
            }
        }
        let clock = Rc::new(Cell::new(Duration::ZERO));
        platform::set_platform(Box::new(TestPlatform(clock.clone()))).unwrap();
        let ui = AppWindow::new().unwrap();
        ui.window().set_size(slint::PhysicalSize::new(1190, 730));
        install_hit_test(&ui);
        (ui, clock)
    }

    #[test]
    #[ignore = "set DISKFOLD_BENCH_ROOT to an existing directory"]
    fn benchmark_scan() {
        let root = PathBuf::from(std::env::var_os("DISKFOLD_BENCH_ROOT").unwrap());
        let (ui, _) = test_window();
        ui.show().unwrap();
        let runs = std::env::var("DISKFOLD_BENCH_RUNS").map_or(1, |s| s.parse::<usize>().unwrap());
        for _ in 0..runs {
            benchmark_once(&ui, root.clone());
        }
    }

    fn benchmark_once(ui: &AppWindow, root: PathBuf) {
        let mut state = State::default();
        let start = Instant::now();
        state.start(ui, Some(root));
        let mut first = None;
        let mut previews = 0;
        let mut revision = ui.get_revision();
        let mut peak = Duration::ZERO;
        while state.job.is_some() {
            std::thread::sleep(Duration::from_millis(20));
            let tick = Instant::now();
            state.tick(ui);
            peak = peak.max(tick.elapsed());
            if state.job.is_some()
                && ui.get_revision() != revision
                && ui.get_blocks().row_count() > 0
            {
                first.get_or_insert_with(|| start.elapsed());
                previews += 1;
            }
            revision = ui.get_revision();
        }
        println!("first preview={first:?} previews={previews} max tick={peak:?}");
        println!("{}", state.report);
        let shared = state.tree.unwrap();
        let tree = shared.read().unwrap();
        let n = &tree.nodes[0];
        println!(
            "{:?} files={} folders={} bytes={} skipped={}",
            start.elapsed(),
            n.files,
            n.folders,
            n.bytes,
            tree.skipped
        );
    }

    #[test]
    fn live_mft_navigation_survives_completion_and_resets_on_fallback() {
        let (ui, _) = test_window();
        ui.show().unwrap();
        let root = Path::new("C:\\");
        let mut state = State::default();
        let progress = Arc::new(Progress::default());
        progress.mft_records.store(4096, Relaxed);
        let tx = state.begin_scan(&ui, root, false, progress);
        let tree = &mut state.job.as_mut().unwrap().live;
        tree.nodes[0].bytes = 64;
        tree.nodes[0].files = 1;
        tree.nodes[0].folders = 1;
        tree.nodes[0].children = Some(vec![1]);
        tree.nodes.push(scan::Node {
            details: Default::default(),
            name: "dir".into(),
            parent: 0,
            bytes: 64,
            files: 1,
            folders: 0,
            children: Some(vec![2]),
        });
        tree.nodes.push(scan::Node {
            details: Default::default(),
            name: "file".into(),
            parent: 1,
            bytes: 64,
            files: 1,
            folders: 0,
            children: None,
        });
        state.tick(&ui);
        assert!(ui.get_progress_text().contains("MFT"));
        assert!(ui.get_blocks().row_count() > 0);
        assert_eq!(ui.get_rows().row_count(), 1);
        state.open(&ui, 1);
        state.select(&ui, 2);
        tx.send(scan::Update::Finished(Ok(()))).unwrap();
        state.tick(&ui);
        assert_eq!((state.root, ui.get_selected()), (1, 2));
        let previous = state.tree.clone().unwrap();
        let progress = Arc::new(Progress::default());
        let tx = state.begin_scan(&ui, root, true, progress.clone());
        let tree = &mut state.job.as_mut().unwrap().live;
        tree.nodes[0].children = Some(vec![1]);
        tree.nodes.push(scan::Node {
            details: Default::default(),
            name: "other".into(),
            parent: 0,
            bytes: 0,
            files: 0,
            folders: 0,
            children: Some(vec![]),
        });
        state.open(&ui, 1);
        tx.send(scan::Update::Reset).unwrap();
        state.tick(&ui);
        assert_eq!((state.root, ui.get_selected()), (0, 0));
        assert!(!ui.get_can_back() && !ui.get_can_up());
        assert_eq!(state.active().unwrap().nodes.len(), 1);
        assert_eq!(ui.get_blocks().row_count(), 0);
        assert_eq!(ui.get_rows().row_count(), 0);
        state.stop(&ui, "停止");
        assert!(progress.cancel.load(Relaxed));
        assert_eq!(state.root, 1);
        assert!(Arc::ptr_eq(&previous, state.tree.as_ref().unwrap()));
    }

    #[test]
    #[cfg(windows)]
    fn live_changes_follow_real_writes_moves_and_deletions() {
        use std::fs;
        let (ui, _) = test_window();
        ui.show().unwrap();
        let sandbox = std::env::temp_dir().join(format!("diskfold-watch-{}", std::process::id()));
        fs::create_dir(&sandbox).unwrap();
        let root = sandbox.join("root");
        let dir = root.join("资料");
        let nested = dir.join("nested");
        fs::create_dir_all(&nested).unwrap();
        let file = nested.join("file.txt");
        fs::write(&file, [1; 100]).unwrap();
        fs::write(root.join("keep"), [1; 50]).unwrap();
        let mut state = State::default();
        state.start(&ui, Some(root.clone()));
        let wait = |state: &mut State, done: &dyn Fn(&State) -> bool| {
            let start = Instant::now();
            loop {
                state.tick(&ui);
                if done(state) {
                    return start.elapsed();
                }
                assert!(
                    start.elapsed() < Duration::from_secs(6),
                    "timeout: {} / {}",
                    ui.get_status(),
                    ui.get_summary()
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let size_is = |bytes| move |state: &State| state.active().unwrap().nodes[0].bytes == bytes;
        wait(&mut state, &|s| s.job.is_none());
        assert!(state.watch.is_some(), "{}", ui.get_status());
        let shared = state.tree.clone().unwrap();
        let folder = shared.read().unwrap().directory(&dir).unwrap();
        assert_eq!(ui.get_rows().row_data(0).unwrap().name, "资料");
        state.select(&ui, folder);
        fs::write(&file, [1; 10]).unwrap();
        wait(&mut state, &size_is(60));
        assert_eq!(ui.get_selection_size(), "10 B");
        assert_eq!(ui.get_rows().row_data(0).unwrap().name, "keep");
        ui.set_query("txt".into());
        state.filter(&ui);
        wait(&mut state, &|_| ui.get_results().row_count() == 1);
        fs::rename(&file, nested.join("renamed.txt")).unwrap();
        wait(&mut state, &|_| {
            ui.get_results()
                .row_data(0)
                .is_some_and(|row| row.name == "renamed.txt")
        });
        fs::write(nested.join("two.txt"), [1; 25]).unwrap();
        wait(&mut state, &|_| ui.get_results().row_count() == 2);
        state.switch(&ui, true);
        state.expanded.insert(folder);
        state.outline(&ui);
        fs::remove_file(nested.join("two.txt")).unwrap();
        wait(&mut state, &size_is(60));
        assert!(state.expanded.contains(&folder));
        assert_eq!(ui.get_results().row_data(0).unwrap().size, "60 B");
        state.switch(&ui, false);
        state.open(&ui, folder);
        let child = shared.read().unwrap().directory(&nested).unwrap();
        state.open(&ui, child);
        fs::remove_dir_all(&dir).unwrap();
        let elapsed = wait(&mut state, &size_is(50));
        println!("delete to map update: {elapsed:?}");
        assert_eq!((state.root, ui.get_selected()), (0, 0));
        assert_eq!(ui.get_blocks().row_count(), 1);
        assert_eq!(ui.get_blocks().row_data(0).unwrap().name, "keep");
        assert!(!ui.get_can_back());
        let outside = sandbox.join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("moved"), [2; 150]).unwrap();
        fs::rename(&outside, &dir).unwrap();
        wait(&mut state, &size_is(200));
        assert_eq!(ui.get_rows().row_data(0).unwrap().name, "资料");
        assert!(Arc::ptr_eq(&shared, state.tree.as_ref().unwrap()));
        let tree = shared.read().unwrap();
        assert_eq!((tree.nodes[0].files, tree.nodes[0].folders), (2, 1));
        assert!(!tree.present(folder) && !tree.present(child));
        drop(tree);
        let moved_root = sandbox.join("renamed-root");
        fs::rename(&root, &moved_root).unwrap();
        wait(&mut state, &|s| s.tree.is_none());
        assert!(!ui.get_ready());
        assert_eq!(ui.get_blocks().row_count(), 0);
        drop(state);
        fs::remove_dir_all(&moved_root).unwrap();
        fs::remove_dir_all(sandbox).unwrap();
    }

    #[test]
    fn dismissing_permissions_points_to_the_reversible_titlebar_setting() {
        use slint::platform::{self, PointerEventButton, WindowEvent};
        let (ui, clock) = test_window();
        use permissions::Preference;
        let dir = std::env::temp_dir().join(format!("diskfold-ui-{}", std::process::id()));
        let file = dir.join("permissions");
        let saved = || Preference::load(Some(&file));
        install_permissions(&ui, Preference::Ask, false, Some(file.clone()), |_| {
            Err(std::io::Error::from_raw_os_error(1223))
        });
        ui.set_permissions_enabled(true);
        ui.set_drives(Rc::new(slint::VecModel::from(vec![Drive::default(); 2])).into());
        ui.show().unwrap();
        let advance = |ms| {
            clock.set(clock.get() + Duration::from_millis(ms));
            platform::update_timers_and_animations();
        };
        let click = |x, y| {
            let position = slint::LogicalPosition::new(x, y);
            let button = PointerEventButton::Left;
            ui.window()
                .dispatch_event(WindowEvent::PointerMoved { position });
            ui.window()
                .dispatch_event(WindowEvent::PointerPressed { position, button });
            ui.window()
                .dispatch_event(WindowEvent::PointerReleased { position, button });
            advance(1);
        };
        advance(1);
        advance(400);
        click(690., 200.);
        assert_eq!(saved(), Preference::Ask);
        assert!(ui.get_status().starts_with("已取消授权"));
        assert!(ui.get_suggest_admin());
        click(816., 200.);
        assert_eq!(saved(), Preference::Dismissed);
        assert!(ui.get_guiding() && !ui.get_suggest_admin());
        advance(480);
        assert!(ui.get_guiding());
        advance(3000);
        assert!(!ui.get_guiding());
        ui.set_dark(false);
        click(984., 22.);
        assert!(ui.get_dark());
        click(948., 22.);
        assert!(ui.get_permission_menu());
        click(1080., 144.);
        assert!(ui.get_always_admin());
        assert_eq!(saved(), Preference::Always);
        click(1080., 144.);
        assert!(!ui.get_always_admin());
        assert_eq!(saved(), Preference::Dismissed);
        click(150., 350.);
        assert!(!ui.get_permission_menu());
        std::fs::remove_file(&file).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn map_tracks_unpressed_motion_and_opens_groups_on_first_click() {
        use slint::platform::{self, WindowEvent};
        use std::cell::Cell;
        let (ui, clock) = test_window();
        ui.set_busy(true);
        let block = |left, path: &str| Block {
            left,
            w: 200.,
            h: 200.,
            path: path.into(),
            ..Block::default()
        };
        ui.set_blocks(
            Rc::new(slint::VecModel::from(vec![
                block(0., "first"),
                block(210., "second"),
            ]))
            .into(),
        );
        ui.show().unwrap();
        let advance = |ms| {
            clock.set(clock.get() + Duration::from_millis(ms));
            platform::update_timers_and_animations();
        };
        let move_to = |x, y| {
            ui.window().dispatch_event(WindowEvent::PointerMoved {
                position: slint::LogicalPosition::new(x, y),
            });
            advance(1);
        };
        advance(1);
        move_to(100., 250.);
        advance(200);
        assert!(!ui.get_tooltip());
        advance(100);
        assert!(ui.get_tooltip() && ui.get_hovered().ends_with("first"));
        // No press, drag or scan redraw between these moves.
        move_to(300., 250.);
        assert!(ui.get_tooltip() && ui.get_hovered().ends_with("second"));
        ui.get_blocks().set_row_data(1, block(210., "updated"));
        ui.set_revision(1);
        advance(1);
        assert!(ui.get_tooltip() && ui.get_hovered().ends_with("updated"));
        ui.set_ready(true);
        ui.set_busy(false);
        advance(1);
        move_to(219., 250.); // gutter between blocks
        assert!(!ui.get_tooltip());
        move_to(100., 250.);
        assert!(ui.get_tooltip() && ui.get_hovered().ends_with("first"));
        move_to(100., 135.); // outside the map
        assert!(!ui.get_tooltip());
        move_to(300., 250.);
        assert!(!ui.get_tooltip());
        advance(300);
        assert!(ui.get_tooltip() && ui.get_hovered().ends_with("updated"));

        let opened = Rc::new(Cell::new(None));
        let log = opened.clone();
        ui.on_group(move |id, offset| log.set(Some((id, offset))));
        ui.get_blocks().set_row_data(
            1,
            Block {
                id: 7,
                grouped: 5,
                offset: 2,
                ..block(210., "group")
            },
        );
        ui.set_revision(2);
        advance(1);
        let position = slint::LogicalPosition::new(300., 250.);
        let button = platform::PointerEventButton::Left;
        ui.window()
            .dispatch_event(WindowEvent::PointerPressed { position, button });
        assert_eq!(opened.get(), None);
        ui.window()
            .dispatch_event(WindowEvent::PointerReleased { position, button });
        assert_eq!(opened.get(), Some((7, 2)));
    }

    #[test]
    fn pasted_directory_accepts_explorer_quotes_and_rejects_multiple_paths() {
        assert_eq!(
            address_path("  \"照片 2026\"  ").unwrap(),
            std::path::absolute("照片 2026").unwrap()
        );
        for input in [" ", "\"\"", "\"dir", "\"dir1\" \"dir2\"", "a\nb"] {
            assert!(address_path(input).is_none());
        }
    }

    #[test]
    fn expansion_tracks_the_focused_branch_and_preserves_ancestors() {
        let root = std::env::temp_dir().join(format!("focus-test-{}", std::process::id()));
        let nested = root.join("a/b/c/d/e/f");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(root.join("other")).unwrap();
        std::fs::write(nested.join("file"), [1]).unwrap();
        let tree = scan::scan(&root, &Progress::default()).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        let last = tree.directory(&nested).unwrap();
        let deep = focused_branch(&tree, 0, &[], last, 3);
        assert_eq!(deep.len(), 6);
        let widened = focused_branch(&tree, 0, &[], deep[0], 3);
        assert_eq!(treemap::layout(&tree, 0, 900., 560., 3, &widened).len(), 4);
        assert!(focused_branch(&tree, 0, &widened, deep[0], 3).is_empty());
        let trimmed = focused_branch(&tree, 0, &deep, deep[3], 3);
        let tiles = treemap::layout(&tree, 0, 900., 560., 3, &trimmed);
        assert_eq!(tiles.len(), 4);
        assert_eq!(tiles.last().unwrap().id, deep[3]);
        let other = tree.directory(&root.join("other")).unwrap();
        assert_eq!(focused_branch(&tree, 0, &deep, other, 3), [other]);
        assert!(focused_branch(&tree, 0, &deep, 0, 3).is_empty());
    }

    #[test]
    fn small_files_are_distinguishable_from_empty_files() {
        assert_eq!(percent(fraction(0, 0)), "0.0%");
        assert_eq!(percent(fraction(1, 4000)), "<0.1%");
        assert_eq!(percent(fraction(1, 1000)), "0.1%");
    }
}
