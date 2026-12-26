pub mod fs_watcher;
mod git_clone_progress;

use parking_lot::Mutex;
use slotmap::{KeyData, SlotMap};
use std::ffi::OsString;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::time::Instant;
use util::maybe;

use anyhow::{Context as _, Result};
use futures::stream::iter;
use gpui::App;
use gpui::BackgroundExecutor;
use gpui::Global;
use gpui::ReadGlobal as _;
use gpui::SharedString;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::ffi::CString;
use util::command::{Stdio, new_command};

#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::os::unix::ffi::OsStrExt;

#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};

#[cfg(any(target_os = "macos", target_os = "freebsd"))]
use std::mem::MaybeUninit;

use async_tar::Archive;
use futures::{AsyncRead, FutureExt as _, Stream, StreamExt, future::BoxFuture};
use git::repository::{GitRepository, RealGitRepository, untrusted_git_command};
#[cfg(windows)]
use is_executable::IsExecutable;
use rope::Rope;
use serde::{Deserialize, Serialize};
#[cfg(feature = "test-support")]
use std::path::Component;
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tempfile::TempDir;
use text::LineEnding;

#[cfg(feature = "test-support")]
mod fake_git_repo;
#[cfg(feature = "test-support")]
use collections::{BTreeMap, btree_map};
#[cfg(feature = "test-support")]
pub use fake_git_repo::FakeBlobReadGate;
#[cfg(feature = "test-support")]
use fake_git_repo::{FakeCommitDataEntry, FakeGitRepositoryState};
#[cfg(feature = "test-support")]
use git::{
    repository::{CommitData, InitialGraphCommitData, RepoPath, Worktree, repo_path},
    status::{FileStatus, StatusCode, TrackedStatus, UnmergedStatus},
};
#[cfg(feature = "test-support")]
use util::paths::normalize_path;

#[cfg(feature = "test-support")]
use smol::io::AsyncReadExt;
#[cfg(feature = "test-support")]
use std::ffi::OsStr;

pub trait Watcher: Send + Sync {
    fn add(&self, path: &Path) -> Result<()>;
    fn remove(&self, path: &Path) -> Result<()>;

    /// Whether a watch on a file tracks the inode behind its path, leaving a replacement
    /// renamed over that path unreported. Callers that need the path itself watched add
    /// its parent directory when this holds.
    fn file_watch_follows_inode(&self, path: &Path) -> bool;
}

pub trait ReadSeek: io::Read + io::Seek {}

impl<T: io::Read + io::Seek + ?Sized> ReadSeek for T {}

#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum PathEventKind {
    Removed,
    Created,
    Changed,
    Rescan,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct PathEvent {
    pub path: PathBuf,
    pub kind: Option<PathEventKind>,
}

/// Recovery backups must not be interpreted as user file renames by worktree scanners.
pub const SAVE_BACKUP_PREFIX: &str = ".zed-save-backup-";

impl From<PathEvent> for PathBuf {
    fn from(event: PathEvent) -> Self {
        event.path
    }
}

#[async_trait::async_trait]
pub trait Fs: Send + Sync {
    async fn create_dir(&self, path: &Path) -> Result<()>;
    async fn create_symlink(&self, path: &Path, target: PathBuf) -> Result<()>;
    async fn create_file(&self, path: &Path, options: CreateOptions) -> Result<()>;
    async fn create_file_with(
        &self,
        path: &Path,
        content: Pin<&mut (dyn AsyncRead + Send)>,
    ) -> Result<()>;
    async fn extract_tar_file(
        &self,
        path: &Path,
        content: Archive<Pin<&mut (dyn AsyncRead + Send)>>,
    ) -> Result<()>;
    async fn copy_file(&self, source: &Path, target: &Path, options: CopyOptions) -> Result<()>;
    async fn rename(&self, source: &Path, target: &Path, options: RenameOptions) -> Result<()>;

    /// Removes a directory from the filesystem.
    /// There is no expectation that the directory will be preserved in the
    /// system trash.
    async fn remove_dir(&self, path: &Path, options: RemoveOptions) -> Result<()>;

    /// Moves a file or directory to the system trash.
    /// Returns a [`TrashedEntry`] that can be used to keep track of the
    /// location of the trashed item in the system's trash.
    async fn trash(&self, path: &Path, options: RemoveOptions) -> Result<TrashId>;

    /// Removes a file from the filesystem.
    /// There is no expectation that the file will be preserved in the system
    /// trash.
    async fn remove_file(&self, path: &Path, options: RemoveOptions) -> Result<()>;

    /// Takes an advisory lock on the file at `path`, creating the file if it doesn't
    /// exist, and waits for conflicting locks to be released first.
    ///
    /// The lock is honored by every process that locks the same file, and is released
    /// when the returned [`FileLock`] is dropped or this process exits. Dropping the
    /// returned future stops waiting for the lock.
    ///
    /// The lock is on the file that is at `path` when this is called, even if that file
    /// is removed or replaced while waiting.
    async fn lock_file(&self, path: &Path, kind: FileLockKind) -> Result<FileLock>;

    /// Like [`Fs::lock_file`], but returns `None` instead of waiting when a conflicting
    /// lock is held.
    async fn try_lock_file(&self, path: &Path, kind: FileLockKind) -> Result<Option<FileLock>>;

    async fn open_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>>;
    async fn open_sync(&self, path: &Path) -> Result<Box<dyn ReadSeek + Send + Sync>>;
    async fn load(&self, path: &Path) -> Result<String> {
        Ok(String::from_utf8(self.load_bytes(path).await?)?)
    }
    async fn load_bytes(&self, path: &Path) -> Result<Vec<u8>>;
    async fn atomic_write(&self, path: PathBuf, text: String) -> Result<()>;
    async fn save(&self, path: &Path, text: &Rope, line_ending: LineEnding) -> Result<()>;
    async fn save_bytes(&self, path: &Path, content: &[u8]) -> Result<()>;
    async fn save_checked(
        &self,
        path: &Path,
        content: SaveContent<'_>,
        expected: Option<SaveExpectation>,
    ) -> Result<SaveReceipt>;
    async fn write(&self, path: &Path, content: &[u8]) -> Result<()>;
    async fn canonicalize(&self, path: &Path) -> Result<PathBuf>;
    async fn is_file(&self, path: &Path) -> bool;
    async fn is_dir(&self, path: &Path) -> bool;
    async fn metadata(&self, path: &Path) -> Result<Option<Metadata>>;
    /// Save expectations describe the target, never a dangling symlink itself.
    async fn metadata_for_save(&self, path: &Path) -> Result<Option<Metadata>>;
    /// Whether `path` is a symlink, without following it or needing read access to it.
    /// On Windows, junctions and other name surrogate reparse points (e.g. mount points) count too.
    /// Errors when `path` does not exist.
    async fn is_symlink(&self, path: &Path) -> Result<bool>;
    async fn read_link(&self, path: &Path) -> Result<PathBuf>;
    async fn read_dir(
        &self,
        path: &Path,
    ) -> Result<Pin<Box<dyn Send + Stream<Item = Result<PathBuf>>>>>;

    /// Creates the native file watcher now rather than on the first `watch`, so a
    /// failure to start it (e.g. inotify instance limits) can be reported at startup.
    fn start_native_watcher(&self) -> Result<()> {
        Ok(())
    }

    /// Records raw local watcher notifications until the returned recording is dropped.
    fn record_watcher_diagnostics(&self) -> Option<fs_watcher::WatchRecording> {
        None
    }

    /// Whether `path` exists, without following a final symlink.
    /// Call from a blocking worker when using a real filesystem.
    fn path_exists(&self, path: &Path) -> bool;
    /// Whether the volume holding `path` compares file names case-sensitively.
    fn is_path_case_sensitive(&self, path: &Path) -> bool;
    /// Whether `path` sits on a filesystem where native file watching does not
    /// deliver events (network mounts, some FUSE and WSL mounts), so it must be polled.
    fn requires_poll_watcher(&self, path: &Path) -> bool;
    /// Whether watching can currently miss changes, as non-recursive inotify watches do.
    fn watches_may_miss_events(&self) -> bool;

    async fn watch(
        &self,
        path: &Path,
        latency: Duration,
    ) -> (
        Pin<Box<dyn Send + Stream<Item = Vec<PathEvent>>>>,
        Arc<dyn Watcher>,
    );

    /// Waits for registration before the caller scans the watched path.
    async fn add_watch(&self, watcher: Arc<dyn Watcher>, path: PathBuf) -> Result<()> {
        if self.is_fake() {
            watcher.add(&path)
        } else {
            smol::unblock(move || watcher.add(&path)).await
        }
    }

    /// Watches the parent when atomic replacement would invalidate a file watch.
    async fn add_file_parent_watch(&self, watcher: Arc<dyn Watcher>, path: PathBuf) -> Result<()> {
        let register = move || {
            if watcher.file_watch_follows_inode(&path)
                && let Some(parent) = path.parent()
            {
                watcher.add(parent)?;
            }
            Ok(())
        };
        if self.is_fake() {
            register()
        } else {
            smol::unblock(register).await
        }
    }

    fn open_repo(
        &self,
        abs_dot_git: &Path,
        system_git_binary_path: Option<&Path>,
    ) -> Result<Arc<dyn GitRepository>>;
    async fn git_init(&self, abs_work_directory: &Path, fallback_branch_name: String)
    -> Result<()>;
    async fn git_clone(&self, abs_work_directory: &Path, repo_url: &str) -> Result<()>;
    async fn git_config(&self, abs_work_directory: &Path, args: Vec<String>) -> Result<String>;
    async fn git_command(
        &self,
        git_binary_path: &Path,
        abs_work_directory: &Path,
        args: Vec<String>,
    ) -> Result<String>;
    fn is_fake(&self) -> bool;
    async fn is_case_sensitive(&self) -> bool;
    fn subscribe_to_jobs(&self) -> JobEventReceiver;

    /// Returns the original absolute path of the item identified by `trash_id`.
    fn original_path_for_trash_id(&self, trash_id: TrashId) -> Option<PathBuf>;

    /// Restores the item identified by `trash_id`, moving it from the system's
    /// trash back to its original path.
    async fn restore(&self, trash_id: TrashId) -> std::result::Result<PathBuf, TrashRestoreError>;

    #[cfg(feature = "test-support")]
    fn as_fake(&self) -> Arc<FakeFs> {
        panic!("called as_fake on a real fs");
    }
}

// We use our own type rather than `trash::TrashItem` directly to avoid carrying
// over fields we don't need (e.g. `time_deleted`) and to insulate callers and
// tests from changes to that crate's API surface.
/// Represents a file or directory that has been moved to the system trash,
/// retaining enough information to restore it to its original location.
#[derive(Clone, PartialEq, Debug)]
struct TrashedEntry {
    /// Platform-specific identifier for the file/directory in the trash.
    ///
    /// * Freedesktop – Path to the `.trashinfo` file.
    /// * macOS & Windows – Full path to the file/directory in the system's
    /// trash.
    pub id: OsString,
    /// Name of the file/directory at the time of trashing, including extension.
    pub name: OsString,
    /// Absolute path to the parent directory at the time of trashing.
    pub original_parent: PathBuf,
}

impl From<trash::TrashItem> for TrashedEntry {
    fn from(item: trash::TrashItem) -> Self {
        Self {
            id: item.id,
            name: item.name,
            original_parent: item.original_parent,
        }
    }
}

impl TrashedEntry {
    fn into_trash_item(self) -> trash::TrashItem {
        trash::TrashItem {
            id: self.id,
            name: self.name,
            original_parent: self.original_parent,
            // `TrashedEntry` doesn't preserve `time_deleted` as we don't
            // currently need it for restore, so we default it to 0 here.
            time_deleted: 0,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TrashRestoreError {
    #[error("The specified `path` ({}) was not found in the system's trash.", path.display())]
    NotFound { path: PathBuf },
    #[error("File or directory ({}) already exists at the restore destination.", path.display())]
    Collision { path: PathBuf },
    // This should never occur, the only way to get a TrashId is to undo
    // consumes the Change::Trashed. We worry about remoting duplicate messages
    // we do not want to crash the app then which is why this error is there.
    #[error("The item was already restored")]
    AlreadyRestored,
    #[error("Unknown error ({description})")]
    Unknown { description: String },
}

impl From<trash::Error> for TrashRestoreError {
    fn from(err: trash::Error) -> Self {
        match err {
            trash::Error::RestoreCollision { path, .. } => Self::Collision { path },
            trash::Error::Unknown { description } => Self::Unknown { description },
            other => Self::Unknown {
                description: other.to_string(),
            },
        }
    }
}

struct GlobalFs(Arc<dyn Fs>);

impl Global for GlobalFs {}

impl dyn Fs {
    /// Returns the global [`Fs`].
    pub fn global(cx: &App) -> Arc<Self> {
        GlobalFs::global(cx).0.clone()
    }

    /// Sets the global [`Fs`].
    pub fn set_global(fs: Arc<Self>, cx: &mut App) {
        cx.set_global(GlobalFs(fs));
    }
}

#[derive(Copy, Clone, Default)]
pub struct CreateOptions {
    pub overwrite: bool,
    pub ignore_if_exists: bool,
}

#[derive(Copy, Clone, Default)]
pub struct CopyOptions {
    pub overwrite: bool,
    pub ignore_if_exists: bool,
}

#[derive(Copy, Clone, Default)]
pub struct RenameOptions {
    pub overwrite: bool,
    pub ignore_if_exists: bool,
    /// Whether to create parent directories if they do not exist.
    pub create_parents: bool,
}

#[derive(Copy, Clone, Default)]
pub struct RemoveOptions {
    pub recursive: bool,
    pub ignore_if_not_exists: bool,
}

/// Whether a lock taken with [`Fs::lock_file`] can be held at the same time as others.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum FileLockKind {
    /// Can be held together with other shared locks on the same file.
    Shared,
    /// Can't be held together with any other lock on the same file.
    Exclusive,
}

/// An advisory lock on a file, taken with [`Fs::lock_file`] or [`Fs::try_lock_file`]
/// and released when dropped.
pub struct FileLock {
    _release_on_drop: Box<dyn std::any::Any + Send + Sync>,
}

impl FileLock {
    fn new(release_on_drop: impl std::any::Any + Send + Sync) -> Self {
        Self {
            _release_on_drop: Box::new(release_on_drop),
        }
    }
}

impl std::fmt::Debug for FileLock {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("FileLock").finish_non_exhaustive()
    }
}

#[derive(Copy, Clone, Debug)]
pub struct Metadata {
    pub inode: u64,
    /// Filesystem device ID, or volume serial number on Windows.
    pub device: u64,
    pub mtime: MTime,
    pub is_symlink: bool,
    pub is_dir: bool,
    pub len: u64,
    pub is_fifo: bool,
    pub is_executable: bool,
    pub is_writable: bool,
}

pub enum SaveContent<'a> {
    Text(&'a Rope, LineEnding),
    Bytes(&'a [u8]),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SaveReceipt {
    /// Filesystem device ID, or volume serial number on Windows.
    pub device: u64,
    pub mtime: MTime,
    pub len: u64,
    pub inode: u64,
}

#[derive(Clone, Copy, Debug)]
pub enum SaveExpectation {
    Absent,
    Present {
        mtime: MTime,
        len: Option<u64>,
        inode: Option<u64>,
        device: Option<u64>,
    },
}

impl SaveExpectation {
    fn check(self, found: Option<SaveReceipt>) -> Result<()> {
        let matches = match (self, found) {
            (Self::Absent, None) => true,
            (
                Self::Present {
                    mtime,
                    len,
                    inode,
                    device,
                },
                Some(found),
            ) => {
                mtime == found.mtime
                    && len.is_none_or(|len| len == found.len)
                    && inode.is_none_or(|inode| inode == found.inode)
                    && device.is_none_or(|device| device == found.device)
            }
            _ => false,
        };
        if !matches {
            return Err(SaveConflict {
                found,
                recovery_path: None,
            }
            .into());
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
#[error("file changed before save publication{recovery}", recovery = recovery_path.as_ref().map(|path| format!("; displaced contents retained at {path:?}")).unwrap_or_default())]
pub struct SaveConflict {
    pub found: Option<SaveReceipt>,
    pub recovery_path: Option<PathBuf>,
}

/// Filesystem modification time. The purpose of this newtype is to discourage use of operations
/// that do not make sense for mtimes. In particular, it is not always valid to compare mtimes using
/// `<` or `>`, as there are many things that can cause the mtime of a file to be earlier than it
/// was. See ["mtime comparison considered harmful" - apenwarr](https://apenwarr.ca/log/20181113).
///
/// Do not derive Ord, PartialOrd, or arithmetic operation traits.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(transparent)]
pub struct MTime(SystemTime);

pub type JobId = usize;

#[derive(Clone, Debug)]
pub struct JobInfo {
    pub start: Instant,
    pub message: SharedString,
    pub id: JobId,
}

#[derive(Debug, Clone)]
pub enum JobEvent {
    Started { info: JobInfo },
    Updated { id: JobId, message: SharedString },
    Completed { id: JobId },
}

pub type JobEventSender = futures::channel::mpsc::UnboundedSender<JobEvent>;
pub type JobEventReceiver = futures::channel::mpsc::UnboundedReceiver<JobEvent>;

struct JobTracker {
    id: JobId,
    subscribers: Arc<Mutex<Vec<JobEventSender>>>,
}

impl JobTracker {
    fn new(info: JobInfo, subscribers: Arc<Mutex<Vec<JobEventSender>>>) -> Self {
        let id = info.id;
        {
            let mut subs = subscribers.lock();
            subs.retain(|sender| {
                sender
                    .unbounded_send(JobEvent::Started { info: info.clone() })
                    .is_ok()
            });
        }
        Self { id, subscribers }
    }

    fn update(&self, message: SharedString) {
        let mut subscribers = self.subscribers.lock();
        subscribers.retain(|sender| {
            sender
                .unbounded_send(JobEvent::Updated {
                    id: self.id,
                    message: message.clone(),
                })
                .is_ok()
        });
    }
}

impl Drop for JobTracker {
    fn drop(&mut self) {
        let mut subs = self.subscribers.lock();
        subs.retain(|sender| {
            sender
                .unbounded_send(JobEvent::Completed { id: self.id })
                .is_ok()
        });
    }
}

impl MTime {
    /// Conversion intended for persistence and testing.
    pub fn from_seconds_and_nanos(secs: u64, nanos: u32) -> Self {
        MTime(UNIX_EPOCH + Duration::new(secs, nanos))
    }

    /// Conversion intended for persistence.
    pub fn to_seconds_and_nanos_for_persistence(self) -> Option<(u64, u32)> {
        self.0
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|duration| (duration.as_secs(), duration.subsec_nanos()))
    }

    /// Returns the value wrapped by this `MTime`, for presentation to the user. The name including
    /// "_for_user" is to discourage misuse - this method should not be used when making decisions
    /// about file dirtiness.
    pub fn timestamp_for_user(self) -> SystemTime {
        self.0
    }

    /// Temporary method to split out the behavior changes from introduction of this newtype.
    pub fn bad_is_greater_than(self, other: MTime) -> bool {
        self.0 > other.0
    }

    /// A filesystem clock coarser than `granularity` can still stamp a later change with this same value.
    pub fn may_still_be_current(self, now: SystemTime, granularity: Duration) -> bool {
        now.duration_since(self.0)
            .map_or(true, |age| age < granularity)
    }
}

impl From<proto::Timestamp> for MTime {
    fn from(timestamp: proto::Timestamp) -> Self {
        MTime(timestamp.into())
    }
}

impl From<MTime> for proto::Timestamp {
    fn from(mtime: MTime) -> Self {
        mtime.0.into()
    }
}

slotmap::new_key_type! { pub struct TrashId; }

impl TrashId {
    pub fn from_proto(value: u64) -> Self {
        KeyData::from_ffi(value).into()
    }

    pub fn to_proto(self) -> u64 {
        self.0.as_ffi()
    }
}

pub struct RealFs {
    this: std::sync::Weak<Self>,
    bundled_git_binary_path: Option<PathBuf>,
    executor: BackgroundExecutor,
    native_watcher: Arc<fs_watcher::OsWatcher>,
    poll_watcher: Arc<fs_watcher::OsWatcher>,
    next_job_id: Arc<AtomicUsize>,
    job_event_subscribers: Arc<Mutex<Vec<JobEventSender>>>,
    trash: Arc<Mutex<SlotMap<TrashId, TrashedEntry>>>,
    is_case_sensitive: AtomicU8,
}

pub trait FileHandle: Send + Sync + std::fmt::Debug {
    fn current_path(&self, fs: &Arc<dyn Fs>) -> Result<PathBuf>;
}

impl FileHandle for std::fs::File {
    #[cfg(target_os = "macos")]
    fn current_path(&self, _: &Arc<dyn Fs>) -> Result<PathBuf> {
        use std::{
            ffi::{CStr, OsStr},
            os::unix::ffi::OsStrExt,
        };

        let fd = self.as_fd();
        let mut path_buf = MaybeUninit::<[u8; libc::PATH_MAX as usize]>::uninit();

        let result = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETPATH, path_buf.as_mut_ptr()) };
        anyhow::ensure!(result != -1, "fcntl returned -1");

        // SAFETY: `fcntl` will initialize the path buffer.
        let c_str = unsafe { CStr::from_ptr(path_buf.as_ptr().cast()) };
        anyhow::ensure!(!c_str.is_empty(), "Could find a path for the file handle");
        let path = PathBuf::from(OsStr::from_bytes(c_str.to_bytes()));
        Ok(path)
    }

    #[cfg(target_os = "linux")]
    fn current_path(&self, _: &Arc<dyn Fs>) -> Result<PathBuf> {
        let fd = self.as_fd();
        let fd_path = format!("/proc/self/fd/{}", fd.as_raw_fd());
        let new_path = std::fs::read_link(fd_path)?;
        if new_path
            .file_name()
            .is_some_and(|f| f.to_string_lossy().ends_with(" (deleted)"))
        {
            anyhow::bail!("file was deleted")
        };

        Ok(new_path)
    }

    #[cfg(target_os = "freebsd")]
    fn current_path(&self, _: &Arc<dyn Fs>) -> Result<PathBuf> {
        use std::{
            ffi::{CStr, OsStr},
            os::unix::ffi::OsStrExt,
        };

        let fd = self.as_fd();
        let mut kif = MaybeUninit::<libc::kinfo_file>::uninit();
        // SAFETY: writes one integer field through the raw pointer, touching nothing
        // uninitialized.
        unsafe {
            std::ptr::addr_of_mut!((*kif.as_mut_ptr()).kf_structsize).write(libc::KINFO_FILE_SIZE);
        }

        let result = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_KINFO, kif.as_mut_ptr()) };
        anyhow::ensure!(result != -1, "fcntl returned -1");

        // SAFETY: `fcntl` will initialize the kif.
        let c_str = unsafe { CStr::from_ptr(kif.assume_init().kf_path.as_ptr()) };
        anyhow::ensure!(!c_str.is_empty(), "Could find a path for the file handle");
        let path = PathBuf::from(OsStr::from_bytes(c_str.to_bytes()));
        Ok(path)
    }

    #[cfg(target_os = "windows")]
    fn current_path(&self, _: &Arc<dyn Fs>) -> Result<PathBuf> {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;
        use std::os::windows::io::AsRawHandle;

        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Storage::FileSystem::{
            FILE_NAME_NORMALIZED, GetFinalPathNameByHandleW,
        };

        let handle = HANDLE(self.as_raw_handle() as _);

        // Query required buffer size (in wide chars)
        let required_len =
            unsafe { GetFinalPathNameByHandleW(handle, &mut [], FILE_NAME_NORMALIZED) };
        anyhow::ensure!(
            required_len != 0,
            "GetFinalPathNameByHandleW returned 0 length"
        );

        // Allocate buffer and retrieve the path
        let mut buf: Vec<u16> = vec![0u16; required_len as usize + 1];
        let written = unsafe { GetFinalPathNameByHandleW(handle, &mut buf, FILE_NAME_NORMALIZED) };
        anyhow::ensure!(
            written != 0,
            "GetFinalPathNameByHandleW failed to write path"
        );

        let os_str: OsString = OsString::from_wide(&buf[..written as usize]);
        anyhow::ensure!(!os_str.is_empty(), "Could find a path for the file handle");
        Ok(PathBuf::from(os_str))
    }
}

