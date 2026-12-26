//! Connect the reconciled tree to GPUI and Zed's shared native watcher.
use collections::HashMap;
use fs::{PathEvent, PathEventKind, Watcher};
use gpui::{BackgroundExecutor, Task};
use parking_lot::Mutex;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tree_fucker::{
    Anchor, BoxFuture, BoxTaskHandle, CancellationToken, Ceilings, Enrichment, EnrichmentBatch,
    EntryInfo, FileSystem, FsCapabilities, FsError, HintKind, ListingAt, ListingSession,
    ProbeResult, RelativePath, Runtime, TaskHandle, WatchId, WatcherEvent, WatcherKind,
    WatcherSink, std_fs::StdFileSystem,
};
use util::ResultExt as _;

pub(super) struct TreeRuntime(pub BackgroundExecutor);

struct Worker(Mutex<Option<Task<()>>>);

impl TaskHandle for Worker {
    fn cancel(&self) {
        self.0.lock().take();
    }

    fn detach(self: Box<Self>) {
        if let Some(task) = self.0.lock().take() {
            task.detach();
        }
    }
}

impl Runtime for TreeRuntime {
    fn now(&self) -> Instant {
        self.0.now()
    }

    fn spawn(&self, future: BoxFuture<'static, ()>) {
        self.0.spawn(future).detach();
    }

    fn spawn_blocking(&self, work: Box<dyn FnOnce() + Send>) -> BoxTaskHandle {
        let task = self.0.spawn(async move { work() });
        Box::new(Worker(Mutex::new(Some(task))))
    }

    fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()> {
        Box::pin(self.0.timer(duration))
    }
}

#[derive(Default)]
struct Registrations {
    next_id: u64,
    paths: HashMap<WatchId, PathBuf>,
    sink: Option<Arc<dyn WatcherSink>>,
}

pub(super) struct WatchedFileSystem {
    disk: StdFileSystem,
    watcher: Arc<dyn Watcher>,
    registrations: Mutex<Registrations>,
}

impl WatchedFileSystem {
    pub fn new(watcher: Arc<dyn Watcher>) -> Self {
        Self {
            disk: StdFileSystem::new(),
            watcher,
            registrations: Mutex::default(),
        }
    }

    // One Zed stream covers all registrations on this tree. Deliver each batch once.
    pub fn hint(&self, root: &Path, events: Vec<PathEvent>) {
        let Some(sink) = self.registrations.lock().sink.clone() else {
            return;
        };
        // An edit to a known file only needs a metadata read. Structural
        // changes and unclassified events require listing its parent.
        let root = util::paths::SanitizedPath::new(root).as_path();
        let mut modified = Vec::new();
        let mut other = Vec::new();
        for event in events {
            let Some(path) = event
                .path
                .strip_prefix(root)
                .ok()
                .and_then(|path| RelativePath::parse(path).ok())
            else {
                continue;
            };
            // Zed also sends a rescan when a watched directory disappears.
            // Invalidate coverage and still request a prompt read of its parent.
            if event.kind == Some(PathEventKind::Rescan) {
                sink.deliver(WatcherEvent::Rescan { path: path.clone() });
            }
            if path.depth() == 2 && event.kind == Some(PathEventKind::Changed) {
                modified.push(path);
            } else if path.depth() <= 2 {
                other.push(path);
            }
        }
        for (paths, kind) in [(modified, HintKind::Modify), (other, HintKind::Unknown)] {
            if !paths.is_empty() {
                sink.deliver(WatcherEvent::Hint { paths, kind });
            }
        }
    }
}

impl FileSystem for WatchedFileSystem {
    fn capabilities(&self) -> FsCapabilities {
        FsCapabilities {
            watcher: if cfg!(any(target_os = "macos", windows)) {
                WatcherKind::Recursive
            } else {
                WatcherKind::NonRecursive
            },
            ..self.disk.capabilities()
        }
    }

    fn watch(
        &self,
        root: &Path,
        path: &RelativePath,
        _: bool,
        sink: Arc<dyn WatcherSink>,
    ) -> Result<WatchId, FsError> {
        let path = path.under(root);
        self.watcher
            .add(&path)
            .map_err(|error| FsError::Transient(error.to_string()))?;
        let mut registrations = self.registrations.lock();
        registrations.next_id += 1;
        let id = WatchId::new(registrations.next_id);
        registrations.paths.insert(id, path);
        registrations.sink = Some(sink);
        Ok(id)
    }

    fn unwatch(&self, id: WatchId) {
        let mut registrations = self.registrations.lock();
        let path = registrations.paths.remove(&id);
        if registrations.paths.is_empty() {
            registrations.sink = None;
        }
        if let Some(path) = path
            && !registrations.paths.values().any(|other| *other == path)
        {
            self.watcher.remove(&path).log_err();
        }
    }

    fn canonicalize(&self, root: &Path) -> Result<PathBuf, FsError> {
        self.disk.canonicalize(root)
    }

    fn resolve_domain(
        &self,
        root: &Path,
        path: &RelativePath,
        parent: Option<&ProbeResult>,
    ) -> Result<ProbeResult, FsError> {
        self.disk.resolve_domain(root, path, parent)
    }

    fn resolve_domain_beneath(
        &self,
        root: &Path,
        path: &RelativePath,
        beneath: Option<&Anchor>,
        parent: Option<&ProbeResult>,
    ) -> Result<ProbeResult, FsError> {
        self.disk
            .resolve_domain_beneath(root, path, beneath, parent)
    }

    fn metadata(&self, root: &Path, path: &RelativePath) -> Result<EntryInfo, FsError> {
        self.disk.metadata(root, path)
    }

    fn open_listing(
        &self,
        root: &Path,
        path: &RelativePath,
        ceilings: Ceilings,
        cancel: CancellationToken,
    ) -> Box<dyn ListingSession> {
        self.disk.open_listing(root, path, ceilings, cancel)
    }

    fn open_listing_at(
        &self,
        root: &Path,
        path: &RelativePath,
        at: ListingAt<'_>,
        ceilings: Ceilings,
        cancel: CancellationToken,
    ) -> Box<dyn ListingSession> {
        self.disk.open_listing_at(root, path, at, ceilings, cancel)
    }

    fn enrich(
        &self,
        root: &Path,
        path: &RelativePath,
        batch: &EnrichmentBatch,
    ) -> Result<Enrichment, FsError> {
        self.disk.enrich(root, path, batch)
    }
}