const FILE_LOCK_INITIAL_RETRY_DELAY: Duration = Duration::from_millis(5);
const FILE_LOCK_MAX_RETRY_DELAY: Duration = Duration::from_millis(250);

impl RealFs {
    pub fn new(git_binary_path: Option<PathBuf>, executor: BackgroundExecutor) -> Arc<Self> {
        Arc::new_cyclic(|this| Self {
            this: this.clone(),
            bundled_git_binary_path: git_binary_path,
            native_watcher: fs_watcher::OsWatcher::new(
                fs_watcher::OsWatcherKind::Native,
                executor.clone(),
            ),
            poll_watcher: fs_watcher::OsWatcher::new(
                fs_watcher::OsWatcherKind::Poll,
                executor.clone(),
            ),
            executor,
            next_job_id: Arc::new(AtomicUsize::new(0)),
            job_event_subscribers: Arc::new(Mutex::new(Vec::new())),
            trash: Arc::new(Mutex::new(SlotMap::with_key())),
            is_case_sensitive: Default::default(),
        })
    }

    async fn open_lock_file(&self, path: &Path) -> Result<Arc<std::fs::File>> {
        let path = path.to_owned();
        self.executor
            .spawn(async move {
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(&path)
                    .with_context(|| format!("opening {path:?}"))?;
                Ok(Arc::new(file))
            })
            .await
    }

    /// Returns whether the lock was taken.
    async fn try_lock_open_file(
        &self,
        file: &Arc<std::fs::File>,
        path: &Path,
        kind: FileLockKind,
    ) -> Result<bool> {
        let file = file.clone();
        let result = self
            .executor
            .spawn(async move {
                match kind {
                    FileLockKind::Shared => file.try_lock_shared(),
                    FileLockKind::Exclusive => file.try_lock(),
                }
            })
            .await;
        match result {
            Ok(()) => Ok(true),
            Err(std::fs::TryLockError::WouldBlock) => Ok(false),
            Err(std::fs::TryLockError::Error(error)) => {
                Err(error).with_context(|| format!("locking {path:?}"))
            }
        }
    }

    #[cfg(target_os = "windows")]
    fn canonicalize(path: &Path) -> Result<PathBuf> {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;
        use windows::Win32::Storage::FileSystem::GetVolumePathNameW;
        use windows::core::HSTRING;

        // std::fs::canonicalize resolves mapped network paths to UNC paths, which can
        // confuse some software. To mitigate this, we canonicalize the input, then rebase
        // the result onto the input's original volume root if both paths are on the same
        // volume. This keeps the same drive letter or mount point the caller used.

        let abs_path = if path.is_relative() {
            std::env::current_dir()?.join(path)
        } else {
            path.to_path_buf()
        };

        let path_hstring = HSTRING::from(abs_path.as_os_str());
        let mut vol_buf = vec![0u16; abs_path.as_os_str().len() + 2];
        unsafe { GetVolumePathNameW(&path_hstring, &mut vol_buf)? };
        let volume_root = {
            let len = vol_buf
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(vol_buf.len());
            PathBuf::from(OsString::from_wide(&vol_buf[..len]))
        };

        let resolved_path = dunce::canonicalize(&abs_path)?;
        let resolved_root = dunce::canonicalize(&volume_root)?;

        if let Ok(relative) = resolved_path.strip_prefix(&resolved_root) {
            let mut result = volume_root;
            result.push(relative);
            Ok(result)
        } else {
            Ok(resolved_path)
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn rename_without_replace(source: &Path, target: &Path) -> io::Result<()> {
    let source = path_to_c_string(source)?;
    let target = path_to_c_string(target)?;

    #[cfg(target_os = "macos")]
    let result = unsafe { libc::renamex_np(source.as_ptr(), target.as_ptr(), libc::RENAME_EXCL) };

    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            target.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };

    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "windows")]
fn rename_without_replace(source: &Path, target: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    use windows::Win32::Storage::FileSystem::{MOVE_FILE_FLAGS, MoveFileExW};
    use windows::core::PCWSTR;

    let source: Vec<u16> = source.as_os_str().encode_wide().chain(Some(0)).collect();
    let target: Vec<u16> = target.as_os_str().encode_wide().chain(Some(0)).collect();

    unsafe {
        MoveFileExW(
            PCWSTR(source.as_ptr()),
            PCWSTR(target.as_ptr()),
            MOVE_FILE_FLAGS::default(),
        )
    }
    .map_err(|_| io::Error::last_os_error())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn path_to_c_string(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path contains interior NUL: {}", path.display()),
        )
    })
}

// On Unix targets, std::fs::ReadDir panics in its Drop implementation
// when an unexpected error is returned from closedir(2). We hit this
// condition in production; one cause seems to be macOS's FSEventStream
// incorrectly closing fds it doesn't own, resulting in closedir returning
// EBADF, see https://github.com/zed-industries/zed/issues/59952#issuecomment-5080178879.
//
// We also see occasional errors like ENXIO and ETIMEDOUT that seem to
// come from network or other exotic filesystems.
//
// To avoid crashing the app in this situation, we use the rustix analogue of
// ReadDir, which doesn't have this panic in drop.
#[cfg(unix)]
fn read_dir_entries(path: PathBuf) -> Result<impl Send + Iterator<Item = Result<PathBuf>>> {
    use rustix::fs::{Dir, Mode, OFlags};
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let directory_fd = rustix::fs::open(
        &path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .with_context(|| format!("failed to open directory {path:?}"))?;
    let directory =
        Dir::new(directory_fd).with_context(|| format!("failed to read directory {path:?}"))?;

    Ok(directory.filter_map(move |entry| {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                return Some(Err(anyhow::Error::new(error)
                    .context(format!("failed to read directory entry in {path:?}"))));
            }
        };
        let name = entry.file_name().to_bytes();
        if name == b"." || name == b".." {
            return None;
        }
        Some(Ok(path.join(OsStr::from_bytes(name))))
    }))
}

#[cfg(not(unix))]
fn read_dir_entries(path: PathBuf) -> Result<impl Send + Iterator<Item = Result<PathBuf>>> {
    let entries =
        std::fs::read_dir(&path).with_context(|| format!("failed to open directory {path:?}"))?;
    Ok(entries.map(move |entry| {
        entry
            .map(|entry| entry.path())
            .with_context(|| format!("failed to read directory entry in {path:?}"))
    }))
}

#[async_trait::async_trait]
impl Fs for RealFs {
    async fn create_dir(&self, path: &Path) -> Result<()> {
        Ok(smol::fs::create_dir_all(path).await?)
    }

    async fn create_symlink(&self, path: &Path, target: PathBuf) -> Result<()> {
        #[cfg(unix)]
        smol::fs::unix::symlink(target, path).await?;

        #[cfg(windows)]
        let target = target.components().collect::<PathBuf>();
        #[cfg(windows)]
        let path = path.components().collect::<PathBuf>();
        #[cfg(windows)]
        if smol::fs::metadata(&target).await?.is_dir() {
            let status = new_command("cmd")
                .args(["/C", "mklink", "/J"])
                .args([path.as_path(), target.as_path()])
                .status()
                .await?;

            if !status.success() {
                return Err(anyhow::anyhow!(
                    "Failed to create junction from {:?} to {:?}",
                    path,
                    target
                ));
            }
        } else {
            smol::fs::windows::symlink_file(target, path).await?
        }

        Ok(())
    }

    async fn create_file(&self, path: &Path, options: CreateOptions) -> Result<()> {
        let mut open_options = smol::fs::OpenOptions::new();
        open_options.write(true).create(true);
        if options.overwrite {
            open_options.truncate(true);
        } else if !options.ignore_if_exists {
            open_options.create_new(true);
        }
        open_options
            .open(path)
            .await
            .with_context(|| format!("Failed to create file at {:?}", path))?;
        Ok(())
    }

    async fn create_file_with(
        &self,
        path: &Path,
        content: Pin<&mut (dyn AsyncRead + Send)>,
    ) -> Result<()> {
        let mut file = smol::fs::File::create(&path)
            .await
            .with_context(|| format!("Failed to create file at {:?}", path))?;
        futures::io::copy(content, &mut file).await?;
        Ok(())
    }

    async fn extract_tar_file(
        &self,
        path: &Path,
        content: Archive<Pin<&mut (dyn AsyncRead + Send)>>,
    ) -> Result<()> {
        content.unpack(path).await?;
        Ok(())
    }

    async fn copy_file(&self, source: &Path, target: &Path, options: CopyOptions) -> Result<()> {
        if !options.overwrite && smol::fs::metadata(target).await.is_ok() {
            if options.ignore_if_exists {
                return Ok(());
            } else {
                anyhow::bail!("{target:?} already exists");
            }
        }

        smol::fs::copy(source, target).await?;
        Ok(())
    }

    async fn rename(&self, source: &Path, target: &Path, options: RenameOptions) -> Result<()> {
        if options.create_parents {
            if let Some(parent) = target.parent() {
                self.create_dir(parent).await?;
            }
        }

        if options.overwrite {
            smol::fs::rename(source, target).await?;
            return Ok(());
        }

        let use_metadata_fallback = {
            #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
            {
                let source = source.to_path_buf();
                let target = target.to_path_buf();
                match self
                    .executor
                    .spawn(async move { rename_without_replace(&source, &target) })
                    .await
                {
                    Ok(()) => return Ok(()),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        if options.ignore_if_exists {
                            return Ok(());
                        }
                        return Err(error.into());
                    }
                    Err(error)
                        if error.raw_os_error().is_some_and(|code| {
                            code == libc::ENOSYS
                                || code == libc::ENOTSUP
                                || code == libc::EOPNOTSUPP
                                || code == libc::EINVAL
                        }) =>
                    {
                        // For case when filesystem or kernel does not support atomic no-overwrite rename.
                        // EINVAL is returned by FUSE-based filesystems (e.g. NTFS via ntfs-3g)
                        // that don't support RENAME_NOREPLACE.
                        true
                    }
                    Err(error) => return Err(error.into()),
                }
            }

            #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
            {
                // For platforms which do not have an atomic no-overwrite rename yet.
                true
            }
        };

        if use_metadata_fallback && smol::fs::metadata(target).await.is_ok() {
            if options.ignore_if_exists {
                return Ok(());
            } else {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{target:?} already exists"),
                )
                .into());
            }
        }

        smol::fs::rename(source, target).await?;
        Ok(())
    }

    async fn remove_dir(&self, path: &Path, options: RemoveOptions) -> Result<()> {
        let result = if options.recursive {
            smol::fs::remove_dir_all(path).await
        } else {
            smol::fs::remove_dir(path).await
        };
        match result {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound && options.ignore_if_not_exists => {
                Ok(())
            }
            Err(err) => Err(err)?,
        }
    }

    async fn remove_file(&self, path: &Path, options: RemoveOptions) -> Result<()> {
        #[cfg(windows)]
        if let Ok(metadata) = smol::fs::symlink_metadata(path).await
            && std::os::windows::fs::FileTypeExt::is_symlink_dir(&metadata.file_type())
        {
            self.remove_dir(
                path,
                RemoveOptions {
                    recursive: false,
                    ignore_if_not_exists: true,
                },
            )
            .await?;
            return Ok(());
        }

        match smol::fs::remove_file(path).await {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound && options.ignore_if_not_exists => {
                Ok(())
            }
            Err(err) => Err(err)?,
        }
    }

    async fn lock_file(&self, path: &Path, kind: FileLockKind) -> Result<FileLock> {
        let file = self.open_lock_file(path).await?;
        // Waiting for the lock inside the operating system would occupy a thread until
        // the lock is granted, even after the caller stopped waiting. Enough of those
        // waits would leave no thread for the file operations of the lock's holder.
        let mut retry_delay = FILE_LOCK_INITIAL_RETRY_DELAY;
        loop {
            if self.try_lock_open_file(&file, path, kind).await? {
                return Ok(FileLock::new(file));
            }
            self.executor.timer(retry_delay).await;
            retry_delay = (retry_delay * 2).min(FILE_LOCK_MAX_RETRY_DELAY);
        }
    }

    async fn try_lock_file(&self, path: &Path, kind: FileLockKind) -> Result<Option<FileLock>> {
        let file = self.open_lock_file(path).await?;
        let locked = self.try_lock_open_file(&file, path, kind).await?;
        Ok(locked.then(|| FileLock::new(file)))
    }

    async fn trash(&self, path: &Path, _options: RemoveOptions) -> Result<TrashId> {
        // We must make the path absolute or trash will make a weird abomination
        // of the zed working directory (not usually the worktree) and whatever
        // the path variable holds.
        // We deliberately use `std::path::absolute` instead of `canonicalize`
        // to avoid resolving symlinks. Otherwise trashing a symlink would trash
        // its target and leave the link behind.
        let path = std::path::absolute(path).context("Could not make the path absolute")?;

        let entry = smol::unblock(move || trash::delete_with_info(path))
            .await
            .context("Could not trash file or dir")?
            .into();

        Ok(self.trash.lock().insert(entry))
    }

    async fn open_sync(&self, path: &Path) -> Result<Box<dyn ReadSeek + Send + Sync>> {
        Ok(Box::new(std::fs::File::open(path)?))
    }

    async fn open_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>> {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.custom_flags(windows::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS.0);
        }
        Ok(Arc::new(options.open(path)?))
    }

    async fn load(&self, path: &Path) -> Result<String> {
        let path = path.to_path_buf();
        self.executor
            .spawn(async move {
                std::fs::read_to_string(&path)
                    .with_context(|| format!("Failed to read file {}", path.display()))
            })
            .await
    }

    async fn load_bytes(&self, path: &Path) -> Result<Vec<u8>> {
        let path = path.to_path_buf();
        let bytes = self
            .executor
            .spawn(async move { std::fs::read(path) })
            .await?;
        Ok(bytes)
    }

    #[cfg(not(target_os = "windows"))]
    async fn atomic_write(&self, path: PathBuf, data: String) -> Result<()> {
        smol::unblock(move || {
            // Use the directory of the destination as temp dir to avoid
            // invalid cross-device link error, and XDG_CACHE_DIR for fallback.
            // See https://github.com/zed-industries/zed/pull/8437 for more details.
            let mut tmp_file =
                tempfile::NamedTempFile::new_in(path.parent().unwrap_or(paths::temp_dir()))?;
            tmp_file.write_all(data.as_bytes())?;
            // The rename is atomic against Zed itself crashing, but not against the machine
            // crashing: a filesystem is free to persist the new directory entry before the
            // file's data blocks, which leaves a zero-length file at the destination. Syncing
            // the contents before the rename and the directory after it is what makes the
            // replacement survive power loss.
            copy_permissions_from_destination(&path, &tmp_file)?;
            tmp_file.as_file().sync_all()?;
            tmp_file.persist(&path)?;
            fsync_parent_dir(&path)?;
            anyhow::Ok(())
        })
        .await?;

        Ok(())
    }

    #[cfg(target_os = "windows")]
    async fn atomic_write(&self, path: PathBuf, data: String) -> Result<()> {
        smol::unblock(move || {
            let destination = match std::fs::File::open(&path) {
                Ok(file) => Some(save_receipt(&file)?),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            };
            let destination_exists = destination.is_some();
            let mut temp_file = create_save_temp_file(&path, !destination_exists)?;
            temp_file.write_all(data.as_bytes())?;
            temp_file.as_file().sync_all()?;
            if let Some(expected) = destination {
                let published = save_receipt(temp_file.as_file())?;
                publish_replacement(&path, temp_file, expected, published)?;
            } else {
                publish_new_file(&path, temp_file)?;
            }
            anyhow::Ok(())
        })
        .await?;
        Ok(())
    }

    async fn save(&self, path: &Path, text: &Rope, line_ending: LineEnding) -> Result<()> {
        let path = path.to_path_buf();
        let text = text.clone();
        smol::unblock(move || save_durably(&path, |file| write_rope(file, &text, line_ending)))
            .await
    }

    async fn save_bytes(&self, path: &Path, content: &[u8]) -> Result<()> {
        let path = path.to_path_buf();
        let content = content.to_owned();
        smol::unblock(move || save_durably(&path, |file| file.write_all(&content))).await
    }

    async fn save_checked(
        &self,
        path: &Path,
        content: SaveContent<'_>,
        expected: Option<SaveExpectation>,
    ) -> Result<SaveReceipt> {
        let path = path.to_owned();
        match content {
            SaveContent::Text(text, line_ending) => {
                let text = text.clone();
                smol::unblock(move || {
                    save_durably_checked(
                        &path,
                        expected,
                        |file| write_rope(file, &text, line_ending),
                        |_| Ok(()),
                    )
                })
                .await
            }
            SaveContent::Bytes(bytes) => {
                let bytes = bytes.to_vec();
                smol::unblock(move || {
                    save_durably_checked(&path, expected, |file| file.write_all(&bytes), |_| Ok(()))
                })
                .await
            }
        }
    }

    async fn write(&self, path: &Path, content: &[u8]) -> Result<()> {
        if let Some(path) = path.parent() {
            self.create_dir(path)
                .await
                .with_context(|| format!("Failed to create directory at {:?}", path))?;
        }
        let path = path.to_owned();
        let contents = content.to_owned();
        self.executor
            .spawn(async move {
                std::fs::write(path, contents)?;
                Ok(())
            })
            .await
    }

    async fn canonicalize(&self, path: &Path) -> Result<PathBuf> {
        let path = path.to_owned();
        self.executor
            .spawn(async move {
                #[cfg(target_os = "windows")]
                let result = Self::canonicalize(&path);

                #[cfg(not(target_os = "windows"))]
                let result = std::fs::canonicalize(&path);

                result.with_context(|| format!("canonicalizing {path:?}"))
            })
            .await
    }

    async fn is_file(&self, path: &Path) -> bool {
        let path = path.to_owned();
        self.executor
            .spawn(async move { std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file()) })
            .await
    }

    async fn is_dir(&self, path: &Path) -> bool {
        let path = path.to_owned();
        self.executor
            .spawn(async move { std::fs::metadata(path).is_ok_and(|metadata| metadata.is_dir()) })
            .await
    }

    async fn metadata_for_save(&self, path: &Path) -> Result<Option<Metadata>> {
        match self.canonicalize(path).await {
            Ok(target) => self.metadata(&target).await,
            Err(error)
                if error.downcast_ref::<io::Error>().is_some_and(|error| {
                    matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    )
                }) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    async fn metadata(&self, path: &Path) -> Result<Option<Metadata>> {
        let path_buf = path.to_owned();
        let symlink_metadata = match self
            .executor
            .spawn(async move { std::fs::symlink_metadata(&path_buf) })
            .await
        {
            Ok(metadata) => metadata,
            Err(err) => {
                return match err.kind() {
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => Ok(None),
                    _ => Err(anyhow::Error::new(err)),
                };
            }
        };

        let is_symlink = symlink_metadata.file_type().is_symlink();
        #[cfg(windows)]
        let mut is_broken_symlink = false;
        let metadata = if is_symlink {
            let path_buf = path.to_path_buf();
            // Read target metadata, if the target exists
            match self
                .executor
                .spawn(async move { std::fs::metadata(path_buf) })
                .await
            {
                Ok(target_metadata) => target_metadata,
                Err(err) => {
                    if err.kind() != io::ErrorKind::NotFound {
                        // TODO: Also FilesystemLoop when that's stable
                        log::warn!(
                            "Failed to read symlink target metadata for path {path:?}: {err}"
                        );
                    }
                    // For a broken or recursive symlink, return the symlink metadata. (Or
                    // as edge cases, a symlink into a directory we can't read, which is hard
                    // to distinguish from just being broken.)
                    #[cfg(windows)]
                    {
                        is_broken_symlink = true;
                    }
                    symlink_metadata
                }
            }
        } else {
            symlink_metadata
        };

        #[cfg(unix)]
        let (inode, device) = (metadata.ino(), metadata.dev());

        #[cfg(windows)]
        let (inode, device) = file_id(path, is_broken_symlink).await?;

        #[cfg(windows)]
        let is_fifo = false;

        #[cfg(unix)]
        let is_fifo = metadata.file_type().is_fifo();

        #[cfg(unix)]
        let is_executable = metadata.is_file() && metadata.permissions().mode() & 0o111 != 0;

        #[cfg(windows)]
        let path_buf = path.to_path_buf();
        #[cfg(windows)]
        let is_executable = self
            .executor
            .spawn(async move { path_buf.is_executable() })
            .await;

        Ok(Some(Metadata {
            inode,
            device,
            mtime: MTime(metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH)),
            len: metadata.len(),
            is_symlink,
            is_dir: metadata.file_type().is_dir(),
            is_fifo,
            is_executable,
            is_writable: !metadata.permissions().readonly(),
        }))
    }

    async fn is_symlink(&self, path: &Path) -> Result<bool> {
        let path = path.to_owned();
        let metadata = self
            .executor
            .spawn(async move { std::fs::symlink_metadata(&path) })
            .await?;
        Ok(metadata.file_type().is_symlink())
    }

    async fn read_link(&self, path: &Path) -> Result<PathBuf> {
        let path = path.to_owned();
        let path = self
            .executor
            .spawn(async move { std::fs::read_link(&path) })
            .await?;
        Ok(path)
    }

    async fn read_dir(
        &self,
        path: &Path,
    ) -> Result<Pin<Box<dyn Send + Stream<Item = Result<PathBuf>>>>> {
        let path = path.to_owned();
        let entries = self
            .executor
            .spawn(async move { read_dir_entries(path) })
            .await?;
        Ok(Box::pin(iter(entries)))
    }

    fn start_native_watcher(&self) -> Result<()> {
        self.native_watcher.ensure_backend()
    }

    fn record_watcher_diagnostics(&self) -> Option<fs_watcher::WatchRecording> {
        Some(fs_watcher::WatchRecording::new([
            self.native_watcher.clone(),
            self.poll_watcher.clone(),
        ]))
    }

    fn path_exists(&self, path: &Path) -> bool {
        std::fs::symlink_metadata(path).is_ok()
    }

    fn is_path_case_sensitive(&self, path: &Path) -> bool {
        !fs_watcher::case_insensitive_path(path)
    }

    fn requires_poll_watcher(&self, path: &Path) -> bool {
        fs_watcher::requires_poll_watcher(path)
    }

    fn watches_may_miss_events(&self) -> bool {
        true
    }

    async fn watch(
        &self,
        path: &Path,
        latency: Duration,
    ) -> (
        Pin<Box<dyn Send + Stream<Item = Vec<PathEvent>>>>,
        Arc<dyn Watcher>,
    ) {
        let this = self
            .this
            .upgrade()
            .expect("RealFs is only constructed inside an Arc");
        fs_watcher::watch(
            this,
            self.native_watcher.clone(),
            self.poll_watcher.clone(),
            self.executor.clone(),
            path,
            latency,
        )
        .await
    }

    fn open_repo(
        &self,
        dotgit_path: &Path,
        system_git_binary_path: Option<&Path>,
    ) -> Result<Arc<dyn GitRepository>> {
        Ok(Arc::new(RealGitRepository::new(
            dotgit_path,
            self.bundled_git_binary_path.clone(),
            system_git_binary_path.map(|path| path.to_path_buf()),
            self.executor.clone(),
        )?))
    }

    async fn git_init(
        &self,
        abs_work_directory_path: &Path,
        fallback_branch_name: String,
    ) -> Result<()> {
        let result = new_command("git")
            .current_dir(abs_work_directory_path)
            .args(&["config", "--global", "--get", "init.defaultBranch"])
            .output()
            .await;

        // In case the `git config` command fails, which would be the case if
        // the user doesn't have an `init.defaultBranch` value set, we'll just
        // default to the provided `fallback_branch_name`.
        let branch_name = match result {
            Ok(output) if !output.stdout.is_empty() => String::from_utf8(output.stdout)?,
            _ => fallback_branch_name,
        };

        new_command("git")
            .current_dir(abs_work_directory_path)
            .args(&["init", "-b"])
            .arg(branch_name.trim())
            .output()
            .await?;

        Ok(())
    }

    async fn git_clone(&self, abs_work_directory: &Path, repo_url: &str) -> Result<()> {
        let job_id = self.next_job_id.fetch_add(1, Ordering::SeqCst);
        let job_info = JobInfo {
            id: job_id,
            start: Instant::now(),
            message: SharedString::from(format!("Cloning {}", repo_url)),
        };

        let job_tracker = JobTracker::new(job_info, self.job_event_subscribers.clone());
        let mut child = new_command("git")
            .current_dir(abs_work_directory)
            .args(["clone", "--progress", repo_url])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let stderr = child
            .stderr
            .take()
            .context("failed to read git clone progress")?;
        let stderr_output = git_clone_progress::read(stderr, |message| {
            job_tracker.update(message.into());
        })
        .await?;
        let status = child.status().await?;

        if !status.success() {
            anyhow::bail!(
                "git clone failed: {}",
                git_clone_progress::failure_message(&stderr_output)
            );
        }

        Ok(())
    }

    /// Runs `git config` with the given arguments.
    /// Will return `Ok` if the commands exit status is `0`, with the stdout
    /// contents. Otherwise returns `Err` with the stderr contents.
    async fn git_config(&self, abs_work_directory: &Path, args: Vec<String>) -> Result<String> {
        let output = new_command("git")
            .current_dir(abs_work_directory)
            .args([String::from("config")].into_iter().chain(args))
            .output()
            .await?;

        if !output.status.success() {
            let err = String::from_utf8(output.stderr)?;
            anyhow::bail!(err);
        }

        String::from_utf8(output.stdout).map_err(Into::into)
    }

    async fn git_command(
        &self,
        git_binary_path: &Path,
        abs_work_directory: &Path,
        args: Vec<String>,
    ) -> Result<String> {
        let mut command = untrusted_git_command(
            git_binary_path,
            abs_work_directory,
            self.executor.clone(),
            &args,
        );
        command.kill_on_drop(true);
        let output = command.output().fuse();
        let timeout = self.executor.timer(Duration::from_secs(5)).fuse();
        futures::pin_mut!(output, timeout);
        let output = futures::select_biased! {
            output = output => output?,
            _ = timeout => {
                log::warn!("git command in {abs_work_directory:?} timed out");
                anyhow::bail!("git command in {abs_work_directory:?} timed out");
            }
        };
        if !output.status.success() {
            anyhow::bail!(String::from_utf8(output.stderr)?);
        }
        String::from_utf8(output.stdout).map_err(Into::into)
    }

    fn is_fake(&self) -> bool {
        false
    }

    fn subscribe_to_jobs(&self) -> JobEventReceiver {
        let (sender, receiver) = futures::channel::mpsc::unbounded();
        self.job_event_subscribers.lock().push(sender);
        receiver
    }

    /// Checks whether the file system is case sensitive by attempting to create two files
    /// that have the same name except for the casing.
    ///
    /// It creates both files in a temporary directory it removes at the end.
    async fn is_case_sensitive(&self) -> bool {
        const UNINITIALIZED: u8 = 0;
        const CASE_SENSITIVE: u8 = 1;
        const NOT_CASE_SENSITIVE: u8 = 2;

        // Note we could CAS here, but really, if we race we do this work twice at worst which isn't a big deal.
        let load = self.is_case_sensitive.load(Ordering::Acquire);
        if load != UNINITIALIZED {
            return load == CASE_SENSITIVE;
        }
        let temp_dir = self.executor.spawn(async { TempDir::new() });
        let res = maybe!(async {
            let temp_dir = temp_dir.await?;
            let test_file_1 = temp_dir.path().join("case_sensitivity_test.tmp");
            let test_file_2 = temp_dir.path().join("CASE_SENSITIVITY_TEST.TMP");

            let create_opts = CreateOptions {
                overwrite: false,
                ignore_if_exists: false,
            };

            // Create file1
            self.create_file(&test_file_1, create_opts).await?;

            // Now check whether it's possible to create file2
            let case_sensitive = match self.create_file(&test_file_2, create_opts).await {
                Ok(_) => Ok(true),
                Err(e) => {
                    if let Some(io_error) = e.downcast_ref::<io::Error>() {
                        if io_error.kind() == io::ErrorKind::AlreadyExists {
                            Ok(false)
                        } else {
                            Err(e)
                        }
                    } else {
                        Err(e)
                    }
                }
            };

            temp_dir.close()?;
            case_sensitive
        }).await.unwrap_or_else(|e| {
            log::error!(
                "Failed to determine whether filesystem is case sensitive (falling back to true) due to error: {e:#}"
            );
            true
        });
        self.is_case_sensitive.store(
            if res {
                CASE_SENSITIVE
            } else {
                NOT_CASE_SENSITIVE
            },
            Ordering::Release,
        );
        res
    }

    fn original_path_for_trash_id(&self, trash_id: TrashId) -> Option<PathBuf> {
        self.trash
            .lock()
            .get(trash_id)
            .map(|entry| entry.original_parent.join(&entry.name))
    }

    async fn restore(&self, trash_id: TrashId) -> std::result::Result<PathBuf, TrashRestoreError> {
        let trashed_entry = self
            .trash
            .lock()
            .get(trash_id)
            .cloned()
            .ok_or(TrashRestoreError::AlreadyRestored)?;

        let restored_item_path = trashed_entry.original_parent.join(&trashed_entry.name);

        let (tx, rx) = futures::channel::oneshot::channel();
        std::thread::Builder::new()
            .name("restore trashed item".to_string())
            .spawn(move || {
                let res = trash::restore_all([trashed_entry.into_trash_item()]);
                tx.send(res)
            })
            .expect("The OS can spawn a threads");

        rx.await.expect("Restore all never panics")?;
        self.trash.lock().remove(trash_id);
        Ok(restored_item_path)
    }
}

#[cfg(feature = "test-support")]
pub struct FakeFs {
    this: std::sync::Weak<Self>,
    // Use an unfair lock to ensure tests are deterministic.
    state: Arc<Mutex<FakeFsState>>,
    executor: gpui::BackgroundExecutor,
    native_watcher: Arc<fs_watcher::OsWatcher>,
    poll_watcher: Arc<fs_watcher::OsWatcher>,
}

#[cfg(feature = "test-support")]
struct FakeFsState {
    root: FakeFsEntry,
    next_inode: u64,
    next_mtime: SystemTime,
    watch_roots: Vec<(PathBuf, std::sync::Weak<dyn Watcher>)>,
    watches: FakeWatches,
    events_paused: bool,
    buffered_events: Vec<PathEvent>,
    metadata_call_count: usize,
    read_dir_call_count: usize,
    read_dir_hooks: BTreeMap<PathBuf, BoxFuture<'static, ()>>,
    path_write_counts: std::collections::HashMap<PathBuf, usize>,
    job_event_subscribers: Arc<Mutex<Vec<JobEventSender>>>,
    trash: Mutex<SlotMap<TrashId, (TrashedEntry, FakeFsEntry)>>,
    files_to_create_before_watch_add: Vec<(PathBuf, PathBuf)>,
    remove_dir_errors: std::collections::HashMap<PathBuf, String>,
    case_sensitive: bool,
    recursive_watches: bool,
    // Keyed by inode because, as on a real file system, a lock belongs to the file
    // rather than its path: a file created in place of a removed one is unlocked.
    file_locks: std::collections::HashMap<u64, FakeFileLockHolders>,
    file_lock_waiters: Vec<futures::channel::oneshot::Sender<()>>,
}

#[cfg(feature = "test-support")]
#[derive(Default)]
struct FakeFileLockHolders {
    shared: usize,
    exclusive: bool,
}

#[cfg(feature = "test-support")]
struct FakeFileLock {
    state: Arc<Mutex<FakeFsState>>,
    inode: u64,
    kind: FileLockKind,
}

#[cfg(feature = "test-support")]
impl Drop for FakeFileLock {
    fn drop(&mut self) {
        self.state.lock().release_file_lock(self.inode, self.kind);
    }
}

#[cfg(feature = "test-support")]
impl FakeFsState {
    fn create_files_before_watch_add(&mut self, watch_path: &Path) -> Result<()> {
        let (matching, remaining) = std::mem::take(&mut self.files_to_create_before_watch_add)
            .into_iter()
            .partition::<Vec<_>, _>(|(pending_watch_path, _)| pending_watch_path == watch_path);
        self.files_to_create_before_watch_add = remaining;

        for (_, file_path) in matching {
            let inode = self.get_and_increment_inode();
            let mtime = self.get_and_increment_mtime();
            self.write_path(&file_path, |entry| {
                let btree_map::Entry::Vacant(entry) = entry else {
                    anyhow::bail!("file already exists: {}", file_path.display());
                };
                entry.insert(FakeFsEntry::File {
                    inode,
                    mtime,
                    len: 0,
                    content: Vec::new(),
                    git_dir_path: None,
                });
                Ok(())
            })?;
            self.emit_event([(file_path, Some(PathEventKind::Created))]);
        }
        Ok(())
    }
}

/// The kernel's side of file watching, as far as the real watcher code above
/// notify can tell: the paths the backend has registered and the callback that
/// delivers events for them into the native `OsWatcher`.
#[cfg(feature = "test-support")]
#[derive(Default)]
struct FakeWatches {
    registered_paths: Vec<PathBuf>,
    watch_calls: Vec<PathBuf>,
    event_sink: Option<Box<dyn Fn(notify::Result<notify::Event>) + Send + Sync>>,
}

#[cfg(feature = "test-support")]
fn fake_watch_covers(recursive: bool, watched_path: &Path, event_path: &Path) -> bool {
    // The native watcher registers sanitized paths, even for verbatim Windows roots.
    let event_path = util::paths::SanitizedPath::new(event_path).as_path();
    if recursive {
        event_path.starts_with(watched_path)
    } else {
        event_path == watched_path || event_path.parent() == Some(watched_path)
    }
}

#[cfg(feature = "test-support")]
#[derive(Clone, Debug)]
enum FakeFsEntry {
    File {
        inode: u64,
        mtime: MTime,
        len: u64,
        content: Vec<u8>,
        // The path to the repository state directory, if this is a gitfile.
        git_dir_path: Option<PathBuf>,
    },
    Dir {
        inode: u64,
        mtime: MTime,
        len: u64,
        entries: BTreeMap<String, FakeFsEntry>,
        git_repo_state: Option<Arc<Mutex<FakeGitRepositoryState>>>,
    },
    Symlink {
        target: PathBuf,
    },
}

#[cfg(feature = "test-support")]
impl PartialEq for FakeFsEntry {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::File {
                    inode: l_inode,
                    mtime: l_mtime,
                    len: l_len,
                    content: l_content,
                    git_dir_path: l_git_dir_path,
                },
                Self::File {
                    inode: r_inode,
                    mtime: r_mtime,
                    len: r_len,
                    content: r_content,
                    git_dir_path: r_git_dir_path,
                },
            ) => {
                l_inode == r_inode
                    && l_mtime == r_mtime
                    && l_len == r_len
                    && l_content == r_content
                    && l_git_dir_path == r_git_dir_path
            }
            (
                Self::Dir {
                    inode: l_inode,
                    mtime: l_mtime,
                    len: l_len,
                    entries: l_entries,
                    git_repo_state: l_git_repo_state,
                },
                Self::Dir {
                    inode: r_inode,
                    mtime: r_mtime,
                    len: r_len,
                    entries: r_entries,
                    git_repo_state: r_git_repo_state,
                },
            ) => {
                let same_repo_state = match (l_git_repo_state.as_ref(), r_git_repo_state.as_ref()) {
                    (Some(l), Some(r)) => Arc::ptr_eq(l, r),
                    (None, None) => true,
                    _ => false,
                };
                l_inode == r_inode
                    && l_mtime == r_mtime
                    && l_len == r_len
                    && l_entries == r_entries
                    && same_repo_state
            }
            (Self::Symlink { target: l_target }, Self::Symlink { target: r_target }) => {
                l_target == r_target
            }
            _ => false,
        }
    }
}

#[cfg(feature = "test-support")]
impl FakeFsState {
    fn get_and_increment_mtime(&mut self) -> MTime {
        let mtime = self.next_mtime;
        self.next_mtime += FakeFs::SYSTEMTIME_INTERVAL;
        MTime(mtime)
    }

    fn get_and_increment_inode(&mut self) -> u64 {
        let inode = self.next_inode;
        self.next_inode += 1;
        inode
    }

    fn canonicalize(&self, target: &Path, follow_symlink: bool) -> Option<PathBuf> {
        let mut canonical_path = PathBuf::new();
        let mut path = target.to_path_buf();
        let mut entry_stack = Vec::new();
        'outer: loop {
            let mut path_components = path.components().peekable();
            let mut prefix = None;
            while let Some(component) = path_components.next() {
                match component {
                    Component::Prefix(prefix_component) => prefix = Some(prefix_component),
                    Component::RootDir => {
                        entry_stack.clear();
                        entry_stack.push(&self.root);
                        canonical_path.clear();
                        match prefix {
                            Some(prefix_component) => {
                                canonical_path = PathBuf::from(prefix_component.as_os_str());
                                // Prefixes like `C:\\` are represented without their trailing slash, so we have to re-add it.
                                canonical_path.push(std::path::MAIN_SEPARATOR_STR);
                            }
                            None => canonical_path = PathBuf::from(std::path::MAIN_SEPARATOR_STR),
                        }
                    }
                    Component::CurDir => {}
                    Component::ParentDir => {
                        entry_stack.pop()?;
                        canonical_path.pop();
                    }
                    Component::Normal(name) => {
                        let current_entry = *entry_stack.last()?;
                        if let FakeFsEntry::Dir { entries, .. } = current_entry {
                            let name_str = name.to_str().unwrap();
                            let (canonical_name, entry) = match entries.get(name_str) {
                                Some(entry) => (name_str, entry),
                                None => {
                                    if !self.case_sensitive {
                                        entries
                                            .iter()
                                            .find(|(key, _)| key.eq_ignore_ascii_case(name_str))
                                            .map(|(key, entry)| (key.as_str(), entry))?
                                    } else {
                                        return None;
                                    }
                                }
                            };
                            if (path_components.peek().is_some() || follow_symlink)
                                && let FakeFsEntry::Symlink { target, .. } = entry
                            {
                                let mut target = target.clone();
                                target.extend(path_components);
                                path = target;
                                continue 'outer;
                            }
                            entry_stack.push(entry);
                            canonical_path = canonical_path.join(canonical_name);
                        } else {
                            return None;
                        }
                    }
                }
            }
            break;
        }

        if entry_stack.is_empty() {
            None
        } else {
            Some(canonical_path)
        }
    }

    fn try_entry(
        &mut self,
        target: &Path,
        follow_symlink: bool,
    ) -> Option<(&mut FakeFsEntry, PathBuf)> {
        let canonical_path = self.canonicalize(target, follow_symlink)?;

        let mut components = canonical_path
            .components()
            .skip_while(|component| matches!(component, Component::Prefix(_)));
        let Some(Component::RootDir) = components.next() else {
            panic!(
                "the path {:?} was not canonicalized properly {:?}",
                target, canonical_path
            )
        };

        let mut entry = &mut self.root;
        for component in components {
            match component {
                Component::Normal(name) => {
                    if let FakeFsEntry::Dir { entries, .. } = entry {
                        entry = entries.get_mut(name.to_str().unwrap())?;
                    } else {
                        return None;
                    }
                }
                _ => {
                    panic!(
                        "the path {:?} was not canonicalized properly {:?}",
                        target, canonical_path
                    )
                }
            }
        }

        Some((entry, canonical_path))
    }

    fn entry(&mut self, target: &Path) -> Result<&mut FakeFsEntry> {
        Ok(self
            .try_entry(target, true)
            .ok_or_else(|| {
                anyhow::anyhow!(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("not found: {target:?}")
                ))
            })?
            .0)
    }

    fn write_path<Fn, T>(&mut self, path: &Path, callback: Fn) -> Result<T>
    where
        Fn: FnOnce(btree_map::Entry<String, FakeFsEntry>) -> Result<T>,
    {
        let path = normalize_path(path);
        let filename = path.file_name().context("cannot overwrite the root")?;
        let parent_path = path.parent().unwrap();

        let entries = self.entry(parent_path)?.dir_entries(parent_path)?;
        let entry_count = entries.len();
        let result = callback(entries.entry(filename.to_str().unwrap().into()));
        if entries.len() != entry_count {
            self.mark_dir_modified(parent_path)?;
        }
        result
    }

    fn mark_dir_modified(&mut self, dir_path: &Path) -> Result<()> {
        let new_mtime = self.get_and_increment_mtime();
        if let FakeFsEntry::Dir { mtime, .. } = self.entry(dir_path)? {
            *mtime = new_mtime;
        }
        Ok(())
    }

    /// Returns the inode of the file that locking `path` locks, creating it if needed.
    fn lock_file_inode(&mut self, path: &Path) -> Result<u64> {
        if let Some((entry, _)) = self.try_entry(path, true) {
            return match entry {
                FakeFsEntry::File { inode, .. } => Ok(*inode),
                _ => anyhow::bail!("cannot lock {path:?}: not a file"),
            };
        }

        // Like opening one, locking a symlink whose target doesn't exist creates the target.
        let mut file_path = path.to_path_buf();
        while let Some((FakeFsEntry::Symlink { target }, symlink_path)) =
            self.try_entry(&file_path, false)
        {
            file_path = match symlink_path.parent() {
                Some(parent) => parent.join(target),
                None => target.clone(),
            };
        }
        // A `..` applies to the directory that the symlinks before it lead to, so the
        // directory is resolved through them rather than by normalizing the path.
        let file_name = file_path
            .file_name()
            .with_context(|| format!("cannot lock {path:?}: not a file"))?;
        let directory = file_path
            .parent()
            .and_then(|parent| self.canonicalize(parent, true))
            .with_context(|| format!("cannot lock {path:?}: its directory doesn't exist"))?;
        let file_path = directory.join(file_name);

        let inode = self.get_and_increment_inode();
        let mtime = self.get_and_increment_mtime();
        self.write_path(&file_path, |entry| match entry {
            btree_map::Entry::Vacant(entry) => {
                entry.insert(FakeFsEntry::File {
                    inode,
                    mtime,
                    len: 0,
                    content: Vec::new(),
                    git_dir_path: None,
                });
                Ok(())
            }
            btree_map::Entry::Occupied(_) => anyhow::bail!("cannot lock {path:?}: not a file"),
        })?;
        self.emit_event([(file_path, Some(PathEventKind::Created))]);
        Ok(inode)
    }

    /// Returns whether the lock was taken.
    fn try_lock_inode(&mut self, inode: u64, kind: FileLockKind) -> bool {
        let holders = self.file_locks.entry(inode).or_default();
        let conflicts = match kind {
            FileLockKind::Shared => holders.exclusive,
            FileLockKind::Exclusive => holders.exclusive || holders.shared > 0,
        };
        if conflicts {
            return false;
        }
        match kind {
            FileLockKind::Shared => holders.shared += 1,
            FileLockKind::Exclusive => holders.exclusive = true,
        }
        true
    }

    fn release_file_lock(&mut self, inode: u64, kind: FileLockKind) {
        if let std::collections::hash_map::Entry::Occupied(mut holders) =
            self.file_locks.entry(inode)
        {
            match kind {
                FileLockKind::Shared => {
                    holders.get_mut().shared = holders.get().shared.saturating_sub(1);
                }
                FileLockKind::Exclusive => holders.get_mut().exclusive = false,
            }
            if holders.get().shared == 0 && !holders.get().exclusive {
                holders.remove();
            }
        }
        for waiter in self.file_lock_waiters.drain(..) {
            // A waiter that stopped waiting has dropped its receiver.
            waiter.send(()).ok();
        }
    }

    fn emit_event<I, T>(&mut self, paths: I)
    where
        I: IntoIterator<Item = (T, Option<PathEventKind>)>,
        T: Into<PathBuf>,
    {
        self.buffered_events
            .extend(paths.into_iter().map(|(path, kind)| PathEvent {
                path: path.into(),
                kind,
            }));

        if !self.events_paused {
            self.flush_events(self.buffered_events.len());
        }
    }

    fn flush_events(&mut self, mut count: usize) {
        use notify::event::{CreateKind, Flag, ModifyKind, RemoveKind};

        count = count.min(self.buffered_events.len());
        let events = self.buffered_events.drain(0..count).collect::<Vec<_>>();
        let Some(event_sink) = &self.watches.event_sink else {
            return;
        };
        for event in events {
            let is_registered = self.watches.registered_paths.iter().any(|registered_path| {
                if self.case_sensitive {
                    fake_watch_covers(self.recursive_watches, registered_path, &event.path)
                } else {
                    let event_path = event.path.to_string_lossy().to_lowercase();
                    let registered_path = registered_path.to_string_lossy().to_lowercase();
                    fake_watch_covers(
                        self.recursive_watches,
                        Path::new(&registered_path),
                        Path::new(&event_path),
                    )
                }
            });
            if !is_registered {
                continue;
            }
            let notify_event = match event.kind {
                Some(PathEventKind::Created) => {
                    notify::Event::new(notify::EventKind::Create(CreateKind::Any))
                }
                Some(PathEventKind::Changed) => {
                    notify::Event::new(notify::EventKind::Modify(ModifyKind::Any))
                }
                Some(PathEventKind::Removed) => {
                    notify::Event::new(notify::EventKind::Remove(RemoveKind::Any))
                }
                Some(PathEventKind::Rescan) => {
                    notify::Event::new(notify::EventKind::Other).set_flag(Flag::Rescan)
                }
                None => notify::Event::new(notify::EventKind::Any),
            };
            event_sink(Ok(notify_event.add_path(event.path)));
        }
    }
}

/// Stands in for notify at the boundary the real watcher code talks to: the
/// fake filesystem's own mutations are the "kernel" events.
#[cfg(feature = "test-support")]
struct FakeWatchBackend {
    state: Arc<Mutex<FakeFsState>>,
}

#[cfg(feature = "test-support")]
impl fs_watcher::WatchBackend for FakeWatchBackend {
    fn watch(&mut self, path: &Path, _mode: notify::RecursiveMode) -> notify::Result<()> {
        let path = normalize_path(path);
        let mut state = self.state.try_lock().expect(
            "fake filesystem state is locked; this execution would have caused a test hang",
        );
        state
            .create_files_before_watch_add(&path)
            .map_err(|error| notify::Error::generic(&error.to_string()))?;
        state.watches.watch_calls.push(path.clone());
        state.watches.registered_paths.push(path);
        Ok(())
    }

    fn unwatch(&mut self, path: &Path) -> notify::Result<()> {
        let path = normalize_path(path);
        self.state
            .lock()
            .watches
            .registered_paths
            .retain(|registered_path| *registered_path != path);
        Ok(())
    }
}

#[cfg(feature = "test-support")]
pub static FS_DOT_GIT: std::sync::LazyLock<&'static OsStr> =
    std::sync::LazyLock::new(|| OsStr::new(".git"));

#[cfg(feature = "test-support")]
impl FakeFs {
    /// We need to use something large enough for Windows and Unix to consider this a new file.
    /// https://doc.rust-lang.org/nightly/std/time/struct.SystemTime.html#platform-specific-behavior
    const SYSTEMTIME_INTERVAL: Duration = Duration::from_nanos(100);

    pub fn new(executor: gpui::BackgroundExecutor) -> Arc<Self> {
        let state = Arc::new(Mutex::new(FakeFsState {
            root: FakeFsEntry::Dir {
                inode: 0,
                mtime: MTime(UNIX_EPOCH),
                len: 0,
                entries: Default::default(),
                git_repo_state: None,
            },
            next_mtime: UNIX_EPOCH + Self::SYSTEMTIME_INTERVAL,
            next_inode: 1,
            watch_roots: Vec::new(),
            watches: FakeWatches::default(),
            buffered_events: Vec::new(),
            events_paused: false,
            read_dir_call_count: 0,
            metadata_call_count: 0,
            read_dir_hooks: Default::default(),
            path_write_counts: Default::default(),
            job_event_subscribers: Arc::new(Mutex::new(Vec::new())),
            trash: Mutex::new(SlotMap::with_key()),
            remove_dir_errors: Default::default(),
            case_sensitive: true,
            recursive_watches: true,
            files_to_create_before_watch_add: Vec::new(),
            file_locks: Default::default(),
            file_lock_waiters: Vec::new(),
        }));
        let native_watcher = fs_watcher::OsWatcher::with_backend(
            fs_watcher::OsWatcherKind::Native,
            executor.clone(),
            Some(Box::new(FakeWatchBackend {
                state: state.clone(),
            })),
        );
        state.lock().watches.event_sink = Some(Box::new(native_watcher.event_sink()));
        let poll_watcher =
            fs_watcher::OsWatcher::new(fs_watcher::OsWatcherKind::Poll, executor.clone());

        Arc::new_cyclic(|this| Self {
            this: this.clone(),
            executor: executor.clone(),
            state,
            native_watcher,
            poll_watcher,
        })
    }

    /// Configures whether the fake filesystem reports as case-sensitive.
    pub fn set_case_sensitive(&self, case_sensitive: bool) {
        self.state.lock().case_sensitive = case_sensitive;
    }

    pub fn set_next_mtime(&self, next_mtime: SystemTime) {
        let mut state = self.state.lock();
        state.next_mtime = next_mtime;
    }

    pub fn get_and_increment_mtime(&self) -> MTime {
        let mut state = self.state.lock();
        state.get_and_increment_mtime()
    }

    /// Stamps `path` with `mtime` without reporting an event, as a coarse filesystem clock would.
    pub fn set_mtime(&self, path: impl AsRef<Path>, new_mtime: MTime) -> Result<()> {
        let mut state = self.state.lock();
        match state.entry(path.as_ref())? {
            FakeFsEntry::File { mtime, .. } | FakeFsEntry::Dir { mtime, .. } => *mtime = new_mtime,
            FakeFsEntry::Symlink { .. } => anyhow::bail!("cannot set the mtime of a symlink"),
        }
        Ok(())
    }

    pub async fn touch_path(&self, path: impl AsRef<Path>) {
        let mut state = self.state.lock();
        let path = path.as_ref();
        let new_mtime = state.get_and_increment_mtime();
        let new_inode = state.get_and_increment_inode();
        state
            .write_path(path, move |entry| {
                match entry {
                    btree_map::Entry::Vacant(e) => {
                        e.insert(FakeFsEntry::File {
                            inode: new_inode,
                            mtime: new_mtime,
                            content: Vec::new(),
                            len: 0,
                            git_dir_path: None,
                        });
                    }
                    btree_map::Entry::Occupied(mut e) => match &mut *e.get_mut() {
                        FakeFsEntry::File { mtime, .. } => *mtime = new_mtime,
                        FakeFsEntry::Dir { mtime, .. } => *mtime = new_mtime,
                        FakeFsEntry::Symlink { .. } => {}
                    },
                }
                Ok(())
            })
            .unwrap();
        state.emit_event([(path.to_path_buf(), Some(PathEventKind::Changed))]);
    }

    pub async fn insert_file(&self, path: impl AsRef<Path>, content: Vec<u8>) {
        self.write_file_internal(path, content, true).unwrap()
    }

    pub async fn insert_symlink(&self, path: impl AsRef<Path>, target: PathBuf) {
        let mut state = self.state.lock();
        let path = path.as_ref();
        let file = FakeFsEntry::Symlink { target };
        state
            .write_path(path.as_ref(), move |e| match e {
                btree_map::Entry::Vacant(e) => {
                    e.insert(file);
                    Ok(())
                }
                btree_map::Entry::Occupied(mut e) => {
                    *e.get_mut() = file;
                    Ok(())
                }
            })
            .unwrap();
        state.emit_event([(path, Some(PathEventKind::Created))]);
    }

    fn write_file_internal(
        &self,
        path: impl AsRef<Path>,
        new_content: Vec<u8>,
        recreate_inode: bool,
    ) -> Result<()> {
        fn inner(
            this: &FakeFs,
            path: &Path,
            new_content: Vec<u8>,
            recreate_inode: bool,
        ) -> Result<()> {
            let mut state = this.state.lock();
            let path_buf = path.to_path_buf();
            *state.path_write_counts.entry(path_buf).or_insert(0) += 1;
            let new_inode = state.get_and_increment_inode();
            let new_mtime = state.get_and_increment_mtime();
            let new_len = new_content.len() as u64;
            let mut kind = None;
            state.write_path(path, |entry| {
                match entry {
                    btree_map::Entry::Vacant(e) => {
                        kind = Some(PathEventKind::Created);
                        e.insert(FakeFsEntry::File {
                            inode: new_inode,
                            mtime: new_mtime,
                            len: new_len,
                            content: new_content,
                            git_dir_path: None,
                        });
                    }
                    btree_map::Entry::Occupied(mut e) => {
                        kind = Some(PathEventKind::Changed);
                        if let FakeFsEntry::File {
                            inode,
                            mtime,
                            len,
                            content,
                            ..
                        } = e.get_mut()
                        {
                            *mtime = new_mtime;
                            *content = new_content;
                            *len = new_len;
                            if recreate_inode {
                                *inode = new_inode;
                            }
                        } else {
                            anyhow::bail!("not a file")
                        }
                    }
                }
                Ok(())
            })?;
            state.emit_event([(path, kind)]);
            Ok(())
        }
        inner(self, path.as_ref(), new_content, recreate_inode)
    }

    pub fn read_file_sync(&self, path: impl AsRef<Path>) -> Result<Vec<u8>> {
        let path = path.as_ref();
        let path = normalize_path(path);
        let mut state = self.state.lock();
        let entry = state.entry(&path)?;
        entry.file_content(&path).cloned()
    }

    async fn load_internal(&self, path: impl AsRef<Path>) -> Result<Vec<u8>> {
        let path = path.as_ref();
        let path = normalize_path(path);
        self.simulate_random_delay().await;
        let mut state = self.state.lock();
        let entry = state.entry(&path)?;
        entry.file_content(&path).cloned()
    }

    pub fn pause_events(&self) {
        self.state.lock().events_paused = true;
    }

    pub fn unpause_events_and_flush(&self) {
        self.state.lock().events_paused = false;
        self.flush_events(usize::MAX);
    }

    pub fn buffered_event_count(&self) -> usize {
        self.state.lock().buffered_events.len()
    }

    pub fn clear_buffered_events(&self) {
        self.state.lock().buffered_events.clear();
    }

    /// Simulates the kernel's watch queue overflowing: all buffered
    /// (undelivered) events are lost, and the watcher reports only a single
    /// `Rescan` event for `root`, mirroring how the native backends report
    /// lost sync (FSEvents `kFSEventStreamEventFlagMustScanSubDirs`, inotify
    /// `IN_Q_OVERFLOW`, Windows `ERROR_NOTIFY_ENUM_DIR`).
    ///
    /// Note that the fake file system's state is unaffected; like a real
    /// overflow, only the notifications are lost, not the changes themselves.
    pub fn simulate_watcher_overflow(&self, root: impl Into<PathBuf>) {
        let mut state = self.state.lock();
        state.buffered_events.clear();
        state.emit_event([(root, Some(PathEventKind::Rescan))]);
    }

    pub fn create_file_before_next_watch_add(
        &self,
        watch_path: impl AsRef<Path>,
        path: impl AsRef<Path>,
    ) {
        self.state.lock().files_to_create_before_watch_add.push((
            normalize_path(watch_path.as_ref()),
            normalize_path(path.as_ref()),
        ));
    }

    /// Every path the watcher backend has been asked to watch, in order,
    /// including paths that were later unwatched.
    pub fn watch_calls(&self) -> Vec<PathBuf> {
        self.state.lock().watches.watch_calls.clone()
    }

    /// The paths the watcher backend is watching right now.
    pub fn registered_watch_paths(&self) -> Vec<PathBuf> {
        self.state.lock().watches.registered_paths.clone()
    }

    /// Deliver events only for a watched path itself and its direct children,
    /// matching inotify on Linux.
    pub fn set_non_recursive_watches(&self) {
        self.state.lock().recursive_watches = false;
        self.native_watcher.set_non_recursive();
    }
    /// Runs once, immediately before the next `read_dir` resolves `path`.
    pub fn before_read_dir(&self, path: impl AsRef<Path>, hook: BoxFuture<'static, ()>) {
        self.state
            .lock()
            .read_dir_hooks
            .insert(normalize_path(path.as_ref()), hook);
    }

    pub fn flush_events(&self, count: usize) {
        self.state.lock().flush_events(count);
    }

    pub(crate) fn entry(&self, target: &Path) -> Result<FakeFsEntry> {
        self.state.lock().entry(target).cloned()
    }

    pub(crate) fn insert_entry(&self, target: &Path, new_entry: FakeFsEntry) -> Result<()> {
        let mut state = self.state.lock();
        state.write_path(target, |entry| {
            match entry {
                btree_map::Entry::Vacant(vacant_entry) => {
                    vacant_entry.insert(new_entry);
                }
                btree_map::Entry::Occupied(mut occupied_entry) => {
                    occupied_entry.insert(new_entry);
                }
            }
            Ok(())
        })
    }

    #[must_use]
    pub fn insert_tree<'a>(
        &'a self,
        path: impl 'a + AsRef<Path> + Send,
        tree: serde_json::Value,
    ) -> futures::future::BoxFuture<'a, ()> {
        use futures::FutureExt as _;
        use serde_json::Value::*;

        fn inner<'a>(
            this: &'a FakeFs,
            path: Arc<Path>,
            tree: serde_json::Value,
        ) -> futures::future::BoxFuture<'a, ()> {
            async move {
                match tree {
                    Object(map) => {
                        this.create_dir(&path).await.unwrap();
                        for (name, contents) in map {
                            let mut path = PathBuf::from(path.as_ref());
                            path.push(name);
                            this.insert_tree(&path, contents).await;
                        }
                    }
                    Null => {
                        this.create_dir(&path).await.unwrap();
                    }
                    String(contents) => {
                        this.insert_file(&path, contents.into_bytes()).await;
                    }
                    _ => {
                        panic!("JSON object must contain only objects, strings, or null");
                    }
                }
            }
            .boxed()
        }
        inner(self, Arc::from(path.as_ref()), tree)
    }

    pub fn insert_tree_from_real_fs<'a>(
        &'a self,
        path: impl 'a + AsRef<Path> + Send,
        src_path: impl 'a + AsRef<Path> + Send,
    ) -> futures::future::BoxFuture<'a, ()> {
        use futures::FutureExt as _;

        async move {
            let path = path.as_ref();
            if std::fs::metadata(&src_path).unwrap().is_file() {
                let contents = std::fs::read(src_path).unwrap();
                self.insert_file(path, contents).await;
            } else {
                self.create_dir(path).await.unwrap();
                for entry in std::fs::read_dir(&src_path).unwrap() {
                    let entry = entry.unwrap();
                    self.insert_tree_from_real_fs(path.join(entry.file_name()), entry.path())
                        .await;
                }
            }
        }
        .boxed()
    }

    pub fn with_git_state_and_paths<T, F>(
        &self,
        dot_git: &Path,
        emit_git_event: bool,
        f: F,
    ) -> Result<T>
    where
        F: FnOnce(&mut FakeGitRepositoryState, &Path, &Path) -> T,
    {
        let mut state = self.state.lock();
        let entry = state.entry(dot_git).context("open .git")?;

        if let FakeFsEntry::Dir { git_repo_state, .. } = entry {
            let repo_state = git_repo_state.get_or_insert_with(|| {
                log::debug!("insert git state for {dot_git:?}");
                Arc::new(Mutex::new(FakeGitRepositoryState::new()))
            });
            let mut repo_state = repo_state.lock();

            let result = f(&mut repo_state, dot_git, dot_git);

            drop(repo_state);
            if emit_git_event {
                state.emit_event([(
                    dot_git.join("fake_git_repo_event"),
                    Some(PathEventKind::Changed),
                )]);
            }

            Ok(result)
        } else if let FakeFsEntry::File {
            content,
            git_dir_path,
            ..
        } = &mut *entry
        {
            let path = match git_dir_path {
                Some(path) => path,
                None => {
                    let path = std::str::from_utf8(content)
                        .ok()
                        .and_then(|content| content.strip_prefix("gitdir:"))
                        .context("not a valid gitfile")?
                        .trim();
                    git_dir_path.insert(normalize_path(&dot_git.parent().unwrap().join(path)))
                }
            }
            .clone();
            let Some((git_dir_entry, canonical_path)) = state.try_entry(&path, true) else {
                anyhow::bail!("pointed-to git dir {path:?} not found")
            };
            let FakeFsEntry::Dir {
                git_repo_state,
                entries,
                ..
            } = git_dir_entry
            else {
                anyhow::bail!("gitfile points to a non-directory")
            };
            let common_dir = if let Some(child) = entries.get("commondir") {
                let raw = std::str::from_utf8(child.file_content("commondir".as_ref())?)
                    .context("commondir content")?
                    .trim();
                let raw_path = Path::new(raw);
                if raw_path.is_relative() {
                    normalize_path(&canonical_path.join(raw_path))
                } else {
                    raw_path.to_owned()
                }
            } else {
                canonical_path.clone()
            };
            let repo_state = git_repo_state
                .get_or_insert_with(|| Arc::new(Mutex::new(FakeGitRepositoryState::new())));
            let mut repo_state = repo_state.lock();

            let result = f(&mut repo_state, &canonical_path, &common_dir);

            if emit_git_event {
                drop(repo_state);
                state.emit_event([(
                    canonical_path.join("fake_git_repo_event"),
                    Some(PathEventKind::Changed),
                )]);
            }

            Ok(result)
        } else {
            anyhow::bail!("not a valid git repository");
        }
    }

    pub fn with_git_state<T, F>(&self, dot_git: &Path, emit_git_event: bool, f: F) -> Result<T>
    where
        F: FnOnce(&mut FakeGitRepositoryState) -> T,
    {
        self.with_git_state_and_paths(dot_git, emit_git_event, |state, _, _| f(state))
    }

    pub fn set_branch_name(&self, dot_git: &Path, branch: Option<impl Into<String>>) {
        self.with_git_state(dot_git, true, |state| {
            let branch = branch.map(Into::into);
            state.branches.extend(branch.clone());
            state.current_branch_name = branch
        })
        .unwrap();
    }

    pub fn set_remote_for_repo(
        &self,
        dot_git: &Path,
        name: impl Into<String>,
        url: impl Into<String>,
    ) {
        self.with_git_state(dot_git, true, |state| {
            state.remotes.insert(name.into(), url.into());
        })
        .unwrap();
    }

    pub fn set_remote_default_branch_for_repo(
        &self,
        dot_git: &Path,
        remote: impl Into<String>,
        branch: impl Into<String>,
    ) {
        self.with_git_state(dot_git, true, |state| {
            state
                .remote_default_branches
                .insert(remote.into(), branch.into());
        })
        .unwrap();
    }

    pub fn insert_branches(&self, dot_git: &Path, branches: &[&str]) {
        self.with_git_state(dot_git, true, |state| {
            if let Some(first) = branches.first()
                && state.current_branch_name.is_none()
            {
                state.current_branch_name = Some(first.to_string())
            }
            state
                .branches
                .extend(branches.iter().map(ToString::to_string));
        })
        .unwrap();
    }

    pub async fn add_linked_worktree_for_repo(
        &self,
        dot_git: &Path,
        emit_git_event: bool,
        worktree: Worktree,
    ) {
        let ref_name = worktree
            .ref_name
            .as_ref()
            .expect("linked worktree must have a ref_name");
        let branch_name = ref_name.trim_prefix("refs/heads/");

        // Create ref in git state.
        self.with_git_state(dot_git, false, |state| {
            state
                .refs
                .insert(ref_name.to_string(), worktree.sha.to_string());
        })
        .unwrap();

        // Create .git/worktrees/<name>/ directory with HEAD, commondir, and gitdir.
        let worktrees_entry_dir = dot_git.join("worktrees").join(branch_name);
        self.create_dir(&worktrees_entry_dir).await.unwrap();

        self.write_file_internal(
            worktrees_entry_dir.join("HEAD"),
            format!("ref: {ref_name}").into_bytes(),
            false,
        )
        .unwrap();

        self.write_file_internal(
            worktrees_entry_dir.join("commondir"),
            dot_git.to_string_lossy().into_owned().into_bytes(),
            false,
        )
        .unwrap();

        let worktree_dot_git = worktree.path.join(".git");
        self.write_file_internal(
            worktrees_entry_dir.join("gitdir"),
            worktree_dot_git.to_string_lossy().into_owned().into_bytes(),
            false,
        )
        .unwrap();

        // Create the worktree checkout directory with a .git file pointing back.
        self.create_dir(&worktree.path).await.unwrap();

        self.write_file_internal(
            &worktree_dot_git,
            format!("gitdir: {}", worktrees_entry_dir.display()).into_bytes(),
            false,
        )
        .unwrap();

        if emit_git_event {
            self.with_git_state(dot_git, true, |_| {}).unwrap();
        }
    }

    pub async fn remove_worktree_for_repo(
        &self,
        dot_git: &Path,
        emit_git_event: bool,
        ref_name: &str,
    ) {
        let branch_name = ref_name.trim_prefix("refs/heads/");
        let worktrees_entry_dir = dot_git.join("worktrees").join(branch_name);

        // Read gitdir to find the worktree checkout path.
        let gitdir_content = self
            .load_internal(worktrees_entry_dir.join("gitdir"))
            .await
            .unwrap();
        let gitdir_str = String::from_utf8(gitdir_content).unwrap();
        let worktree_path = PathBuf::from(gitdir_str.trim())
            .parent()
            .map(PathBuf::from)
            .unwrap_or_default();

        // Remove the worktree checkout directory.
        self.remove_dir(
            &worktree_path,
            RemoveOptions {
                recursive: true,
                ignore_if_not_exists: true,
            },
        )
        .await
        .unwrap();

        // Remove the .git/worktrees/<name>/ directory.
        self.remove_dir(
            &worktrees_entry_dir,
            RemoveOptions {
                recursive: true,
                ignore_if_not_exists: false,
            },
        )
        .await
        .unwrap();

        if emit_git_event {
            self.with_git_state(dot_git, true, |_| {}).unwrap();
        }
    }

    pub fn set_unmerged_paths_for_repo(
        &self,
        dot_git: &Path,
        unmerged_state: &[(RepoPath, UnmergedStatus)],
    ) {
        self.with_git_state(dot_git, true, |state| {
            state.unmerged_paths.clear();
            state.unmerged_paths.extend(
                unmerged_state
                    .iter()
                    .map(|(path, content)| (path.clone(), *content)),
            );
        })
        .unwrap();
    }

    pub fn set_index_for_repo(&self, dot_git: &Path, index_state: &[(&str, String)]) {
        self.with_git_state(dot_git, true, |state| {
            state.index_contents.clear();
            state.index_contents.extend(
                index_state
                    .iter()
                    .map(|(path, content)| (repo_path(path), content.as_bytes().to_vec())),
            );
        })
        .unwrap();
    }

    pub fn set_head_for_repo(
        &self,
        dot_git: &Path,
        head_state: &[(&str, String)],
        sha: impl Into<String>,
    ) {
        self.with_git_state(dot_git, true, |state| {
            state.head_contents.clear();
            state.head_contents.extend(
                head_state
                    .iter()
                    .map(|(path, content)| (repo_path(path), content.as_bytes().to_vec())),
            );
            state.refs.insert("HEAD".into(), sha.into());
        })
        .unwrap();
    }

    pub fn set_head_and_index_for_repo(&self, dot_git: &Path, contents_by_path: &[(&str, String)]) {
        self.with_git_state(dot_git, true, |state| {
            state.head_contents.clear();
            state.head_contents.extend(
                contents_by_path
                    .iter()
                    .map(|(path, contents)| (repo_path(path), contents.as_bytes().to_vec())),
            );
            state.index_contents = state.head_contents.clone();
        })
        .unwrap();
    }

    pub fn set_merge_base_content_for_repo(
        &self,
        dot_git: &Path,
        contents_by_path: &[(&str, String)],
    ) -> Vec<git::Oid> {
        self.with_git_state(dot_git, true, |state| {
            use git::Oid;

            state.merge_base_contents.clear();
            let mut assigned = Vec::with_capacity(contents_by_path.len());
            for (index, (path, content)) in contents_by_path.iter().enumerate() {
                let mut bytes = [0u8; 20];
                bytes[..4].copy_from_slice(&((index as u32) + 1).to_be_bytes());
                let oid = Oid::from_bytes(&bytes).unwrap();
                state.merge_base_contents.insert(repo_path(path), oid);
                state.oids.insert(oid, content.as_bytes().to_vec());
                assigned.push(oid);
            }
            assigned
        })
        .unwrap()
    }

    pub fn set_merge_base_mode_changes_for_repo(&self, dot_git: &Path, paths: &[&str]) {
        self.with_git_state(dot_git, true, |state| {
            state.merge_base_mode_changes = paths.iter().map(|path| repo_path(path)).collect();
        })
        .unwrap();
    }

    pub fn load_revisions_calls_for_repo(&self, dot_git: &Path) -> Vec<Vec<String>> {
        self.with_git_state(dot_git, false, |state| state.load_revisions_calls.clone())
            .unwrap()
    }

    pub fn fail_load_revisions_for_path(&self, dot_git: &Path, path: &str) {
        self.with_git_state(dot_git, false, |state| {
            state.simulated_load_revisions_error_path = Some(path.to_owned());
        })
        .unwrap();
    }

    pub fn install_blob_read_gate_for_repo(&self, dot_git: &Path) -> FakeBlobReadGate {
        let gate = FakeBlobReadGate::default();
        self.with_git_state(dot_git, false, |state| {
            state.blob_read_gate = Some(gate.clone());
        })
        .unwrap();
        gate
    }

    pub fn set_blame_for_repo(&self, dot_git: &Path, blames: Vec<(RepoPath, git::blame::Blame)>) {
        self.with_git_state(dot_git, true, |state| {
            state.blames.clear();
            state.blames.extend(blames);
        })
        .unwrap();
    }

    pub fn set_graph_commits(&self, dot_git: &Path, commits: Vec<Arc<InitialGraphCommitData>>) {
        self.with_git_state(dot_git, true, |state| {
            state.graph_commits = commits;
        })
        .unwrap();
    }

    pub fn set_graph_error(&self, dot_git: &Path, error: Option<String>) {
        self.with_git_state(dot_git, true, |state| {
            state.simulated_graph_error = error;
        })
        .unwrap();
    }

    pub fn set_commit_data(
        &self,
        dot_git: &Path,
        commit_data: impl IntoIterator<Item = (CommitData, bool)>,
    ) {
        self.with_git_state(dot_git, true, |state| {
            state.commit_data = commit_data
                .into_iter()
                .map(|(data, should_fail)| {
                    (
                        data.sha,
                        if should_fail {
                            FakeCommitDataEntry::Fail(data)
                        } else {
                            FakeCommitDataEntry::Success(data)
                        },
                    )
                })
                .collect();
        })
        .unwrap();
    }

    /// Put the given git repository into a state with the given status,
    /// by mutating the head, index, and unmerged state.
    pub fn set_status_for_repo(&self, dot_git: &Path, statuses: &[(&str, FileStatus)]) {
        let workdir_path = dot_git.parent().unwrap();
        let workdir_contents = self.files_with_contents(workdir_path);
        self.with_git_state(dot_git, true, |state| {
            state.index_contents.clear();
            state.head_contents.clear();
            state.unmerged_paths.clear();
            for (path, content) in workdir_contents {
                use util::{paths::PathStyle, rel_path::RelPath};

                let repo_path = RelPath::new(path.strip_prefix(&workdir_path).unwrap(), PathStyle::local()).unwrap();
                let repo_path = RepoPath::from_rel_path(&repo_path);
                let status = statuses
                    .iter()
                    .find_map(|(p, status)| (*p == repo_path.as_unix_str()).then_some(status));
                let mut content = String::from_utf8_lossy(&content).to_string();

                let mut index_content = None;
                let mut head_content = None;
                match status {
                    None => {
                        index_content = Some(content.clone());
                        head_content = Some(content);
                    }
                    Some(FileStatus::Untracked | FileStatus::Ignored) => {}
                    Some(FileStatus::Unmerged(unmerged_status)) => {
                        state
                            .unmerged_paths
                            .insert(repo_path.clone(), *unmerged_status);
                        content.push_str(" (unmerged)");
                        index_content = Some(content.clone());
                        head_content = Some(content);
                    }
                    Some(FileStatus::Tracked(TrackedStatus {
                        index_status,
                        worktree_status,
                    })) => {
                        match worktree_status {
                            StatusCode::Modified => {
                                let mut content = content.clone();
                                content.push_str(" (modified in working copy)");
                                index_content = Some(content);
                            }
                            StatusCode::TypeChanged | StatusCode::Unmodified => {
                                index_content = Some(content.clone());
                            }
                            StatusCode::Added => {}
                            StatusCode::Deleted | StatusCode::Renamed | StatusCode::Copied => {
                                panic!("cannot create these statuses for an existing file");
                            }
                        };
                        match index_status {
                            StatusCode::Modified => {
                                let mut content = index_content.clone().expect(
                                    "file cannot be both modified in index and created in working copy",
                                );
                                content.push_str(" (modified in index)");
                                head_content = Some(content);
                            }
                            StatusCode::TypeChanged | StatusCode::Unmodified => {
                                head_content = Some(index_content.clone().expect("file cannot be both unmodified in index and created in working copy"));
                            }
                            StatusCode::Added => {}
                            StatusCode::Deleted  => {
                                head_content = Some("".into());
                            }
                            StatusCode::Renamed | StatusCode::Copied => {
                                panic!("cannot create these statuses for an existing file");
                            }
                        };
                    }
                };

                if let Some(content) = index_content {
                    state
                        .index_contents
                        .insert(repo_path.clone(), content.into_bytes());
                }
                if let Some(content) = head_content {
                    state
                        .head_contents
                        .insert(repo_path.clone(), content.into_bytes());
                }
            }
        }).unwrap();
    }

    pub fn set_error_message_for_index_write(&self, dot_git: &Path, message: Option<String>) {
        self.with_git_state(dot_git, true, |state| {
            state.simulated_index_write_error_message = message;
        })
        .unwrap();
    }

    /// Makes subsequent `remove_dir` calls for `path` fail with `message`.
    pub fn set_remove_dir_error(&self, path: impl AsRef<Path>, message: String) {
        self.state
            .lock()
            .remove_dir_errors
            .insert(Self::remove_dir_error_key(path.as_ref()), message);
    }

    pub fn clear_remove_dir_error(&self, path: impl AsRef<Path>) {
        self.state
            .lock()
            .remove_dir_errors
            .remove(&Self::remove_dir_error_key(path.as_ref()));
    }

    /// Entry resolution in `try_entry` ignores drive prefixes, so the error
    /// injection map must too.
    /// Otherwise, on Windows, a key like `C:\workspace\dir` would never match a
    /// lookup for `\workspace\dir`.
    fn remove_dir_error_key(path: &Path) -> PathBuf {
        normalize_path(path)
            .components()
            .skip_while(|component| matches!(component, Component::Prefix(_)))
            .collect()
    }

    pub fn paths(&self, include_dot_git: bool) -> Vec<PathBuf> {
        let mut result = Vec::new();
        let mut queue = collections::VecDeque::new();
        let state = &*self.state.lock();
        queue.push_back((PathBuf::from(util::path!("/")), &state.root));
        while let Some((path, entry)) = queue.pop_front() {
            if let FakeFsEntry::Dir { entries, .. } = entry {
                for (name, entry) in entries {
                    queue.push_back((path.join(name), entry));
                }
            }
            if include_dot_git
                || !path
                    .components()
                    .any(|component| component.as_os_str() == *FS_DOT_GIT)
            {
                result.push(path);
            }
        }
        result
    }

    pub fn directories(&self, include_dot_git: bool) -> Vec<PathBuf> {
        let mut result = Vec::new();
        let mut queue = collections::VecDeque::new();
        let state = &*self.state.lock();
        queue.push_back((PathBuf::from(util::path!("/")), &state.root));
        while let Some((path, entry)) = queue.pop_front() {
            if let FakeFsEntry::Dir { entries, .. } = entry {
                for (name, entry) in entries {
                    queue.push_back((path.join(name), entry));
                }
                if include_dot_git
                    || !path
                        .components()
                        .any(|component| component.as_os_str() == *FS_DOT_GIT)
                {
                    result.push(path);
                }
            }
        }
        result
    }

    pub fn files(&self) -> Vec<PathBuf> {
        let mut result = Vec::new();
        let mut queue = collections::VecDeque::new();
        let state = &*self.state.lock();
        queue.push_back((PathBuf::from(util::path!("/")), &state.root));
        while let Some((path, entry)) = queue.pop_front() {
            match entry {
                FakeFsEntry::File { .. } => result.push(path),
                FakeFsEntry::Dir { entries, .. } => {
                    for (name, entry) in entries {
                        queue.push_back((path.join(name), entry));
                    }
                }
                FakeFsEntry::Symlink { .. } => {}
            }
        }
        result
    }

    pub fn files_with_contents(&self, prefix: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut result = Vec::new();
        let mut queue = collections::VecDeque::new();
        let state = &*self.state.lock();
        queue.push_back((PathBuf::from(util::path!("/")), &state.root));
        while let Some((path, entry)) = queue.pop_front() {
            match entry {
                FakeFsEntry::File { content, .. } => {
                    if path.starts_with(prefix) {
                        result.push((path, content.clone()));
                    }
                }
                FakeFsEntry::Dir { entries, .. } => {
                    for (name, entry) in entries {
                        queue.push_back((path.join(name), entry));
                    }
                }
                FakeFsEntry::Symlink { .. } => {}
            }
        }
        result
    }

    /// How many `read_dir` calls have been issued.
    pub fn read_dir_call_count(&self) -> usize {
        self.state.lock().read_dir_call_count
    }

    /// The roots passed to `Fs::watch` whose watchers are still alive.
    pub fn watched_paths(&self) -> Vec<PathBuf> {
        let state = self.state.lock();
        state
            .watch_roots
            .iter()
            .filter_map(|(path, watcher)| (watcher.strong_count() > 0).then_some(path.clone()))
            .collect()
    }

    /// How many `metadata` calls have been issued.
    pub fn metadata_call_count(&self) -> usize {
        self.state.lock().metadata_call_count
    }

    /// How many write operations have been issued for a specific path.
    pub fn write_count_for_path(&self, path: impl AsRef<Path>) -> usize {
        let path = path.as_ref().to_path_buf();
        self.state
            .lock()
            .path_write_counts
            .get(&path)
            .copied()
            .unwrap_or(0)
    }

    pub fn emit_fs_event(&self, path: impl Into<PathBuf>, event: Option<PathEventKind>) {
        self.state.lock().emit_event(std::iter::once((path, event)));
    }

    fn simulate_random_delay(&self) -> impl futures::Future<Output = ()> {
        self.executor.simulate_random_delay()
    }

    fn held_file_lock(&self, inode: u64, kind: FileLockKind) -> FileLock {
        FileLock::new(FakeFileLock {
            state: self.state.clone(),
            inode,
            kind,
        })
    }

    async fn remove_dir_inner(
        &self,
        path: &Path,
        options: RemoveOptions,
    ) -> Result<Option<FakeFsEntry>> {
        self.simulate_random_delay().await;

        let path = normalize_path(path);
        if let Some(message) = self
            .state
            .lock()
            .remove_dir_errors
            .get(&Self::remove_dir_error_key(&path))
        {
            anyhow::bail!("{message}");
        }
        let parent_path = path.parent().context("cannot remove the root")?;
        let base_name = path.file_name().context("cannot remove the root")?;

        let mut state = self.state.lock();
        let parent_entry = state.entry(parent_path)?;
        let entry = parent_entry
            .dir_entries(parent_path)?
            .entry(base_name.to_str().unwrap().into());

        let removed = match entry {
            btree_map::Entry::Vacant(_) => {
                if !options.ignore_if_not_exists {
                    anyhow::bail!("{path:?} does not exist");
                }

                None
            }
            btree_map::Entry::Occupied(mut entry) => {
                {
                    let children = entry.get_mut().dir_entries(&path)?;
                    if !options.recursive && !children.is_empty() {
                        anyhow::bail!("{path:?} is not empty");
                    }
                }

                Some(entry.remove())
            }
        };

        if removed.is_some() {
            state.mark_dir_modified(parent_path)?;
        }
        state.emit_event([(path, Some(PathEventKind::Removed))]);
        Ok(removed)
    }

    async fn remove_file_inner(
        &self,
        path: &Path,
        options: RemoveOptions,
    ) -> Result<Option<FakeFsEntry>> {
        self.simulate_random_delay().await;

        let path = normalize_path(path);
        let parent_path = path.parent().context("cannot remove the root")?;
        let base_name = path.file_name().unwrap();
        let mut state = self.state.lock();
        let parent_entry = state.entry(parent_path)?;
        let entry = parent_entry
            .dir_entries(parent_path)?
            .entry(base_name.to_str().unwrap().into());
        let removed = match entry {
            btree_map::Entry::Vacant(_) => {
                if !options.ignore_if_not_exists {
                    anyhow::bail!("{path:?} does not exist");
                }

                None
            }
            btree_map::Entry::Occupied(entry) => {
                // Like `unlink`, removing a symlink removes the link itself.
                if let entry = entry.get()
                    && !entry.is_symlink()
                {
                    entry.file_content(&path)?;
                }
                Some(entry.remove())
            }
        };

        if removed.is_some() {
            state.mark_dir_modified(parent_path)?;
        }
        state.emit_event([(path, Some(PathEventKind::Removed))]);
        Ok(removed)
    }

    pub fn trashed_paths(&self) -> Vec<PathBuf> {
        self.state
            .lock()
            .trash
            .lock()
            .values()
            .map(|(trashed_entry, _fake_entry)| {
                PathBuf::new()
                    .join(trashed_entry.original_parent.clone())
                    .join(trashed_entry.name.clone())
            })
            .collect::<Vec<PathBuf>>()
    }
}

#[cfg(feature = "test-support")]
impl FakeFsEntry {
    fn is_file(&self) -> bool {
        matches!(self, Self::File { .. })
    }

    fn is_symlink(&self) -> bool {
        matches!(self, Self::Symlink { .. })
    }

    fn file_content(&self, path: &Path) -> Result<&Vec<u8>> {
        if let Self::File { content, .. } = self {
            Ok(content)
        } else {
            anyhow::bail!("not a file: {path:?}");
        }
    }

    fn dir_entries(&mut self, path: &Path) -> Result<&mut BTreeMap<String, FakeFsEntry>> {
        if let Self::Dir { entries, .. } = self {
            Ok(entries)
        } else {
            anyhow::bail!("not a directory: {path:?}");
        }
    }
}

#[cfg(feature = "test-support")]
#[derive(Debug)]
struct FakeHandle {
    inode: u64,
}

#[cfg(feature = "test-support")]
impl FileHandle for FakeHandle {
    fn current_path(&self, fs: &Arc<dyn Fs>) -> Result<PathBuf> {
        let fs = fs.as_fake();
        let state = fs.state.lock();
        let mut queue = collections::VecDeque::new();
        queue.push_back((PathBuf::from(util::path!("/")), &state.root));
        while let Some((path, entry)) = queue.pop_front() {
            match entry {
                FakeFsEntry::File { inode, .. } | FakeFsEntry::Dir { inode, .. }
                    if *inode == self.inode =>
                {
                    return Ok(path);
                }
                FakeFsEntry::Dir { entries, .. } => {
                    for (name, entry) in entries {
                        queue.push_back((path.join(name), entry));
                    }
                }
                _ => {}
            }
        }
        anyhow::bail!("fake fd target not found")
    }
}

#[cfg(feature = "test-support")]
#[async_trait::async_trait]
impl Fs for FakeFs {
    async fn create_dir(&self, path: &Path) -> Result<()> {
        self.simulate_random_delay().await;

        let mut created_dirs = Vec::new();
        let mut cur_path = PathBuf::new();
        for component in path.components() {
            let should_skip = matches!(component, Component::Prefix(..) | Component::RootDir);
            cur_path.push(component);
            if should_skip {
                continue;
            }
            let mut state = self.state.lock();

            let inode = state.get_and_increment_inode();
            let mtime = state.get_and_increment_mtime();
            state.write_path(&cur_path, |entry| {
                entry.or_insert_with(|| {
                    created_dirs.push((cur_path.clone(), Some(PathEventKind::Created)));
                    FakeFsEntry::Dir {
                        inode,
                        mtime,
                        len: 0,
                        entries: Default::default(),
                        git_repo_state: None,
                    }
                });
                Ok(())
            })?
        }

        self.state.lock().emit_event(created_dirs);
        Ok(())
    }

    async fn create_file(&self, path: &Path, options: CreateOptions) -> Result<()> {
        self.simulate_random_delay().await;
        let mut state = self.state.lock();
        let inode = state.get_and_increment_inode();
        let mtime = state.get_and_increment_mtime();
        let mut file = FakeFsEntry::File {
            inode,
            mtime,
            len: 0,
            content: Vec::new(),
            git_dir_path: None,
        };
        let mut kind = Some(PathEventKind::Created);
        state.write_path(path, |entry| {
            match entry {
                btree_map::Entry::Occupied(mut e) => {
                    if options.overwrite {
                        kind = Some(PathEventKind::Changed);
                        // Truncating a file keeps its inode, and with it the locks on it.
                        if let (
                            FakeFsEntry::File { inode, .. },
                            FakeFsEntry::File {
                                inode: existing_inode,
                                ..
                            },
                        ) = (&mut file, e.get())
                        {
                            *inode = *existing_inode;
                        }
                        *e.get_mut() = file;
                    } else if !options.ignore_if_exists {
                        anyhow::bail!("path already exists: {path:?}");
                    }
                }
                btree_map::Entry::Vacant(e) => {
                    e.insert(file);
                }
            }
            Ok(())
        })?;
        state.emit_event([(path, kind)]);
        Ok(())
    }

    async fn create_symlink(&self, path: &Path, target: PathBuf) -> Result<()> {
        let mut state = self.state.lock();
        let file = FakeFsEntry::Symlink { target };
        state
            .write_path(path.as_ref(), move |e| match e {
                btree_map::Entry::Vacant(e) => {
                    e.insert(file);
                    Ok(())
                }
                btree_map::Entry::Occupied(mut e) => {
                    *e.get_mut() = file;
                    Ok(())
                }
            })
            .unwrap();
        state.emit_event([(path, Some(PathEventKind::Created))]);

        Ok(())
    }

    async fn create_file_with(
        &self,
        path: &Path,
        mut content: Pin<&mut (dyn AsyncRead + Send)>,
    ) -> Result<()> {
        let mut bytes = Vec::new();
        content.read_to_end(&mut bytes).await?;
        self.write_file_internal(path, bytes, true)?;
        Ok(())
    }

    async fn extract_tar_file(
        &self,
        path: &Path,
        content: Archive<Pin<&mut (dyn AsyncRead + Send)>>,
    ) -> Result<()> {
        let mut entries = content.entries()?;
        while let Some(entry) = entries.next().await {
            let mut entry = entry?;
            if entry.header().entry_type().is_file() {
                let path = path.join(entry.path()?.as_ref());
                let mut bytes = Vec::new();
                entry.read_to_end(&mut bytes).await?;
                self.create_dir(path.parent().unwrap()).await?;
                self.write_file_internal(&path, bytes, true)?;
            }
        }
        Ok(())
    }

    async fn rename(&self, old_path: &Path, new_path: &Path, options: RenameOptions) -> Result<()> {
        self.simulate_random_delay().await;

        let old_path = normalize_path(old_path);
        let new_path = normalize_path(new_path);

        if options.create_parents {
            if let Some(parent) = new_path.parent() {
                self.create_dir(parent).await?;
            }
        }

        let mut state = self.state.lock();
        let moved_entry = state.write_path(&old_path, |e| {
            if let btree_map::Entry::Occupied(e) = e {
                Ok(e.get().clone())
            } else {
                anyhow::bail!("path does not exist: {old_path:?}")
            }
        })?;

        // POSIX `rename` succeeds without doing anything when both names resolve
        // to the same file. Falling through would assign the entry onto itself
        // and then remove it, destroying the file. The lookup above has already
        // reported a missing source, so only an existing one reaches here.
        if old_path == new_path {
            return Ok(());
        }

        let mut moved = true;
        state.write_path(&new_path, |e| {
            match e {
                btree_map::Entry::Occupied(mut e) => {
                    if options.overwrite {
                        *e.get_mut() = moved_entry;
                    } else if options.ignore_if_exists {
                        // `RealFs` reports success without moving anything here,
                        // leaving the source in place. Removing it instead would
                        // destroy a file the caller still expects to find.
                        moved = false;
                    } else {
                        return Err(io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            format!("path already exists: {new_path:?}"),
                        )
                        .into());
                    }
                }
                btree_map::Entry::Vacant(e) => {
                    e.insert(moved_entry);
                }
            }
            Ok(())
        })?;

        if !moved {
            return Ok(());
        }

        state
            .write_path(&old_path, |e| {
                if let btree_map::Entry::Occupied(e) = e {
                    Ok(e.remove())
                } else {
                    unreachable!()
                }
            })
            .unwrap();

        state.emit_event([
            (old_path, Some(PathEventKind::Removed)),
            (new_path, Some(PathEventKind::Created)),
        ]);
        Ok(())
    }

    async fn copy_file(&self, source: &Path, target: &Path, options: CopyOptions) -> Result<()> {
        self.simulate_random_delay().await;

        let source = normalize_path(source);
        let target = normalize_path(target);
        let mut state = self.state.lock();
        let mtime = state.get_and_increment_mtime();
        let new_inode = state.get_and_increment_inode();
        let source_entry = state.entry(&source)?;
        let content = source_entry.file_content(&source)?.clone();
        let new_entry = move |inode| FakeFsEntry::File {
            inode,
            mtime,
            len: content.len() as u64,
            content,
            git_dir_path: None,
        };

        let kind = state.write_path(&target, |e| match e {
            btree_map::Entry::Occupied(mut e) => {
                if !options.overwrite {
                    if options.ignore_if_exists {
                        return Ok(None);
                    }
                    anyhow::bail!("{target:?} already exists");
                }
                let inode = match e.get() {
                    FakeFsEntry::File { inode, .. } => *inode,
                    FakeFsEntry::Dir { .. } => anyhow::bail!("{target:?} is a directory"),
                    FakeFsEntry::Symlink { .. } => new_inode,
                };
                e.insert(new_entry(inode));
                Ok(Some(PathEventKind::Changed))
            }
            btree_map::Entry::Vacant(e) => {
                e.insert(new_entry(new_inode));
                Ok(Some(PathEventKind::Created))
            }
        })?;

        if let Some(kind) = kind {
            state.emit_event([(target, Some(kind))]);
        }
        Ok(())
    }

    async fn remove_dir(&self, path: &Path, options: RemoveOptions) -> Result<()> {
        self.remove_dir_inner(path, options).await.map(|_| ())
    }

    async fn trash(&self, path: &Path, options: RemoveOptions) -> Result<TrashId> {
        let normalized_path = normalize_path(path);
        let parent_path = normalized_path.parent().context("cannot remove the root")?;
        let base_name = normalized_path.file_name().unwrap();
        let result = if self.is_dir(path).await {
            self.remove_dir_inner(path, options).await?
        } else {
            self.remove_file_inner(path, options).await?
        };

        match result {
            Some(fake_entry) => {
                let trashed_entry = TrashedEntry {
                    id: base_name.to_str().unwrap().into(),
                    name: base_name.to_str().unwrap().into(),
                    original_parent: parent_path.to_path_buf(),
                };

                let trash_id = self
                    .state
                    .lock()
                    .trash
                    .lock()
                    .insert((trashed_entry, fake_entry));

                Ok(trash_id)
            }
            None => anyhow::bail!("{normalized_path:?} does not exist"),
        }
    }

    async fn remove_file(&self, path: &Path, options: RemoveOptions) -> Result<()> {
        self.remove_file_inner(path, options).await.map(|_| ())
    }

    async fn lock_file(&self, path: &Path, kind: FileLockKind) -> Result<FileLock> {
        self.simulate_random_delay().await;
        let inode = self.state.lock().lock_file_inode(path)?;
        loop {
            let released = {
                let mut state = self.state.lock();
                if state.try_lock_inode(inode, kind) {
                    return Ok(self.held_file_lock(inode, kind));
                }
                let (released_sender, released_receiver) = futures::channel::oneshot::channel();
                state.file_lock_waiters.push(released_sender);
                released_receiver
            };
            // Whether or not a lock was released, the next attempt decides.
            released.await.ok();
        }
    }

    async fn try_lock_file(&self, path: &Path, kind: FileLockKind) -> Result<Option<FileLock>> {
        self.simulate_random_delay().await;
        let (inode, locked) = {
            let mut state = self.state.lock();
            let inode = state.lock_file_inode(path)?;
            (inode, state.try_lock_inode(inode, kind))
        };
        Ok(locked.then(|| self.held_file_lock(inode, kind)))
    }

    async fn open_sync(&self, path: &Path) -> Result<Box<dyn ReadSeek + Send + Sync>> {
        let bytes = self.load_internal(path).await?;
        Ok(Box::new(io::Cursor::new(bytes)))
    }

    async fn open_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>> {
        self.simulate_random_delay().await;
        let mut state = self.state.lock();
        let inode = match state.entry(path)? {
            FakeFsEntry::File { inode, .. } => *inode,
            FakeFsEntry::Dir { inode, .. } => *inode,
            _ => unreachable!(),
        };
        Ok(Arc::new(FakeHandle { inode }))
    }

    async fn load(&self, path: &Path) -> Result<String> {
        let content = self.load_internal(path).await?;
        Ok(String::from_utf8(content)?)
    }

    async fn load_bytes(&self, path: &Path) -> Result<Vec<u8>> {
        self.load_internal(path).await
    }

    async fn atomic_write(&self, path: PathBuf, data: String) -> Result<()> {
        self.simulate_random_delay().await;
        let path = normalize_path(path.as_path());
        if let Some(path) = path.parent() {
            self.create_dir(path).await?;
        }
        self.write_file_internal(path, data.into_bytes(), true)?;
        Ok(())
    }

    async fn save(&self, path: &Path, text: &Rope, line_ending: LineEnding) -> Result<()> {
        self.simulate_random_delay().await;
        let path = normalize_path(path);
        let content = text::chunks_with_line_ending(text, line_ending).collect::<String>();
        if let Some(path) = path.parent() {
            self.create_dir(path).await?;
        }
        self.write_file_internal(path, content.into_bytes(), false)?;
        Ok(())
    }

    async fn save_bytes(&self, path: &Path, content: &[u8]) -> Result<()> {
        self.simulate_random_delay().await;
        let path = normalize_path(path);
        if let Some(path) = path.parent() {
            self.create_dir(path).await?;
        }
        self.write_file_internal(path, content.to_vec(), false)?;
        Ok(())
    }

    async fn save_checked(
        &self,
        path: &Path,
        content: SaveContent<'_>,
        expected: Option<SaveExpectation>,
    ) -> Result<SaveReceipt> {
        self.simulate_random_delay().await;
        let path = normalize_path(path);
        if let Some(parent) = path.parent() {
            self.create_dir(parent).await?;
        }
        let receipt = || -> Result<Option<SaveReceipt>> {
            let mut state = self.state.lock();
            Ok(state
                .try_entry(&path, true)
                .and_then(|(entry, _)| match &*entry {
                    FakeFsEntry::File {
                        inode, mtime, len, ..
                    } => Some(SaveReceipt {
                        inode: *inode,
                        device: 0,
                        mtime: *mtime,
                        len: *len,
                    }),
                    _ => None,
                }))
        };
        if let Some(expected) = expected {
            expected.check(receipt()?)?;
        }
        let bytes = match content {
            SaveContent::Text(text, line_ending) => {
                text::chunks_with_line_ending(text, line_ending)
                    .collect::<String>()
                    .into_bytes()
            }
            SaveContent::Bytes(bytes) => bytes.to_vec(),
        };
        self.write_file_internal(path.clone(), bytes, false)?;
        receipt()?.context("saved file is missing")
    }

    async fn write(&self, path: &Path, content: &[u8]) -> Result<()> {
        self.simulate_random_delay().await;
        let path = normalize_path(path);
        if let Some(path) = path.parent() {
            self.create_dir(path).await?;
        }
        self.write_file_internal(path, content.to_vec(), false)?;
        Ok(())
    }

    async fn canonicalize(&self, path: &Path) -> Result<PathBuf> {
        let path = normalize_path(path);
        self.simulate_random_delay().await;
        let state = self.state.lock();
        let canonical_path = state
            .canonicalize(&path, true)
            .with_context(|| format!("path does not exist: {path:?}"))?;
        Ok(canonical_path)
    }

    async fn is_file(&self, path: &Path) -> bool {
        let path = normalize_path(path);
        self.simulate_random_delay().await;
        let mut state = self.state.lock();
        if let Some((entry, _)) = state.try_entry(&path, true) {
            entry.is_file()
        } else {
            false
        }
    }

    async fn is_dir(&self, path: &Path) -> bool {
        self.metadata(path)
            .await
            .is_ok_and(|metadata| metadata.is_some_and(|metadata| metadata.is_dir))
    }

    async fn metadata_for_save(&self, path: &Path) -> Result<Option<Metadata>> {
        self.metadata(path).await
    }

    async fn metadata(&self, path: &Path) -> Result<Option<Metadata>> {
        self.simulate_random_delay().await;
        let path = normalize_path(path);
        let mut state = self.state.lock();
        state.metadata_call_count += 1;
        if let Some((mut entry, _)) = state.try_entry(&path, false) {
            let is_symlink = entry.is_symlink();
            if is_symlink {
                if let Some(e) = state.try_entry(&path, true).map(|e| e.0) {
                    entry = e;
                } else {
                    return Ok(None);
                }
            }

            Ok(Some(match &*entry {
                FakeFsEntry::File {
                    inode, mtime, len, ..
                } => Metadata {
                    inode: *inode,
                    device: 0,
                    mtime: *mtime,
                    len: *len,
                    is_dir: false,
                    is_symlink,
                    is_fifo: false,
                    is_executable: false,
                    is_writable: true,
                },
                FakeFsEntry::Dir {
                    inode, mtime, len, ..
                } => Metadata {
                    inode: *inode,
                    device: 0,
                    mtime: *mtime,
                    len: *len,
                    is_dir: true,
                    is_symlink,
                    is_fifo: false,
                    is_executable: false,
                    is_writable: true,
                },
                FakeFsEntry::Symlink { .. } => unreachable!(),
            }))
        } else {
            Ok(None)
        }
    }

    async fn is_symlink(&self, path: &Path) -> Result<bool> {
        self.simulate_random_delay().await;
        let path = normalize_path(path);
        let mut state = self.state.lock();
        let (entry, _) = state
            .try_entry(&path, false)
            .with_context(|| format!("path does not exist: {path:?}"))?;
        Ok(entry.is_symlink())
    }

    async fn read_link(&self, path: &Path) -> Result<PathBuf> {
        self.simulate_random_delay().await;
        let path = normalize_path(path);
        let mut state = self.state.lock();
        let (entry, _) = state
            .try_entry(&path, false)
            .with_context(|| format!("path does not exist: {path:?}"))?;
        if let FakeFsEntry::Symlink { target } = entry {
            Ok(target.clone())
        } else {
            anyhow::bail!("not a symlink: {path:?}")
        }
    }

    async fn read_dir(
        &self,
        path: &Path,
    ) -> Result<Pin<Box<dyn Send + Stream<Item = Result<PathBuf>>>>> {
        self.simulate_random_delay().await;
        let path = normalize_path(path);
        let hook = self.state.lock().read_dir_hooks.remove(&path);
        if let Some(hook) = hook {
            hook.await;
        }
        let mut state = self.state.lock();
        state.read_dir_call_count += 1;
        let entry = state.entry(&path)?;
        let children = entry.dir_entries(&path)?;
        let paths = children
            .keys()
            .map(|file_name| Ok(path.join(file_name)))
            .collect::<Vec<_>>();
        Ok(Box::pin(futures::stream::iter(paths)))
    }

    async fn watch(
        &self,
        path: &Path,
        _: Duration,
    ) -> (
        Pin<Box<dyn Send + Stream<Item = Vec<PathEvent>>>>,
        Arc<dyn Watcher>,
    ) {
        self.simulate_random_delay().await;
        // Zero latency: the deterministic executor doesn't advance time on its
        // own, so a real debounce would stall every test until `advance_clock`.
        let (events, watcher) = fs_watcher::watch(
            self.this.upgrade().unwrap(),
            self.native_watcher.clone(),
            self.poll_watcher.clone(),
            self.executor.clone(),
            path,
            Duration::ZERO,
        )
        .await;
        self.state
            .lock()
            .watch_roots
            .push((normalize_path(path), Arc::downgrade(&watcher)));
        (events, watcher)
    }

    fn open_repo(
        &self,
        abs_dot_git: &Path,
        _system_git_binary: Option<&Path>,
    ) -> Result<Arc<dyn GitRepository>> {
        self.with_git_state_and_paths(
            abs_dot_git,
            false,
            |_, repository_dir_path, common_dir_path| {
                Arc::new(fake_git_repo::FakeGitRepository {
                    fs: self.this.upgrade().unwrap(),
                    executor: self.executor.clone(),
                    dot_git_path: abs_dot_git.to_path_buf(),
                    repository_dir_path: repository_dir_path.to_owned(),
                    common_dir_path: common_dir_path.to_owned(),
                    checkpoints: Arc::default(),
                    is_trusted: Arc::default(),
                }) as _
            },
        )
    }

    async fn git_init(
        &self,
        abs_work_directory_path: &Path,
        _fallback_branch_name: String,
    ) -> Result<()> {
        self.create_dir(&abs_work_directory_path.join(".git")).await
    }

    async fn git_clone(&self, _abs_work_directory: &Path, _repo_url: &str) -> Result<()> {
        anyhow::bail!("Git clone is not supported in fake Fs")
    }

    async fn git_config(&self, _abs_work_directory: &Path, _args: Vec<String>) -> Result<String> {
        anyhow::bail!("Git config is not supported in fake Fs")
    }

    async fn git_command(
        &self,
        _git_binary_path: &Path,
        _abs_work_directory: &Path,
        _args: Vec<String>,
    ) -> Result<String> {
        anyhow::bail!("Git commands are not supported in fake Fs")
    }

    fn record_watcher_diagnostics(&self) -> Option<fs_watcher::WatchRecording> {
        Some(fs_watcher::WatchRecording::new([
            self.native_watcher.clone(),
            self.poll_watcher.clone(),
        ]))
    }

    fn path_exists(&self, path: &Path) -> bool {
        self.state
            .lock()
            .try_entry(&normalize_path(path), false)
            .is_some()
    }

    fn is_path_case_sensitive(&self, _path: &Path) -> bool {
        self.state.lock().case_sensitive
    }

    fn requires_poll_watcher(&self, _path: &Path) -> bool {
        false
    }

    fn watches_may_miss_events(&self) -> bool {
        let state = self.state.lock();
        !state.recursive_watches || state.events_paused
    }

    fn is_fake(&self) -> bool {
        true
    }

    async fn is_case_sensitive(&self) -> bool {
        self.state.lock().case_sensitive
    }

    fn subscribe_to_jobs(&self) -> JobEventReceiver {
        let (sender, receiver) = futures::channel::mpsc::unbounded();
        self.state.lock().job_event_subscribers.lock().push(sender);
        receiver
    }

    fn original_path_for_trash_id(&self, trash_id: TrashId) -> Option<PathBuf> {
        self.state
            .lock()
            .trash
            .lock()
            .get(trash_id)
            .map(|(entry, _)| entry.original_parent.join(&entry.name))
    }

    async fn restore(&self, trash_id: TrashId) -> Result<PathBuf, TrashRestoreError> {
        let mut state = self.state.lock();

        let Some((trashed_entry, fake_entry)) = state.trash.lock().get(trash_id).cloned() else {
            return Err(TrashRestoreError::AlreadyRestored);
        };

        let path = trashed_entry
            .original_parent
            .join(trashed_entry.name.clone());

        let result = state.write_path(&path, |entry| match entry {
            btree_map::Entry::Vacant(entry) => {
                entry.insert(fake_entry);
                Ok(())
            }
            btree_map::Entry::Occupied(_) => {
                anyhow::bail!("Failed to restore {:?}", path);
            }
        });

        match result {
            Ok(_) => {
                state.trash.lock().remove(trash_id);
                state.emit_event([(path.clone(), Some(PathEventKind::Created))]);
                Ok(path)
            }
            Err(_) => {
                // For now we'll just assume that this failed because it was a
                // collision error, which I think that, for the time being, is
                // the only case where this could fail?
                Err(TrashRestoreError::Collision { path })
            }
        }
    }

    #[cfg(feature = "test-support")]
    fn as_fake(&self) -> Arc<FakeFs> {
        self.this.upgrade().unwrap()
    }
}

pub async fn copy_recursive<'a>(
    fs: &'a dyn Fs,
    source: &'a Path,
    target: &'a Path,
    options: CopyOptions,
) -> Result<()> {
    for (item, is_dir) in read_dir_items(fs, source).await? {
        let Ok(item_relative_path) = item.strip_prefix(source) else {
            continue;
        };
        let target_item = if item_relative_path == Path::new("") {
            target.to_path_buf()
        } else {
            target.join(item_relative_path)
        };
        if is_dir {
            if !options.overwrite && fs.metadata(&target_item).await.is_ok_and(|m| m.is_some()) {
                if options.ignore_if_exists {
                    continue;
                } else {
                    anyhow::bail!("{target_item:?} already exists");
                }
            }
            let _ = fs
                .remove_dir(
                    &target_item,
                    RemoveOptions {
                        recursive: true,
                        ignore_if_not_exists: true,
                    },
                )
                .await;
            fs.create_dir(&target_item).await?;
        } else {
            fs.copy_file(&item, &target_item, options).await?;
        }
    }
    Ok(())
}

/// Recursively reads all of the paths in the given directory.
///
/// Returns a vector of tuples of (path, is_dir).
pub async fn read_dir_items<'a>(fs: &'a dyn Fs, source: &'a Path) -> Result<Vec<(PathBuf, bool)>> {
    let mut items = Vec::new();
    read_recursive(fs, source, &mut items).await?;
    Ok(items)
}

fn read_recursive<'a>(
    fs: &'a dyn Fs,
    source: &'a Path,
    output: &'a mut Vec<(PathBuf, bool)>,
) -> BoxFuture<'a, Result<()>> {
    use futures::future::FutureExt;

    async move {
        let metadata = fs
            .metadata(source)
            .await?
            .with_context(|| format!("path does not exist: {source:?}"))?;

        if metadata.is_dir {
            output.push((source.to_path_buf(), true));
            let mut children = fs.read_dir(source).await?;
            while let Some(child_path) = children.next().await {
                if let Ok(child_path) = child_path {
                    read_recursive(fs, &child_path, output).await?;
                }
            }
        } else {
            output.push((source.to_path_buf(), false));
        }
        Ok(())
    }
    .boxed()
}

// todo(windows)
// can we get file id not open the file twice?
// https://github.com/rust-lang/rust/issues/63010
#[cfg(target_os = "windows")]
async fn file_id(path: impl AsRef<Path>, open_reparse_point: bool) -> Result<(u64, u64)> {
    use std::os::windows::io::AsRawHandle;

    use smol::fs::windows::OpenOptionsExt;
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            GetFileInformationByHandle,
        },
    };

    let mut flags = FILE_FLAG_BACKUP_SEMANTICS;
    if open_reparse_point {
        flags |= FILE_FLAG_OPEN_REPARSE_POINT;
    }
    let file = smol::fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags.0)
        .open(path)
        .await?;

    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-getfileinformationbyhandle
    // This function supports Windows XP+
    smol::unblock(move || {
        unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle() as _), &mut info)? };

        Ok((
            ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64),
            u64::from(info.dwVolumeSerialNumber),
        ))
    })
    .await
}

/// Writes contents to `path` so that neither a crash nor power loss can leave the destination
/// truncated, half-written, or holding contents Zed already reported as saved.
///
/// `File::create` publishes an empty file before the new contents exist anywhere on disk, and
/// flushing a `BufWriter` only moves bytes into the kernel's page cache, so the plain write is
/// destructive at both ends: a crash mid-write destroys the previous contents, and a crash
/// shortly after a "successful" save can still lose the new ones. Writing a sibling temporary
/// file, syncing it, and renaming it over the destination keeps a complete version of the file
/// visible at every instant.
///
/// The destination is classified before the writer runs. New files are published without
/// clobbering a concurrent create. Existing regular files are replaced only when their metadata
/// can be preserved; metadata preparation errors stop the save before writing. Errors before the
/// atomic publication leave the old destination untouched. Symlinks are resolved first so their
/// targets are replaced without removing the links themselves. Existing
/// files are published with an atomic name exchange on Linux/macOS and a retained `ReplaceFileW`
/// backup on Windows. FreeBSD moves the destination to a recovery path before publishing without
/// clobbering: the destination can briefly be absent, including after a crash, but its contents
/// remain recoverable. If the displaced file differs from the validated file, both versions remain on
/// disk and the error reports the displaced file's recovery path. Filesystems without the needed
/// publication primitives fail the save rather than falling back to a destructive rename.
///
/// Writing in place keeps the truncate window this function exists to close, and that is the
/// cost of preserving destinations such as hard-linked and non-regular files. Those writes are
/// still synced, so a save that reports success has reached the disk.
fn save_durably(
    path: &Path,
    write_contents: impl FnOnce(&mut std::fs::File) -> io::Result<()>,
) -> Result<()> {
    save_durably_with_checkpoint(path, write_contents, |_| Ok(()))
}

#[cfg(feature = "test-support")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc(hidden)]
pub enum DurableSavePhase {
    ClassifyDestination,
    CreateParents,
    Stage,
    PreserveMetadata,
    WriteContents,
    ApplyMetadata,
    SyncContents,
    Publish,
    SyncParent,
}

#[cfg(not(feature = "test-support"))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DurableSavePhase {
    ClassifyDestination,
    CreateParents,
    Stage,
    PreserveMetadata,
    WriteContents,
    ApplyMetadata,
    SyncContents,
    Publish,
    SyncParent,
}

#[derive(Debug)]
enum SaveDestination {
    New(PathBuf),
    Replaceable {
        path: PathBuf,
        source: std::fs::File,
        identity: FileIdentity,
    },
    MustWriteInPlace {
        path: PathBuf,
        reason: InPlaceReason,
        identity: FileIdentity,
        regular_file: bool,
    },
}

#[derive(Clone, Copy, Debug)]
enum InPlaceReason {
    HardLinks,
    NonRegularFile,
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileIdentity {
    device: u64,
    inode: u64,
}

#[cfg(windows)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileIdentity {
    volume_serial_number: u32,
    file_index: u64,
}

#[cfg(not(any(unix, windows)))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileIdentity;

enum ReplacementMetadata {
    #[cfg(target_os = "linux")]
    Linux {
        mode: u32,
        extended_attributes: Vec<(std::ffi::CString, Vec<u8>)>,
        extended_attributes_to_remove: Vec<std::ffi::CString>,
        file_flags: libc::c_long,
    },
    #[cfg(target_os = "macos")]
    MacOs,
    #[cfg(target_os = "freebsd")]
    FreeBsd(freebsd_metadata::MetadataSnapshot),
    #[cfg(windows)]
    Windows,
}

fn save_durably_with_checkpoint(
    path: &Path,
    write_contents: impl FnOnce(&mut std::fs::File) -> io::Result<()>,
    checkpoint: impl FnMut(DurableSavePhase) -> Result<()>,
) -> Result<()> {
    save_durably_checked(path, None, write_contents, checkpoint).map(|_| ())
}

fn save_receipt(file: &std::fs::File) -> Result<SaveReceipt> {
    let metadata = file.metadata()?;
    #[cfg(unix)]
    let (inode, device) = (metadata.ino(), metadata.dev());
    #[cfg(windows)]
    let identity = windows_file_information(file)?.identity;
    #[cfg(windows)]
    let (inode, device) = (
        identity.file_index,
        u64::from(identity.volume_serial_number),
    );
    Ok(SaveReceipt {
        mtime: MTime(metadata.modified()?),
        len: metadata.len(),
        inode,
        device,
    })
}

fn save_durably_checked(
    path: &Path,
    expected: Option<SaveExpectation>,
    write_contents: impl FnOnce(&mut std::fs::File) -> io::Result<()>,
    mut checkpoint: impl FnMut(DurableSavePhase) -> Result<()>,
) -> Result<SaveReceipt> {
    checkpoint(DurableSavePhase::ClassifyDestination)?;
    let destination = classify_save_destination(path)?;
    if let Some(expected) = expected {
        match &destination {
            SaveDestination::New(_) => expected.check(None)?,
            SaveDestination::Replaceable { source, .. } => {
                expected.check(Some(save_receipt(source)?))?;
            }
            // In-place saves validate their write handle before truncating. A read open
            // here would deadlock a FIFO whose peer is waiting for our writer.
            SaveDestination::MustWriteInPlace { .. } => {}
        }
    }
    let destination_path = match &destination {
        SaveDestination::New(path)
        | SaveDestination::Replaceable { path, .. }
        | SaveDestination::MustWriteInPlace { path, .. } => path,
    };
    checkpoint(DurableSavePhase::CreateParents)?;
    let created_directories = create_parent_directories(destination_path)?;

    match destination {
        SaveDestination::New(path) => {
            save_new_file(&path, write_contents, &created_directories, &mut checkpoint)
        }
        SaveDestination::Replaceable {
            path,
            source,
            identity,
        } => save_replaceable_file(
            &path,
            source,
            identity,
            expected,
            write_contents,
            &created_directories,
            &mut checkpoint,
        ),
        SaveDestination::MustWriteInPlace {
            path,
            reason,
            identity,
            regular_file,
        } => {
            log::debug!("saving {path:?} in place because {reason:?}");
            checkpoint(DurableSavePhase::WriteContents)?;
            save_in_place(&path, identity, regular_file, expected, write_contents)
                .with_context(|| format!("Failed to write file at {path:?}"))
        }
    }
}

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub fn save_durably_with_checkpoint_for_test(
    path: &Path,
    write_contents: impl FnOnce(&mut std::fs::File) -> io::Result<()>,
    checkpoint: impl FnMut(DurableSavePhase) -> Result<()>,
) -> Result<()> {
    save_durably_with_checkpoint(path, write_contents, checkpoint)
}

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub fn save_checked_with_checkpoint_for_test(
    path: &Path,
    expected: SaveExpectation,
    write_contents: impl FnOnce(&mut std::fs::File) -> io::Result<()>,
    checkpoint: impl FnMut(DurableSavePhase) -> Result<()>,
) -> Result<SaveReceipt> {
    save_durably_checked(path, Some(expected), write_contents, checkpoint)
}

fn classify_save_destination(path: &Path) -> Result<SaveDestination> {
    classify_save_destination_inner(path, 0)
}

fn classify_save_destination_inner(path: &Path, symlink_depth: usize) -> Result<SaveDestination> {
    anyhow::ensure!(
        symlink_depth < 40,
        "too many symlinks while resolving {path:?}"
    );
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(SaveDestination::New(path.to_path_buf()));
        }
        Err(error) => {
            return Err(error).with_context(|| format!("failed to inspect {path:?} before saving"));
        }
    };

    if metadata.file_type().is_symlink() {
        let target = std::fs::read_link(path)
            .with_context(|| format!("failed to resolve symlink {path:?} before saving"))?;
        let target = if target.is_absolute() {
            target
        } else {
            path.parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."))
                .join(target)
        };
        return classify_save_destination_inner(&target, symlink_depth + 1);
    }

    let identity = file_identity_for_path(path, &metadata)?;

    if !metadata.is_file() {
        return Ok(SaveDestination::MustWriteInPlace {
            path: path.to_path_buf(),
            reason: InPlaceReason::NonRegularFile,
            identity,
            regular_file: false,
        });
    }

    match hard_link_count(path, &metadata) {
        Ok(link_count) if link_count > 1 => {
            return Ok(SaveDestination::MustWriteInPlace {
                path: path.to_path_buf(),
                reason: InPlaceReason::HardLinks,
                identity,
                regular_file: true,
            });
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("failed to inspect hard-link count for {path:?}"));
        }
        _ => {}
    }

    if !replacement_preserves_metadata() {
        anyhow::bail!("metadata-preserving replacement is unavailable for {path:?}");
    }

    let source = std::fs::File::open(path)
        .with_context(|| format!("failed to open {path:?} for metadata preservation"))?;
    anyhow::ensure!(
        file_identity_for_file(&source)? == identity,
        "destination changed while classifying {path:?}"
    );
    Ok(SaveDestination::Replaceable {
        path: path.to_path_buf(),
        source,
        identity,
    })
}

fn replacement_preserves_metadata() -> bool {
    cfg!(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "windows"
    ))
}

#[cfg(unix)]
fn file_identity_for_path(_path: &Path, metadata: &std::fs::Metadata) -> Result<FileIdentity> {
    Ok(FileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}

#[cfg(unix)]
fn file_identity_for_file(file: &std::fs::File) -> Result<FileIdentity> {
    file_identity_for_path(Path::new(""), &file.metadata()?)
}

#[cfg(windows)]
fn file_identity_for_path(path: &Path, metadata: &std::fs::Metadata) -> Result<FileIdentity> {
    anyhow::ensure!(
        !metadata.file_type().is_symlink(),
        "destination changed to a symlink while saving {path:?}"
    );
    file_identity_for_file(&std::fs::File::open(path)?)
}

#[cfg(windows)]
fn file_identity_for_file(file: &std::fs::File) -> Result<FileIdentity> {
    Ok(windows_file_information(file)?.identity)
}

#[cfg(not(any(unix, windows)))]
fn file_identity_for_path(_path: &Path, _metadata: &std::fs::Metadata) -> Result<FileIdentity> {
    Ok(FileIdentity)
}

#[cfg(not(any(unix, windows)))]
fn file_identity_for_file(_file: &std::fs::File) -> Result<FileIdentity> {
    Ok(FileIdentity)
}

fn ensure_path_identity(path: &Path, expected: FileIdentity) -> Result<()> {
    let metadata = std::fs::symlink_metadata(path)
        .with_context(|| format!("failed to verify destination {path:?}"))?;
    anyhow::ensure!(
        file_identity_for_path(path, &metadata)? == expected,
        "destination changed while saving {path:?}"
    );
    Ok(())
}

fn save_new_file(
    path: &Path,
    write_contents: impl FnOnce(&mut std::fs::File) -> io::Result<()>,
    created_directories: &[PathBuf],
    checkpoint: &mut impl FnMut(DurableSavePhase) -> Result<()>,
) -> Result<SaveReceipt> {
    checkpoint(DurableSavePhase::Stage)?;
    let mut temp_file = create_save_temp_file(path, true)?;

    checkpoint(DurableSavePhase::WriteContents)?;
    write_contents(temp_file.as_file_mut())
        .with_context(|| format!("failed to write temporary file for {path:?}"))?;

    checkpoint(DurableSavePhase::SyncContents)?;
    temp_file
        .as_file()
        .sync_all()
        .with_context(|| format!("failed to sync temporary file for {path:?}"))?;

    let receipt = save_receipt(temp_file.as_file())?;
    checkpoint(DurableSavePhase::Publish)?;
    publish_new_file(path, temp_file)?;

    checkpoint(DurableSavePhase::SyncParent)?;
    sync_parent_directories(path, created_directories)?;
    Ok(receipt)
}

fn save_replaceable_file(
    path: &Path,
    source: std::fs::File,
    identity: FileIdentity,
    expected: Option<SaveExpectation>,
    write_contents: impl FnOnce(&mut std::fs::File) -> io::Result<()>,
    created_directories: &[PathBuf],
    checkpoint: &mut impl FnMut(DurableSavePhase) -> Result<()>,
) -> Result<SaveReceipt> {
    let original = save_receipt(&source)?;
    checkpoint(DurableSavePhase::Stage)?;
    let mut temp_file = create_save_temp_file(path, false)?;

    let replacement_metadata = checkpoint(DurableSavePhase::PreserveMetadata)
        .and_then(|()| prepare_replacement_metadata(path, &source, &temp_file))
        .with_context(|| {
            format!("failed to prepare metadata-preserving replacement for {path:?}")
        })?;
    checkpoint(DurableSavePhase::WriteContents)?;
    write_contents(temp_file.as_file_mut())
        .with_context(|| format!("failed to write temporary file for {path:?}"))?;

    checkpoint(DurableSavePhase::ApplyMetadata)?;
    apply_replacement_metadata(path, &temp_file, replacement_metadata)?;

    checkpoint(DurableSavePhase::SyncContents)?;
    temp_file
        .as_file()
        .sync_all()
        .with_context(|| format!("failed to sync temporary file for {path:?}"))?;

    let receipt = save_receipt(temp_file.as_file())?;
    if let Some(expected) = expected {
        let found = match std::fs::File::open(path) {
            Ok(file) => Some(save_receipt(&file)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        expected.check(found)?;
    }
    ensure_path_identity(path, identity)?;
    if let Some(expected) = expected {
        expected.check(Some(save_receipt(&source)?))?;
    }
    SaveExpectation::Present {
        mtime: original.mtime,
        len: Some(original.len),
        inode: Some(original.inode),
        device: Some(original.device),
    }
    .check(Some(save_receipt(&source)?))?;
    anyhow::ensure!(
        hard_link_count_for_file(&source)? == 1,
        "destination gained a hard link while saving {path:?}"
    );
    checkpoint(DurableSavePhase::Publish)?;
    publish_replacement(path, temp_file, original, receipt)?;

    checkpoint(DurableSavePhase::SyncParent)?;
    sync_parent_directories(path, created_directories)?;
    Ok(receipt)
}

fn save_in_place(
    path: &Path,
    identity: FileIdentity,
    regular_file: bool,
    expected: Option<SaveExpectation>,
    write_contents: impl FnOnce(&mut std::fs::File) -> io::Result<()>,
) -> Result<SaveReceipt> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW);
    }
    let mut file = options.open(path)?;
    anyhow::ensure!(
        file_identity_for_file(&file)? == identity,
        "destination changed before writing {path:?}"
    );
    if let Some(expected) = expected {
        expected.check(Some(save_receipt(&file)?))?;
    }
    if regular_file {
        file.set_len(0)?;
    }
    write_contents(&mut file)?;
    file.sync_all()?;
    ensure_path_identity(path, identity)?;
    save_receipt(&file)
}

fn create_save_temp_file(path: &Path, new_file: bool) -> Result<tempfile::NamedTempFile> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut builder = tempfile::Builder::new();
    builder.prefix(if new_file {
        ".zed-save-"
    } else {
        SAVE_BACKUP_PREFIX
    });
    #[cfg(unix)]
    if new_file {
        use std::os::unix::fs::PermissionsExt as _;
        builder.permissions(std::fs::Permissions::from_mode(0o666));
    }
    #[cfg(not(unix))]
    let _ = new_file;

    builder
        .tempfile_in(parent)
        .with_context(|| format!("failed to create temporary file for {path:?}"))
}

fn create_parent_directories(path: &Path) -> Result<Vec<PathBuf>> {
    let Some(parent) = path.parent() else {
        return Ok(Vec::new());
    };
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let mut missing_directories = Vec::new();
    let mut candidate = parent;

    loop {
        match std::fs::symlink_metadata(candidate) {
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing_directories.push(candidate.to_path_buf());
                let Some(next_candidate) = candidate.parent() else {
                    break;
                };
                candidate = if next_candidate.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    next_candidate
                };
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to inspect parent directory {candidate:?}"));
            }
        }
    }

    std::fs::create_dir_all(parent)
        .with_context(|| format!("failed to create parent directory {parent:?}"))?;
    Ok(missing_directories)
}

#[cfg(unix)]
fn sync_parent_directories(path: &Path, created_directories: &[PathBuf]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    sync_directory(parent)?;

    if let Some(oldest_created) = created_directories.last() {
        for directory in created_directories.iter().skip(1) {
            sync_directory(directory)?;
        }
        let existing_parent = oldest_created
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        sync_directory(existing_parent)?;
    }

    Ok(())
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> Result<()> {
    std::fs::File::open(path)
        .with_context(|| format!("failed to open directory {path:?} for syncing"))?
        .sync_all()
        .with_context(|| format!("failed to sync directory {path:?}"))
}

#[cfg(not(unix))]
fn sync_parent_directories(_path: &Path, _created_directories: &[PathBuf]) -> Result<()> {
    Ok(())
}

#[cfg(target_os = "linux")]
fn prepare_replacement_metadata(
    path: &Path,
    source: &std::fs::File,
    temp_file: &tempfile::NamedTempFile,
) -> Result<ReplacementMetadata> {
    use std::os::{fd::AsRawFd as _, unix::fs::MetadataExt as _};

    const USER_MODIFIABLE_FLAGS: libc::c_long = 0x0003_80ff;
    const NO_COPY_ON_WRITE_FLAG: libc::c_long = 0x0080_0000;
    const VERITY_FLAG: libc::c_long = 0x0010_0000;
    const DAX_FLAG: libc::c_long = 0x0200_0000;
    const WRITE_RESTRICTING_FLAGS: libc::c_long = 0x10 | 0x20 | VERITY_FLAG | DAX_FLAG;

    let source_metadata = source
        .metadata()
        .with_context(|| format!("failed to inspect metadata for {path:?}"))?;
    let temp_metadata = temp_file
        .as_file()
        .metadata()
        .with_context(|| format!("failed to inspect temporary file for {path:?}"))?;

    if source_metadata.uid() != temp_metadata.uid() || source_metadata.gid() != temp_metadata.gid()
    {
        let result = unsafe {
            libc::fchown(
                temp_file.as_file().as_raw_fd(),
                source_metadata.uid(),
                source_metadata.gid(),
            )
        };
        if result == -1 {
            return Err(io::Error::last_os_error())
                .with_context(|| format!("failed to preserve ownership for {path:?}"));
        }
    }

    let mut source_flags = 0;
    let result =
        unsafe { libc::ioctl(source.as_raw_fd(), libc::FS_IOC_GETFLAGS, &mut source_flags) };
    if result == -1 {
        let error = io::Error::last_os_error();
        if !matches!(
            error.raw_os_error(),
            Some(libc::ENOTTY | libc::EOPNOTSUPP | libc::ENOSYS)
        ) {
            return Err(error)
                .with_context(|| format!("failed to inspect file flags for {path:?}"));
        }
        source_flags = 0;
    }
    anyhow::ensure!(
        source_flags & WRITE_RESTRICTING_FLAGS == 0,
        "file has flags that require writing in place"
    );
    let file_flags = source_flags & (USER_MODIFIABLE_FLAGS | NO_COPY_ON_WRITE_FLAG);
    if file_flags & NO_COPY_ON_WRITE_FLAG != 0 {
        let mut temporary_flags = NO_COPY_ON_WRITE_FLAG;
        let result = unsafe {
            libc::ioctl(
                temp_file.as_file().as_raw_fd(),
                libc::FS_IOC_SETFLAGS,
                &mut temporary_flags,
            )
        };
        if result == -1 {
            return Err(io::Error::last_os_error())
                .with_context(|| format!("failed to preserve copy-on-write policy for {path:?}"));
        }
    }

    let source_names = list_linux_extended_attributes(source)
        .with_context(|| format!("failed to list extended attributes for {path:?}"))?;
    let temporary_names = list_linux_extended_attributes(temp_file.as_file())
        .with_context(|| format!("failed to list temporary extended attributes for {path:?}"))?;
    let extended_attributes_to_remove = temporary_names
        .into_iter()
        .filter(|temporary_name| {
            !source_names
                .iter()
                .any(|source_name| source_name == temporary_name)
        })
        .collect();
    let mut extended_attributes = Vec::new();
    for name in source_names {
        let value = read_linux_extended_attribute(source, &name)
            .with_context(|| format!("failed to read extended attribute {name:?} from {path:?}"))?;
        match read_linux_extended_attribute(temp_file.as_file(), &name) {
            Ok(temporary_value) if temporary_value == value => continue,
            Ok(_) => {}
            Err(error) if error.raw_os_error() == libc::ENODATA => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("failed to inspect temporary extended attribute {name:?} for {path:?}")
                });
            }
        }
        extended_attributes.push((name, value));
    }

    Ok(ReplacementMetadata::Linux {
        mode: source_metadata.mode(),
        extended_attributes,
        extended_attributes_to_remove,
        file_flags,
    })
}

#[cfg(target_os = "linux")]
fn list_linux_extended_attributes(file: &std::fs::File) -> Result<Vec<std::ffi::CString>> {
    let names_length = match rustix::fs::flistxattr_query(file) {
        Ok(length) => length,
        Err(error)
            if matches!(
                error.raw_os_error(),
                libc::ENOTTY | libc::EOPNOTSUPP | libc::ENOSYS
            ) =>
        {
            return Ok(Vec::new());
        }
        Err(error) => return Err(error.into()),
    };
    if names_length == 0 {
        return Ok(Vec::new());
    }

    let mut names = vec![0; names_length];
    let names_length = rustix::fs::flistxattr(file, &mut names)?;
    names.truncate(names_length);
    names
        .split_inclusive(|byte| *byte == 0)
        .filter(|name| *name != [0])
        .map(|name| {
            let name = name
                .strip_suffix(&[0])
                .context("extended attribute name lacked a terminator")?;
            Ok(std::ffi::CString::new(name)?)
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn read_linux_extended_attribute(
    file: &std::fs::File,
    name: &std::ffi::CStr,
) -> rustix::io::Result<Vec<u8>> {
    let value_length = rustix::fs::fgetxattr_query(file, name)?;
    let mut value = vec![0; value_length];
    let value_length = rustix::fs::fgetxattr(file, name, &mut value)?;
    value.truncate(value_length);
    Ok(value)
}

#[cfg(target_os = "linux")]
fn apply_replacement_metadata(
    path: &Path,
    temp_file: &tempfile::NamedTempFile,
    metadata: ReplacementMetadata,
) -> Result<()> {
    use std::os::{fd::AsRawFd as _, unix::fs::PermissionsExt as _};

    let ReplacementMetadata::Linux {
        mode,
        extended_attributes,
        extended_attributes_to_remove,
        mut file_flags,
    } = metadata;

    for name in extended_attributes_to_remove {
        rustix::fs::fremovexattr(temp_file.as_file(), &name).with_context(|| {
            format!("failed to remove inherited extended attribute {name:?} for {path:?}")
        })?;
    }
    temp_file
        .as_file()
        .set_permissions(std::fs::Permissions::from_mode(mode))
        .with_context(|| format!("failed to preserve permissions for {path:?}"))?;
    for (name, value) in extended_attributes {
        rustix::fs::fsetxattr(
            temp_file.as_file(),
            &name,
            &value,
            rustix::fs::XattrFlags::empty(),
        )
        .with_context(|| format!("failed to preserve extended attribute {name:?} for {path:?}"))?;
    }

    if file_flags != 0 {
        let result = unsafe {
            libc::ioctl(
                temp_file.as_file().as_raw_fd(),
                libc::FS_IOC_SETFLAGS,
                &mut file_flags,
            )
        };
        if result == -1 {
            return Err(io::Error::last_os_error())
                .with_context(|| format!("failed to preserve file flags for {path:?}"));
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn prepare_replacement_metadata(
    path: &Path,
    source: &std::fs::File,
    temp_file: &tempfile::NamedTempFile,
) -> Result<ReplacementMetadata> {
    use std::os::{fd::AsRawFd as _, macos::fs::MetadataExt as _};

    let flags = source
        .metadata()
        .with_context(|| format!("failed to inspect metadata for {path:?}"))?
        .st_flags();
    anyhow::ensure!(
        flags & (libc::UF_IMMUTABLE | libc::UF_APPEND | libc::SF_IMMUTABLE | libc::SF_APPEND) == 0,
        "file has flags that require writing in place"
    );
    let result = unsafe {
        libc::fcopyfile(
            source.as_raw_fd(),
            temp_file.as_file().as_raw_fd(),
            std::ptr::null_mut(),
            libc::COPYFILE_METADATA,
        )
    };
    if result == -1 {
        return Err(io::Error::last_os_error())
            .with_context(|| format!("failed to preserve metadata for {path:?}"));
    }
    Ok(ReplacementMetadata::MacOs)
}

#[cfg(target_os = "macos")]
fn apply_replacement_metadata(
    _path: &Path,
    _temp_file: &tempfile::NamedTempFile,
    _metadata: ReplacementMetadata,
) -> Result<()> {
    Ok(())
}

#[cfg(windows)]
fn prepare_replacement_metadata(
    _path: &Path,
    _source: &std::fs::File,
    _temp_file: &tempfile::NamedTempFile,
) -> Result<ReplacementMetadata> {
    Ok(ReplacementMetadata::Windows)
}

#[cfg(target_os = "freebsd")]
fn prepare_replacement_metadata(
    path: &Path,
    source: &std::fs::File,
    _temp_file: &tempfile::NamedTempFile,
) -> Result<ReplacementMetadata> {
    Ok(ReplacementMetadata::FreeBsd(
        freebsd_metadata::MetadataSnapshot::read(source)
            .with_context(|| format!("failed to preserve metadata for {path:?}"))?,
    ))
}

#[cfg(target_os = "freebsd")]
fn apply_replacement_metadata(
    path: &Path,
    temp_file: &tempfile::NamedTempFile,
    metadata: ReplacementMetadata,
) -> Result<()> {
    let ReplacementMetadata::FreeBsd(metadata) = metadata;
    metadata
        .apply_before_rename(temp_file.as_file())
        .with_context(|| format!("failed to preserve metadata for {path:?}"))
}

#[cfg(windows)]
fn apply_replacement_metadata(
    _path: &Path,
    _temp_file: &tempfile::NamedTempFile,
    _metadata: ReplacementMetadata,
) -> Result<()> {
    Ok(())
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    windows
)))]
fn prepare_replacement_metadata(
    _path: &Path,
    _source: &std::fs::File,
    _temp_file: &tempfile::NamedTempFile,
) -> Result<ReplacementMetadata> {
    anyhow::bail!("metadata-preserving replacement is unavailable on this platform")
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    windows
)))]
fn apply_replacement_metadata(
    _path: &Path,
    _temp_file: &tempfile::NamedTempFile,
    metadata: ReplacementMetadata,
) -> Result<()> {
    match metadata {}
}

#[cfg(target_os = "freebsd")]
mod freebsd_metadata {
    use libc::{c_int, c_uint, c_ulong, c_void, size_t, ssize_t};
    use std::{
        ffi::CString,
        fs::File,
        io,
        mem::MaybeUninit,
        os::fd::{AsRawFd as _, RawFd},
        ptr::{self, NonNull},
    };

    type AclType = c_uint;
    type AclPointer = *mut c_void;

    const ACL_TYPE_ACCESS: AclType = 2;
    const ACL_TYPE_NFS4: AclType = 4;
    const ACL_BRAND_POSIX: c_int = 1;
    const ACL_BRAND_NFS4: c_int = 2;
    const MODE_MASK: libc::mode_t = 0o7777;
    const UF_IMMUTABLE: libc::fflags_t = 0x0000_0002;
    const UF_APPEND: libc::fflags_t = 0x0000_0004;
    const UF_NOUNLINK: libc::fflags_t = 0x0000_0010;
    const SF_IMMUTABLE: libc::fflags_t = 0x0002_0000;
    const SF_APPEND: libc::fflags_t = 0x0004_0000;
    const SF_NOUNLINK: libc::fflags_t = 0x0010_0000;
    const SF_SNAPSHOT: libc::fflags_t = 0x0020_0000;
    const UNREPRODUCIBLE_FLAGS: libc::fflags_t = UF_IMMUTABLE
        | UF_APPEND
        | UF_NOUNLINK
        | SF_IMMUTABLE
        | SF_APPEND
        | SF_NOUNLINK
        | SF_SNAPSHOT;

    unsafe extern "C" {
        fn acl_get_fd_np(fd: c_int, acl_type: AclType) -> AclPointer;
        fn acl_set_fd_np(fd: c_int, acl: AclPointer, acl_type: AclType) -> c_int;
        fn acl_get_brand_np(acl: AclPointer, brand: *mut c_int) -> c_int;
        fn acl_free(object: *mut c_void) -> c_int;
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum AclKind {
        PosixAccess,
        Nfs4,
    }

    impl AclKind {
        fn raw(self) -> AclType {
            match self {
                Self::PosixAccess => ACL_TYPE_ACCESS,
                Self::Nfs4 => ACL_TYPE_NFS4,
            }
        }

        fn expected_brand(self) -> c_int {
            match self {
                Self::PosixAccess => ACL_BRAND_POSIX,
                Self::Nfs4 => ACL_BRAND_NFS4,
            }
        }
    }

    struct OwnedAcl {
        pointer: NonNull<c_void>,
        kind: AclKind,
    }

    impl OwnedAcl {
        fn read(fd: RawFd, kind: AclKind) -> io::Result<Self> {
            // SAFETY: `fd` is open and FreeBSD owns the returned ACL allocation.
            let pointer = unsafe { acl_get_fd_np(fd, kind.raw()) };
            let pointer = NonNull::new(pointer).ok_or_else(io::Error::last_os_error)?;
            let mut brand = 0;
            // SAFETY: `pointer` is a live ACL and `brand` is writable.
            check_zero(unsafe { acl_get_brand_np(pointer.as_ptr(), &raw mut brand) })?;
            if brand != kind.expected_brand() {
                // SAFETY: `pointer` came from `acl_get_fd_np` and is freed exactly once here.
                unsafe { acl_free(pointer.as_ptr()) };
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "FreeBSD ACL brand does not match filesystem ACL type",
                ));
            }
            Ok(Self { pointer, kind })
        }

        fn apply(&self, fd: RawFd) -> io::Result<()> {
            // SAFETY: the ACL remains live for this call and `fd` is open.
            check_zero(unsafe { acl_set_fd_np(fd, self.pointer.as_ptr(), self.kind.raw()) })
        }
    }

    impl Drop for OwnedAcl {
        fn drop(&mut self) {
            // SAFETY: this allocation came from `acl_get_fd_np` and has not been freed.
            unsafe { acl_free(self.pointer.as_ptr()) };
        }
    }

    struct ExtendedAttribute {
        namespace: c_int,
        name: CString,
        value: Vec<u8>,
    }

    pub struct MetadataSnapshot {
        uid: libc::uid_t,
        gid: libc::gid_t,
        mode: libc::mode_t,
        flags: libc::fflags_t,
        acl: Option<OwnedAcl>,
        extended_attributes: Vec<ExtendedAttribute>,
    }

    impl MetadataSnapshot {
        pub fn read(source: &File) -> io::Result<Self> {
            let fd = source.as_raw_fd();
            let stat = stat_fd(fd)?;
            ensure_reproducible_flags(stat.st_flags)?;
            let acl = detect_acl_kind(fd)?
                .map(|kind| OwnedAcl::read(fd, kind))
                .transpose()?;
            let mut extended_attributes = Vec::new();
            for namespace in [libc::EXTATTR_NAMESPACE_USER, libc::EXTATTR_NAMESPACE_SYSTEM] {
                for name in list_names_for_caller(fd, namespace)? {
                    if is_acl_storage_attribute(namespace, &name) {
                        continue;
                    }
                    let value = read_variable(|data, length| unsafe {
                        libc::extattr_get_fd(fd, namespace, name.as_ptr(), data, length)
                    })?;
                    extended_attributes.push(ExtendedAttribute {
                        namespace,
                        name,
                        value,
                    });
                }
            }
            Ok(Self {
                uid: stat.st_uid,
                gid: stat.st_gid,
                mode: stat.st_mode & MODE_MASK,
                flags: stat.st_flags,
                acl,
                extended_attributes,
            })
        }

        pub fn apply_before_rename(&self, destination: &File) -> io::Result<()> {
            ensure_reproducible_flags(self.flags)?;
            let fd = destination.as_raw_fd();
            if let Some(acl) = &self.acl
                && detect_acl_kind(fd)? != Some(acl.kind)
            {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "source and destination use different ACL models",
                ));
            }

            // SAFETY: `fd` is open and uid/gid came from `fstat`.
            check_zero(unsafe { libc::fchown(fd, self.uid, self.gid) })?;
            reconcile_extended_attributes(fd, &self.extended_attributes)?;
            // SAFETY: `fd` is open and mode is restricted to permission/special bits.
            check_zero(unsafe { libc::fchmod(fd, self.mode) })?;
            if let Some(acl) = &self.acl {
                acl.apply(fd)?;
            }

            let actual = stat_fd(fd)?;
            if actual.st_uid != self.uid
                || actual.st_gid != self.gid
                || actual.st_mode & MODE_MASK != self.mode
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "owner, group, mode, and ACL did not reproduce exactly",
                ));
            }

            let flags = c_ulong::from(self.flags);
            // SAFETY: `fd` is open and flags came from the source's `fstat`.
            check_zero(unsafe { libc::fchflags(fd, flags) })?;
            if stat_fd(fd)?.st_flags != self.flags {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "file flags did not reproduce exactly",
                ));
            }
            destination.sync_all()
        }
    }

    fn ensure_reproducible_flags(flags: libc::fflags_t) -> io::Result<()> {
        if flags & UNREPRODUCIBLE_FLAGS == 0 {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "file flags require writing in place",
            ))
        }
    }

    fn detect_acl_kind(fd: RawFd) -> io::Result<Option<AclKind>> {
        if pathconf_flag(fd, libc::_PC_ACL_NFS4)? {
            return Ok(Some(AclKind::Nfs4));
        }
        if pathconf_flag(fd, libc::_PC_ACL_EXTENDED)? {
            return Ok(Some(AclKind::PosixAccess));
        }
        Ok(None)
    }

    fn pathconf_flag(fd: RawFd, name: c_int) -> io::Result<bool> {
        // SAFETY: FreeBSD exposes the calling thread's errno pointer.
        unsafe { libc::__error().write(0) };
        // SAFETY: `fd` is open and `name` is a supported pathconf selector.
        let result = unsafe { libc::fpathconf(fd, name) };
        if result >= 0 {
            return Ok(result > 0);
        }
        // SAFETY: reading the thread-local errno value is valid after `fpathconf`.
        let errno = unsafe { libc::__error().read() };
        if errno == libc::EINVAL {
            return Ok(false);
        }
        if errno == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "fpathconf returned -1 without setting errno",
            ));
        }
        Err(io::Error::from_raw_os_error(errno))
    }

    fn stat_fd(fd: RawFd) -> io::Result<libc::stat> {
        let mut stat = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `stat` points to sufficient uninitialized storage and `fd` is open.
        check_zero(unsafe { libc::fstat(fd, stat.as_mut_ptr()) })?;
        // SAFETY: successful `fstat` initialized the full structure.
        Ok(unsafe { stat.assume_init() })
    }

    fn list_names(fd: RawFd, namespace: c_int) -> io::Result<Vec<CString>> {
        let encoded = read_variable(|data, length| unsafe {
            libc::extattr_list_fd(fd, namespace, data, length)
        })?;
        let mut names = Vec::new();
        let mut remaining = encoded.as_slice();
        while !remaining.is_empty() {
            let length = usize::from(remaining[0]);
            remaining = &remaining[1..];
            if length == 0 || remaining.len() < length {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "malformed FreeBSD extattr name list",
                ));
            }
            let (name, tail) = remaining.split_at(length);
            names.push(CString::new(name).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "extended attribute name contains NUL",
                )
            })?);
            remaining = tail;
        }
        Ok(names)
    }

    fn list_names_for_caller(fd: RawFd, namespace: c_int) -> io::Result<Vec<CString>> {
        match list_names(fd, namespace) {
            Ok(names) => Ok(names),
            Err(error)
                if namespace == libc::EXTATTR_NAMESPACE_SYSTEM
                    && matches!(error.raw_os_error(), Some(libc::EPERM | libc::EACCES)) =>
            {
                // ACLs use their dedicated API; inaccessible kernel-managed attributes cannot
                // be read or rewritten by this caller and retain filesystem policy defaults.
                Ok(Vec::new())
            }
            Err(error) => Err(error),
        }
    }

    fn read_variable(
        mut operation: impl FnMut(*mut c_void, size_t) -> ssize_t,
    ) -> io::Result<Vec<u8>> {
        let estimate = checked_count(operation(ptr::null_mut(), 0))?;
        let mut capacity = estimate
            .checked_add(1)
            .ok_or_else(|| io::Error::from(io::ErrorKind::OutOfMemory))?;
        loop {
            let mut buffer = vec![0_u8; capacity];
            let count = checked_count(operation(buffer.as_mut_ptr().cast(), capacity))?;
            if count < capacity {
                buffer.truncate(count);
                return Ok(buffer);
            }
            capacity = capacity
                .checked_mul(2)
                .ok_or_else(|| io::Error::from(io::ErrorKind::OutOfMemory))?;
        }
    }

    fn reconcile_extended_attributes(fd: RawFd, expected: &[ExtendedAttribute]) -> io::Result<()> {
        for namespace in [libc::EXTATTR_NAMESPACE_USER, libc::EXTATTR_NAMESPACE_SYSTEM] {
            for name in list_names_for_caller(fd, namespace)? {
                if is_acl_storage_attribute(namespace, &name) {
                    continue;
                }
                if !expected
                    .iter()
                    .any(|attribute| attribute.namespace == namespace && attribute.name == name)
                {
                    // SAFETY: `fd` and name are valid for the selected namespace.
                    check_zero(unsafe { libc::extattr_delete_fd(fd, namespace, name.as_ptr()) })?;
                }
            }
        }
        for attribute in expected {
            // SAFETY: attribute buffers and the destination descriptor remain live for the call.
            let written = checked_count(unsafe {
                libc::extattr_set_fd(
                    fd,
                    attribute.namespace,
                    attribute.name.as_ptr(),
                    attribute.value.as_ptr().cast(),
                    attribute.value.len(),
                )
            })?;
            if written != attribute.value.len() {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "short extended attribute write",
                ));
            }
        }
        Ok(())
    }

    fn is_acl_storage_attribute(namespace: c_int, name: &CString) -> bool {
        namespace == libc::EXTATTR_NAMESPACE_SYSTEM
            && matches!(
                name.as_bytes(),
                b"posix1e.acl_access" | b"posix1e.acl_default" | b"nfs4.acl"
            )
    }

    fn checked_count(result: ssize_t) -> io::Result<usize> {
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        usize::try_from(result)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid byte count"))
    }

    fn check_zero(result: c_int) -> io::Result<()> {
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

#[cfg(not(windows))]
fn publish_new_file(path: &Path, temp_file: tempfile::NamedTempFile) -> Result<()> {
    temp_file
        .persist_noclobber(path)
        .map(|_| ())
        .map_err(|error| error.error)
        .with_context(|| format!("failed to publish new file {path:?}"))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn publish_replacement(
    path: &Path,
    temp_file: tempfile::NamedTempFile,
    expected: SaveReceipt,
    published: SaveReceipt,
) -> Result<()> {
    exchange_paths(temp_file.path(), path)
        .with_context(|| format!("atomic replacement with recovery is unavailable for {path:?}"))?;

    let recovery_path = temp_file
        .into_temp_path()
        .keep()
        .context("failed to retain displaced file after replacement")?;
    finish_replacement(path, recovery_path, expected, published)
}

#[cfg(unix)]
fn finish_replacement(
    path: &Path,
    recovery_path: PathBuf,
    expected: SaveReceipt,
    published: SaveReceipt,
) -> Result<()> {
    let recovery_error = |error: anyhow::Error| {
        error.context(SaveConflict {
            found: Some(published),
            recovery_path: Some(recovery_path.clone()),
        })
    };
    let displaced = std::fs::File::open(&recovery_path)
        .with_context(|| format!("failed to inspect displaced file for {path:?}"))
        .map_err(recovery_error)?;
    displaced
        .sync_all()
        .with_context(|| format!("failed to flush displaced file for {path:?}"))
        .map_err(recovery_error)?;
    let found = save_receipt(&displaced).map_err(recovery_error)?;
    let hard_link_count =
        hard_link_count_for_file(&displaced).map_err(|error| recovery_error(error.into()))?;
    sync_directory(
        recovery_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new(".")),
    )
    .map_err(recovery_error)?;
    if found != expected || hard_link_count != 1 {
        return Err(SaveConflict {
            found: Some(published),
            recovery_path: Some(recovery_path),
        }
        .into());
    }
    drop(displaced);
    std::fs::remove_file(&recovery_path)
        .with_context(|| format!("failed to remove save backup {recovery_path:?}"))
        .map_err(recovery_error)?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn exchange_paths(first: &Path, second: &Path) -> io::Result<()> {
    let first = path_to_c_string(first)?;
    let second = path_to_c_string(second)?;
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            first.as_ptr(),
            libc::AT_FDCWD,
            second.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "macos")]
fn exchange_paths(first: &Path, second: &Path) -> io::Result<()> {
    let first = path_to_c_string(first)?;
    let second = path_to_c_string(second)?;
    let result = unsafe { libc::renamex_np(first.as_ptr(), second.as_ptr(), libc::RENAME_SWAP) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "freebsd")]
fn publish_replacement(
    path: &Path,
    temp_file: tempfile::NamedTempFile,
    expected: SaveReceipt,
    published: SaveReceipt,
) -> Result<()> {
    publish_replacement_with_recovery(path, temp_file, expected, published, || Ok(()))
}

#[cfg(all(unix, any(target_os = "freebsd", test)))]
fn publish_replacement_with_recovery(
    path: &Path,
    temp_file: tempfile::NamedTempFile,
    expected: SaveReceipt,
    published: SaveReceipt,
    before_publish: impl FnOnce() -> Result<()>,
) -> Result<()> {
    // FreeBSD 13.2 cannot exchange names atomically. Moving the actual destination
    // retains even a concurrent replacement; a hard-link backup followed by rename
    // could instead overwrite an inode that was never backed up.
    let mut recovery_path = create_save_temp_file(path, false)?.into_temp_path();
    recovery_path.disable_cleanup(true);
    if let Err(error) = std::fs::rename(path, &recovery_path) {
        recovery_path.disable_cleanup(false);
        return Err(error).with_context(|| format!("failed to retain destination {path:?}"));
    }

    let mut replacement_path = temp_file.into_temp_path();
    replacement_path.disable_cleanup(true);
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let publish = (|| -> Result<()> {
        std::fs::File::open(&recovery_path)?.sync_all()?;
        sync_directory(parent)?;
        before_publish()?;
        // link fails if another writer populated the name during the gap.
        std::fs::hard_link(&replacement_path, path)?;
        Ok(())
    })();
    if let Err(error) = publish {
        let restore = std::fs::hard_link(&recovery_path, path)
            .map_err(anyhow::Error::from)
            .and_then(|()| {
                sync_directory(parent)?;
                std::fs::remove_file(&recovery_path)?;
                sync_directory(parent)
            });
        return Err(error).with_context(|| match restore {
            Ok(()) => format!(
                "failed to publish {path:?}; restored destination; replacement retained at {replacement_path:?}"
            ),
            Err(restore_error) => format!(
                "failed to publish {path:?}; recovery incomplete: {restore_error:#}; inspect destination and recovery path {recovery_path:?}; replacement retained at {replacement_path:?}"
            ),
        });
    }

    // Keep both recovery names until the destination link is durable.
    sync_directory(parent).with_context(|| format!(
        "failed to flush replacement for {path:?}; original retained at {recovery_path:?}, replacement retained at {replacement_path:?}"
    ))?;
    std::fs::remove_file(&replacement_path).with_context(|| format!(
        "failed to remove staging file {replacement_path:?}; original retained at {recovery_path:?}"
    ))?;
    finish_replacement(path, recovery_path.to_path_buf(), expected, published)
}

#[cfg(all(test, unix))]
mod recovery_publication_tests {
    use super::*;

    fn staged_replacement(path: &Path) -> Result<(tempfile::NamedTempFile, SaveReceipt)> {
        let mut staged = create_save_temp_file(path, false)?;
        staged.write_all(b"new")?;
        staged.as_file().sync_all()?;
        let receipt = save_receipt(staged.as_file())?;
        Ok((staged, receipt))
    }

    #[test]
    fn replacement_succeeds_and_cleans_recovery_files() -> Result<()> {
        let directory = TempDir::new()?;
        let path = directory.path().join("file");
        std::fs::write(&path, b"old")?;
        let expected = save_receipt(&std::fs::File::open(&path)?)?;
        let (staged, published) = staged_replacement(&path)?;

        publish_replacement_with_recovery(&path, staged, expected, published, || Ok(()))?;

        assert_eq!(std::fs::read(&path)?, b"new");
        assert_eq!(std::fs::read_dir(directory.path())?.count(), 1);
        assert_eq!(hard_link_count_for_file(&std::fs::File::open(path)?)?, 1);
        Ok(())
    }

    #[test]
    fn concurrent_replacement_is_retained() -> Result<()> {
        let directory = TempDir::new()?;
        let path = directory.path().join("file");
        std::fs::write(&path, b"old")?;
        let original = std::fs::File::open(&path)?;
        let expected = save_receipt(&original)?;
        let (staged, published) = staged_replacement(&path)?;
        std::fs::remove_file(&path)?;
        std::fs::write(&path, b"external")?;

        let error =
            publish_replacement_with_recovery(&path, staged, expected, published, || Ok(()))
                .expect_err("concurrent replacement must be reported");

        let conflict = error.downcast_ref::<SaveConflict>().expect("save conflict");
        assert_eq!(std::fs::read(&path)?, b"new");
        assert_eq!(
            std::fs::read(conflict.recovery_path.as_ref().expect("recovery path"))?,
            b"external"
        );
        Ok(())
    }

    #[test]
    fn publication_failure_restores_destination_and_retains_contents() -> Result<()> {
        let directory = TempDir::new()?;
        let path = directory.path().join("file");
        std::fs::write(&path, b"old")?;
        let expected = save_receipt(&std::fs::File::open(&path)?)?;
        let (staged, published) = staged_replacement(&path)?;
        let replacement_path = staged.path().to_path_buf();

        let error = publish_replacement_with_recovery(&path, staged, expected, published, || {
            anyhow::bail!("injected publication failure")
        })
        .expect_err("publication must fail");

        assert!(format!("{error:#}").contains("restored destination"));
        assert_eq!(std::fs::read(&path)?, b"old");
        assert_eq!(hard_link_count_for_file(&std::fs::File::open(&path)?)?, 1);
        assert_eq!(std::fs::read(replacement_path)?, b"new");
        Ok(())
    }

    #[test]
    fn concurrent_create_is_not_clobbered_by_publication_or_restore() -> Result<()> {
        let directory = TempDir::new()?;
        let path = directory.path().join("file");
        std::fs::write(&path, b"old")?;
        let expected = save_receipt(&std::fs::File::open(&path)?)?;
        let (staged, published) = staged_replacement(&path)?;
        let replacement_path = staged.path().to_path_buf();

        let error = publish_replacement_with_recovery(&path, staged, expected, published, || {
            assert!(!path.exists());
            std::fs::write(&path, b"external")?;
            Ok(())
        })
        .expect_err("concurrent create must prevent publication");

        assert!(format!("{error:#}").contains("recovery incomplete"));
        assert_eq!(std::fs::read(&path)?, b"external");
        assert_eq!(std::fs::read(&replacement_path)?, b"new");
        let recovery_paths = std::fs::read_dir(directory.path())?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<io::Result<Vec<_>>>()?;
        let originals = recovery_paths
            .iter()
            .filter(|candidate| **candidate != path && **candidate != replacement_path)
            .map(std::fs::read)
            .collect::<io::Result<Vec<_>>>()?;
        assert_eq!(originals, vec![b"old".to_vec()]);
        Ok(())
    }
}

#[cfg(windows)]
fn publish_new_file(path: &Path, temp_file: tempfile::NamedTempFile) -> Result<()> {
    let (file, temp_path) = temp_file.into_parts();
    drop(file);
    windows_make_temp_permanent(&temp_path)?;
    windows_move_new_file(&temp_path, path)
}

#[cfg(windows)]
fn publish_replacement(
    path: &Path,
    temp_file: tempfile::NamedTempFile,
    expected: SaveReceipt,
    published: SaveReceipt,
) -> Result<()> {
    let (file, mut temp_path) = temp_file.into_parts();
    drop(file);
    windows_make_temp_permanent(&temp_path)?;
    let mut backup_path = create_windows_backup_path(path)?;

    match windows_replace_file(&temp_path, path, &backup_path) {
        Ok(()) => {
            if let Err(error) = sync_replaced_windows_file(path) {
                backup_path.disable_cleanup(true);
                return Err(error).with_context(|| {
                    format!(
                        "replacement was published but could not be flushed; original retained at {backup_path:?}"
                    )
                });
            }
            let found = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&backup_path)
                .with_context(|| format!("failed to inspect displaced file for {path:?}"))
                .and_then(|file| {
                    file.sync_all()
                        .with_context(|| format!("failed to flush displaced file for {path:?}"))?;
                    Ok((save_receipt(&file)?, hard_link_count_for_file(&file)?))
                });
            let (found, hard_link_count) = match found {
                Ok(found) => found,
                Err(error) => {
                    backup_path.disable_cleanup(true);
                    return Err(error).with_context(|| {
                        format!("replacement was published; displaced contents retained at {backup_path:?}")
                    });
                }
            };
            if found != expected || hard_link_count != 1 {
                let recovery_path = backup_path
                    .keep()
                    .context("failed to retain displaced save-conflict contents")?;
                return Err(SaveConflict {
                    found: Some(published),
                    recovery_path: Some(recovery_path),
                }
                .into());
            }
            if let Err(error) = std::fs::remove_file(&backup_path)
                && error.kind() != io::ErrorKind::NotFound
            {
                log::warn!("failed to remove save backup {backup_path:?}: {error}");
            }
            Ok(())
        }
        Err(replace_error) => {
            let destination_missing = matches!(
                std::fs::symlink_metadata(path),
                Err(error) if error.kind() == io::ErrorKind::NotFound
            );
            if destination_missing && std::fs::symlink_metadata(&backup_path).is_ok() {
                match windows_move_new_file(&backup_path, path) {
                    Ok(()) => {
                        return Err(replace_error).with_context(|| {
                            format!("failed to replace {path:?}; restored original")
                        });
                    }
                    Err(restore_error) => {
                        temp_path.disable_cleanup(true);
                        backup_path.disable_cleanup(true);
                        return Err(replace_error).with_context(|| {
                            format!(
                                "failed to replace {path:?}; recovery failed: {restore_error:#}; replacement retained at {temp_path:?}, original retained at {backup_path:?}"
                            )
                        });
                    }
                }
            }

            Err(replace_error).with_context(|| format!("failed to replace {path:?}"))
        }
    }
}

#[cfg(not(any(unix, windows)))]
fn publish_replacement(
    path: &Path,
    _temp_file: tempfile::NamedTempFile,
    _expected: SaveReceipt,
    _published: SaveReceipt,
) -> Result<()> {
    anyhow::bail!("atomic replacement with recovery is unavailable for {path:?}")
}

fn write_rope(file: &mut std::fs::File, text: &Rope, line_ending: LineEnding) -> io::Result<()> {
    let buffer_size = text.summary().len.clamp(1, 10 * 1024);
    let mut writer = io::BufWriter::with_capacity(buffer_size, file);
    for chunk in text::chunks_with_line_ending(text, line_ending) {
        writer.write_all(chunk.as_bytes())?;
    }
    writer.flush()
}

/// Gives a temporary file the mode, and where it differs from ours the ownership, of the
/// destination it is about to replace. `NamedTempFile` is created 0600 and `persist` keeps the
/// temp file's own metadata, so without this a replaced file loses its permissions. Returns an
/// error rather than proceeding when ownership cannot be reproduced, which sends the caller
/// back to writing in place.
#[cfg(not(windows))]
fn copy_permissions_from_destination(
    path: &Path,
    temp_file: &tempfile::NamedTempFile,
) -> Result<()> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        // A file that does not exist yet has nothing to preserve.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    temp_file
        .as_file()
        .set_permissions(metadata.permissions())?;
    copy_ownership_from_destination(&metadata, temp_file.path())?;
    Ok(())
}

#[cfg(unix)]
fn copy_ownership_from_destination(metadata: &std::fs::Metadata, temp_path: &Path) -> Result<()> {
    let (uid, gid) = (metadata.uid(), metadata.gid());
    if uid == unsafe { libc::geteuid() } && gid == unsafe { libc::getegid() } {
        return Ok(());
    }
    std::os::unix::fs::chown(temp_path, Some(uid), Some(gid))
        .with_context(|| format!("Failed to preserve ownership of {:?}", temp_path))
}

#[cfg(not(any(unix, windows)))]
fn copy_ownership_from_destination(_: &std::fs::Metadata, _: &Path) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn hard_link_count(_: &Path, metadata: &std::fs::Metadata) -> io::Result<u64> {
    Ok(metadata.nlink())
}

#[cfg(unix)]
fn hard_link_count_for_file(file: &std::fs::File) -> io::Result<u64> {
    Ok(file.metadata()?.nlink())
}

#[cfg(target_os = "windows")]
struct WindowsFileInformation {
    identity: FileIdentity,
    hard_link_count: u64,
}

#[cfg(target_os = "windows")]
fn windows_file_information(file: &std::fs::File) -> Result<WindowsFileInformation> {
    use std::{mem::MaybeUninit, os::windows::io::AsRawHandle as _};
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle},
    };

    let mut information = MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), information.as_mut_ptr())? };
    // SAFETY: `GetFileInformationByHandle` initialized the structure after succeeding.
    let information = unsafe { information.assume_init() };
    Ok(WindowsFileInformation {
        identity: FileIdentity {
            volume_serial_number: information.dwVolumeSerialNumber,
            file_index: (u64::from(information.nFileIndexHigh) << 32)
                | u64::from(information.nFileIndexLow),
        },
        hard_link_count: u64::from(information.nNumberOfLinks),
    })
}

#[cfg(target_os = "windows")]
fn hard_link_count(path: &Path, _: &std::fs::Metadata) -> io::Result<u64> {
    let file = std::fs::File::open(path)?;

    windows_file_information(&file)
        .map(|information| information.hard_link_count)
        .map_err(io::Error::other)
}

#[cfg(target_os = "windows")]
fn hard_link_count_for_file(file: &std::fs::File) -> io::Result<u64> {
    windows_file_information(file)
        .map(|information| information.hard_link_count)
        .map_err(io::Error::other)
}

#[cfg(not(any(unix, target_os = "windows")))]
fn hard_link_count(_: &Path, _: &std::fs::Metadata) -> io::Result<u64> {
    Ok(1)
}

#[cfg(not(any(unix, target_os = "windows")))]
fn hard_link_count_for_file(_file: &std::fs::File) -> io::Result<u64> {
    Ok(1)
}

/// Flushes the directory entry produced by a rename. The rename itself is atomic, but until the
/// directory's own metadata is synced a system crash can leave the destination pointing at
/// neither the old nor the new file.
#[cfg(not(target_os = "windows"))]
fn fsync_parent_dir(path: &Path) -> io::Result<()> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    std::fs::File::open(parent)?.sync_all()
}

#[cfg(target_os = "windows")]
fn windows_make_temp_permanent(path: &Path) -> Result<()> {
    use windows::{
        Win32::Storage::FileSystem::{FILE_ATTRIBUTE_NORMAL, SetFileAttributesW},
        core::HSTRING,
    };

    unsafe { SetFileAttributesW(&HSTRING::from(path.as_os_str()), FILE_ATTRIBUTE_NORMAL)? };
    Ok(())
}

#[cfg(target_os = "windows")]
fn windows_move_new_file(source: &Path, target: &Path) -> Result<()> {
    use windows::{
        Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW},
        core::HSTRING,
    };

    unsafe {
        MoveFileExW(
            &HSTRING::from(source.as_os_str()),
            &HSTRING::from(target.as_os_str()),
            MOVEFILE_WRITE_THROUGH,
        )?
    };
    Ok(())
}

#[cfg(target_os = "windows")]
fn create_windows_backup_path(destination: &Path) -> Result<tempfile::TempPath> {
    let parent = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let backup = tempfile::Builder::new()
        .prefix(SAVE_BACKUP_PREFIX)
        .tempfile_in(parent)
        .with_context(|| format!("failed to reserve backup path for {destination:?}"))?;
    let backup_path = backup.into_temp_path();
    std::fs::remove_file(&backup_path)
        .with_context(|| format!("failed to prepare backup path for {destination:?}"))?;
    Ok(backup_path)
}

#[cfg(target_os = "windows")]
fn windows_replace_file(replacement: &Path, destination: &Path, backup: &Path) -> Result<()> {
    use windows::{
        Win32::Storage::FileSystem::{REPLACE_FILE_FLAGS, ReplaceFileW},
        core::HSTRING,
    };

    unsafe {
        ReplaceFileW(
            &HSTRING::from(destination.as_os_str()),
            &HSTRING::from(replacement.as_os_str()),
            &HSTRING::from(backup.as_os_str()),
            REPLACE_FILE_FLAGS::default(),
            None,
            None,
        )?
    };
    Ok(())
}

#[cfg(target_os = "windows")]
fn sync_replaced_windows_file(path: &Path) -> Result<()> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("failed to reopen replaced file {path:?}"))?
        .sync_all()
        .with_context(|| format!("failed to flush replaced file {path:?}"))
}
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use gpui::BackgroundExecutor;
    use std::os::unix::fs::OpenOptionsExt as _;

    #[gpui::test]
    async fn test_git_command_times_out_and_kills_git(executor: BackgroundExecutor) {
        executor.allow_parking();
        let fs = RealFs::new(None, executor.clone());
        let temp_dir = tempfile::TempDir::new().unwrap();
        let repository = temp_dir.path().join("repository");
        let fifo_path = repository.join(".git/included");
        fs.git_command(
            Path::new("git"),
            temp_dir.path(),
            ["init", "--quiet", "repository"].map(String::from).to_vec(),
        )
        .await
        .unwrap();
        let fifo_c_string =
            std::ffi::CString::new(fifo_path.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo_c_string.as_ptr(), 0o600) }, 0);
        fs.git_command(
            Path::new("git"),
            &repository,
            ["config", "include.path", "included"]
                .map(String::from)
                .to_vec(),
        )
        .await
        .unwrap();

        let git_command = executor.spawn({
            let fs = fs.clone();
            let repository = repository.clone();
            async move {
                fs.git_command(
                    Path::new("git"),
                    &repository,
                    ["rev-parse", "--git-dir"].map(String::from).to_vec(),
                )
                .await
            }
        });
        let open_writer = || {
            std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&fifo_path)
        };
        executor.run_until_parked();
        let mut writers = Vec::new();
        for _ in 0..50 {
            if let Ok(writer) = open_writer() {
                writers.push(writer);
                break;
            }
            executor.timer(Duration::from_millis(10)).await;
        }
        assert_eq!(writers.len(), 1, "git never opened the included config");
        executor.advance_clock(Duration::from_secs(5));
        executor.run_until_parked();
        let error = git_command
            .now_or_never()
            .expect("git command is still running")
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("git command in {repository:?} timed out")
        );

        let mut has_reader = true;
        for _ in 0..50 {
            match open_writer() {
                Ok(writer) => writers.push(writer),
                Err(_) => {
                    has_reader = false;
                    break;
                }
            }
            executor.timer(Duration::from_millis(10)).await;
        }
        drop(writers);
        assert!(!has_reader, "the timed out git process is still running");
    }
}
