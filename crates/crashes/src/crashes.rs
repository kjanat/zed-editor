use crash_handler::{CrashEventResult, CrashHandler};
use log::info;
use minidumper::{LoopAction, MinidumpBinary, Server, SocketName};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::{panic::Location, pin::Pin};

use system_specs::GpuSpecs;

use std::{
    collections::{BTreeMap, HashSet},
    env,
    fs::{self, File},
    io::{self, Read as _, Seek as _, SeekFrom},
    ops::Range,
    panic,
    path::{Path, PathBuf},
    process::{self},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

pub use minidumper::Client;

const CRASH_HANDLER_PING_TIMEOUT: Duration = Duration::from_secs(60);
const CRASH_HANDLER_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const LOG_TAIL_BYTES: u64 = 512 * 1024;

/// Force a backtrace to be printed on panic.
pub fn force_backtrace() {
    let old_hook = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        unsafe { env::set_var("RUST_BACKTRACE", "1") };
        old_hook(info);
        // prevent the macOS crash dialog from popping up
        if cfg!(target_os = "macos") {
            std::process::exit(1);
        }
    }));
}

/// Install crash signal handlers and spawn the crash-handler subprocess.
///
/// All work happens lazily in the returned future, so it runs on whichever
/// executor polls it. The keepalive task is passed to `spawn` so the caller
/// decides which executor to schedule it on.
pub fn init<F, S, C, P>(
    crash_init: InitCrashHandler,
    spawn: S,
    socket_path: P,
    wait_timer: C,
) -> impl Future<Output = Arc<Client>> + use<F, C, S, P>
where
    F: Future<Output = ()> + Send + Sync + 'static,
    C: (Fn(Duration) -> F) + Send + Sync + 'static,
    S: FnOnce(Pin<Box<dyn Future<Output = ()> + Send + 'static>>),
    P: FnOnce(u32) -> PathBuf,
{
    connect_and_keepalive(crash_init, socket_path, wait_timer, spawn)
}

/// Spawn the crash-handler subprocess, connect the IPC client, and run the
/// keepalive ping loop. This is the future returned by [`init`], so it runs on
/// whichever executor the caller polls it with.
async fn connect_and_keepalive<F, C, S, P>(
    crash_init: InitCrashHandler,
    socket_path: P,
    wait_timer: C,
    spawn: S,
) -> Arc<Client>
where
    F: Future<Output = ()> + Send + Sync + 'static,
    C: (Fn(Duration) -> F) + Send + Sync + 'static,
    S: FnOnce(Pin<Box<dyn Future<Output = ()> + Send + 'static>>),
    P: FnOnce(u32) -> PathBuf,
{
    let exe = env::current_exe().expect("unable to find ourselves");
    let socket_path = socket_path(process::id());
    let mut _crash_handler = spawn_crash_handler(&exe, &socket_path);
    info!("spawning crash handler process");
    let mut elapsed = Duration::ZERO;
    let retry_frequency = Duration::from_millis(100);
    let client = loop {
        if let Ok(client) = Client::with_name(SocketName::Path(&socket_path)) {
            info!("connected to crash handler process after {elapsed:?}");
            break client;
        }
        elapsed += retry_frequency;
        wait_timer(retry_frequency).await;
    };
    let client = Arc::new(client);
    send_crash_server_message(&client, CrashServerMessage::Init(crash_init));

    panic::set_hook({
        let client = client.clone();
        Box::new(move |payload| {
            panic_hook(
                client.clone(),
                payload.payload_as_str().unwrap_or("Box<Any>"),
                payload.location(),
            )
        })
    });
    info!("panic handler registered");
    #[cfg(target_os = "macos")]
    let thread_api = macos::ThreadApi::load();
    let handler = CrashHandler::attach(unsafe {
        let client = client.clone();
        let handler = move |crash_context: &crash_handler::CrashContext| {
            // set when the first minidump request is made to avoid generating duplicate crash reports
            static REQUESTED_MINIDUMP: AtomicBool = AtomicBool::new(false);

            // only request a minidump once
            let res = if REQUESTED_MINIDUMP
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                #[cfg(target_os = "macos")]
                let suspended_threads = thread_api.suspend_other_threads();

                // on macos this "ping" is needed to ensure that all our
                // `client.send_message` calls have been processed before we trigger the
                // minidump request.
                client.ping().ok();
                let r = client.request_dump(crash_context);
                // On macOS crash-handler still holds its own suspension guard.
                // Writing to stderr could wait forever for a suspended peer.
                #[cfg(not(target_os = "macos"))]
                if let Err(e) = &r {
                    eprintln!("failed to request dump: {:?}", e);
                }
                #[cfg(target_os = "macos")]
                drop(suspended_threads);
                r.is_ok()
            } else {
                true
            };
            CrashEventResult::Handled(res)
        };
        crash_handler::make_crash_event(handler)
    })
    .expect("failed to attach signal handler");

    info!("crash signal handlers installed");

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    if let Some(address) = abort_message_address() {
        send_crash_server_message(
            &client,
            CrashServerMessage::AbortMessageLocation(AbortMessageLocation {
                pid: process::id(),
                address,
            }),
        );
    }

    #[cfg(target_os = "linux")]
    handler.set_ptracer(Some(_crash_handler.id()));

    info!("crash handler registered");
    spawn(Box::pin({
        let client = client.clone();
        async move {
            let _handler = { handler };
            loop {
                if let Err(e) = client.ping() {
                    #[cfg(not(target_os = "windows"))]
                    log::error!(
                        "ping failed: {:?}, process exit status: {:?}",
                        e,
                        _crash_handler.try_status()
                    );
                    #[cfg(target_os = "windows")]
                    log::error!("ping failed: {:?}", e,);
                    break;
                };
                wait_timer(Duration::from_secs(10)).await;
            }
        }
    }));
    client
}

pub struct CrashServer {
    initialization_params: Mutex<Option<InitCrashHandler>>,
    panic_info: Mutex<Option<CrashPanic>>,
    active_gpu: Mutex<Option<system_specs::GpuSpecs>>,
    tags: Mutex<BTreeMap<String, String>>,
    abort_message_location: Mutex<Option<AbortMessageLocation>>,
    shutdown: Arc<AtomicBool>,
    has_connection: Arc<AtomicBool>,
    logs_dir: PathBuf,
    log_file: Option<PathBuf>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct CrashInfo {
    pub init: InitCrashHandler,
    pub panic: Option<CrashPanic>,
    pub minidump_error: Option<String>,
    #[serde(default)]
    pub environment_scrubbed: bool,
    /// The diagnostic the C runtime recorded before aborting the process, e.g.
    /// glibc's "free(): invalid pointer". Only present when the crash was a
    /// runtime-initiated abort rather than a signal like SIGSEGV or a panic.
    #[serde(default)]
    pub abort_message: Option<String>,
    pub gpus: Vec<system_specs::GpuInfo>,
    pub active_gpu: Option<system_specs::GpuSpecs>,
    /// Session state the crashed application attached with [`set_tag`], keyed
    /// by Sentry submission field.
    #[serde(default)]
    pub tags: BTreeMap<String, String>,
}

/// Where to find the C runtime's abort diagnostic in the crashed process's
/// memory. Sent by the client at startup so that after a crash the server can
/// recover the message with `process_vm_readv`; the crashed process itself
/// can't safely do this work, since its heap may be corrupt and its allocator
/// locks may be held by the crashed thread.
#[derive(Debug, Deserialize, Serialize, Clone, Copy)]
pub struct AbortMessageLocation {
    pub pid: u32,
    pub address: u64,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct InitCrashHandler {
    pub session_id: String,
    pub zed_version: String,
    pub binary: String,
    pub release_channel: String,
    pub commit_sha: String,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct CrashPanic {
    pub message: String,
    pub span: String,
}

/// The Sentry field identifying the crashing user, which the uploader falls
/// back to filling in itself when a session never reported one.
pub const SENTRY_USER_ID: &str = "sentry[user][id]";

pub const SCRUB_FAILURE: &str = "Failed to scrub the minidump";

#[derive(Debug, Clone)]
pub struct UserInfo {
    pub metrics_id: Option<String>,
    pub is_staff: Option<bool>,
}

fn send_crash_server_message(crash_client: &Arc<Client>, message: CrashServerMessage) {
    let data = match serde_json::to_vec(&message) {
        Ok(data) => data,
        Err(err) => {
            log::warn!("Failed to serialize crash server message: {:?}", err);
            return;
        }
    };

    if let Err(err) = crash_client.send_message(0, data) {
        log::warn!("Failed to send data to crash server {:?}", err);
    }
}

pub fn set_gpu_info(crash_client: &Arc<Client>, specs: GpuSpecs) {
    send_crash_server_message(crash_client, CrashServerMessage::GPUInfo(specs));
}

pub fn set_user_info(crash_client: &Arc<Client>, info: UserInfo) {
    set_tags(
        crash_client,
        [
            (SENTRY_USER_ID, info.metrics_id),
            (
                "sentry[user][is_staff]",
                info.is_staff.map(|is_staff| is_staff.to_string()),
            ),
        ],
    );
}

/// Attaches a value to every crash this session produces from now on, or clears
/// it when `value` is `None`. A later call with the same key replaces the
/// earlier value, so independent callers can each track state that changes
/// during a session without coordinating.
///
/// `key` is the Sentry submission field to upload the value under, such as
/// `sentry[user][username]` or any name under `sentry[tags]`, which is why the
/// value reaches Sentry without the crash handler modelling what it means.
pub fn set_tag(crash_client: &Arc<Client>, key: impl Into<String>, value: Option<String>) {
    set_tags(crash_client, [(key, value)]);
}

/// Applies several tag updates as one crash-handler message, so a crash cannot
/// observe part of a logical state change.
pub fn set_tags<K>(crash_client: &Arc<Client>, tags: impl IntoIterator<Item = (K, Option<String>)>)
where
    K: Into<String>,
{
    let tags = tags
        .into_iter()
        .map(|(key, value)| (key.into(), value))
        .collect::<Vec<_>>();
    debug_assert!(
        tags.iter().all(|(key, _)| key.starts_with("sentry[")),
        "crash tag keys must be Sentry submission fields"
    );
    send_crash_server_message(crash_client, CrashServerMessage::SetTags(tags));
}

/// Requests an orderly exit from the crash-handler sidecar.
pub fn shutdown_crash_handler(crash_client: &Arc<Client>) {
    send_crash_server_message(crash_client, CrashServerMessage::Shutdown);
}

#[derive(Serialize, Deserialize, Debug)]
enum CrashServerMessage {
    Init(InitCrashHandler),
    Panic(CrashPanic),
    GPUInfo(GpuSpecs),
    SetTags(Vec<(String, Option<String>)>),
    AbortMessageLocation(AbortMessageLocation),
    Shutdown,
}

/// glibc records the diagnostic it prints just before aborting (malloc integrity
/// failures like "free(): invalid pointer", assertion failures, stack-smashing
/// reports) in the private global `__abort_msg`, specifically so it can be
/// recovered post-mortem. Resolve its address here, in a safe context at startup.
/// The symbol is only exported at the GLIBC_PRIVATE version, which plain `dlsym`
/// won't resolve, and it has no stability guarantee, so a null result (e.g. musl,
/// or a future glibc removing it) just disables this diagnostic.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn abort_message_address() -> Option<u64> {
    let ptr = unsafe {
        libc::dlvsym(
            libc::RTLD_DEFAULT,
            c"__abort_msg".as_ptr(),
            c"GLIBC_PRIVATE".as_ptr(),
        )
    };
    std::ptr::NonNull::new(ptr).map(|ptr| ptr.as_ptr() as u64)
}

/// Read the crashed process's abort diagnostic. `__abort_msg` points to a
/// `struct abort_msg_s { unsigned int size; char msg[]; }` that glibc allocates
/// with mmap so that it stays intact even when the heap is corrupt. `size` is
/// the total byte size of that mapping (header included, rounded up to whole
/// pages), not the message length; the message itself is NUL-terminated.
#[cfg(target_os = "linux")]
fn read_abort_message(location: AbortMessageLocation) -> Option<String> {
    let pointer_bytes = read_process_memory(location.pid, location.address, size_of::<usize>())?;
    let message_address = usize::from_ne_bytes(pointer_bytes.try_into().ok()?) as u64;
    if message_address == 0 {
        return None;
    }
    let size_bytes = read_process_memory(location.pid, message_address, size_of::<u32>())?;
    let size = u32::from_ne_bytes(size_bytes.try_into().ok()?);
    let message_bytes = read_process_memory(
        location.pid,
        message_address + size_of::<u32>() as u64,
        abort_message_read_len(size)?,
    )?;
    parse_abort_message(&message_bytes)
}

/// How many message bytes to read given the `size` field of glibc's
/// `abort_msg_s`. `size` holds the total size of the mmap'd allocation, so a
/// value that isn't a whole number of pages means the layout has changed and
/// we shouldn't trust it. Reading is capped at (one page minus the header),
/// which both bounds the work and ensures the read never extends past the end
/// of the mapping.
#[cfg(any(target_os = "linux", test))]
fn abort_message_read_len(size: u32) -> Option<usize> {
    // Every Linux page size (4 KiB, 16 KiB, 64 KiB, ...) is a multiple of 4 KiB.
    const PAGE_MULTIPLE: usize = 4096;
    const MAX_READ: usize = 4096;

    let size = size as usize;
    if size == 0 || !size.is_multiple_of(PAGE_MULTIPLE) {
        log::warn!("__abort_msg size field {size} is not page-rounded; layout may have changed");
        return None;
    }
    Some(size.min(MAX_READ) - size_of::<u32>())
}

/// The message is NUL-terminated inside a zero-filled mapping, so truncate at
/// the first NUL; `trim` alone would keep the padding, since NUL is not
/// whitespace.
#[cfg(any(target_os = "linux", test))]
fn parse_abort_message(bytes: &[u8]) -> Option<String> {
    let len = bytes
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(bytes.len());
    let message = String::from_utf8_lossy(&bytes[..len]).trim().to_string();
    (!message.is_empty()).then_some(message)
}

#[cfg(target_os = "linux")]
fn read_process_memory(pid: u32, address: u64, len: usize) -> Option<Vec<u8>> {
    let mut buffer = vec![0u8; len];
    let local = libc::iovec {
        iov_base: buffer.as_mut_ptr().cast(),
        iov_len: len,
    };
    let remote = libc::iovec {
        iov_base: address as *mut libc::c_void,
        iov_len: len,
    };
    let bytes_read =
        unsafe { libc::process_vm_readv(pid as libc::pid_t, &local, 1, &remote, 1, 0) };
    if bytes_read < 0 {
        log::warn!(
            "process_vm_readv of {len} bytes at {address:#x} in pid {pid} failed: {}",
            io::Error::last_os_error()
        );
        return None;
    }
    if bytes_read as usize != len {
        log::warn!(
            "process_vm_readv short read at {address:#x} in pid {pid}: {bytes_read} of {len} bytes"
        );
        return None;
    }
    Some(buffer)
}

impl minidumper::ServerHandler for CrashServer {
    fn create_minidump_file(&self) -> Result<(File, PathBuf), io::Error> {
        // On macOS dump requests use a different transport from initialization.
        // Reject an early request instead of writing a dump without a session.
        let session_id = self
            .initialization_params
            .lock()
            .as_ref()
            .ok_or_else(|| io::Error::other("Missing crash reporter initialization data"))?
            .session_id
            .clone();
        let dump_path = self.logs_dir.join(session_id).with_extension("dmp");
        let file = File::create(&dump_path)?;
        Ok((file, dump_path))
    }

    fn on_minidump_created(&self, result: Result<MinidumpBinary, minidumper::Error>) -> LoopAction {
        let (minidump_error, environment_scrubbed) = match result {
            Ok(MinidumpBinary { mut file, path, .. }) => {
                use io::Write;
                file.flush().ok();
                // TODO: clean this up once https://github.com/EmbarkStudios/crash-handling/issues/101 is addressed
                drop(file);
                match finish_minidump(&path) {
                    Ok(()) => (None, true),
                    Err(error) => {
                        if let Err(remove_error) = fs::remove_file(&path) {
                            log::error!(
                                "Failed to remove an unscrubbed minidump, skipping its crash report: {remove_error}"
                            );
                            return LoopAction::Exit;
                        }
                        (Some(format!("{SCRUB_FAILURE}: {error}")), false)
                    }
                }
            }
            Err(e) => (Some(format!("{e:?}")), false),
        };

        #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
        let gpus = vec![];

        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        let gpus = match system_specs::read_gpu_info_from_sys_class_drm() {
            Ok(gpus) => gpus,
            Err(err) => {
                log::warn!("Failed to collect GPU information for crash report: {err}");
                vec![]
            }
        };

        // The crashed process is still alive at this point: it stays parked in
        // its signal handler until the server acknowledges the dump request,
        // which happens after this callback returns.
        #[cfg(target_os = "linux")]
        let abort_message = (*self.abort_message_location.lock()).and_then(read_abort_message);
        #[cfg(not(target_os = "linux"))]
        let abort_message = None;

        let Some(init) = self.initialization_params.lock().clone() else {
            log::error!("Cannot associate the minidump with a crash session");
            return LoopAction::Exit;
        };
        let crash_info = CrashInfo {
            init,
            panic: self.panic_info.lock().clone(),
            minidump_error,
            environment_scrubbed,
            abort_message,
            active_gpu: self.active_gpu.lock().clone(),
            gpus,
            tags: self.tags.lock().clone(),
        };

        let crash_data_path = self
            .logs_dir
            .join(&crash_info.init.session_id)
            .with_extension("json");

        fs::write(&crash_data_path, serde_json::to_vec(&crash_info).unwrap()).ok();

        if let Some(log_file) = &self.log_file
            && let Err(error) = write_log_tail(log_file, &crash_data_path.with_extension("log"))
        {
            log::warn!("Failed to save the log tail of the crashed session: {error}");
        }

        LoopAction::Exit
    }

    fn on_message(&self, _: u32, buffer: Vec<u8>) {
        let message: CrashServerMessage =
            serde_json::from_slice(&buffer).expect("invalid init data");
        match message {
            CrashServerMessage::Init(init_data) => {
                self.initialization_params.lock().replace(init_data);
            }
            CrashServerMessage::Panic(crash_panic) => {
                self.panic_info.lock().replace(crash_panic);
            }
            CrashServerMessage::GPUInfo(gpu_specs) => {
                self.active_gpu.lock().replace(gpu_specs);
            }
            CrashServerMessage::SetTags(updates) => {
                let mut tags = self.tags.lock();
                for (key, value) in updates {
                    match value {
                        Some(value) => {
                            tags.insert(key, value);
                        }
                        None => {
                            tags.remove(&key);
                        }
                    }
                }
            }
            CrashServerMessage::AbortMessageLocation(location) => {
                self.abort_message_location.lock().replace(location);
            }
            CrashServerMessage::Shutdown => {
                self.shutdown.store(true, Ordering::SeqCst);
            }
        }
    }

    fn on_client_disconnected(&self, _clients: usize) -> LoopAction {
        LoopAction::Exit
    }

    fn on_client_connected(&self, _clients: usize) -> LoopAction {
        self.has_connection.store(true, Ordering::SeqCst);
        LoopAction::Continue
    }
}

fn finish_minidump(path: &Path) -> io::Result<()> {
    let mut dump = fs::read(path)?;
    if cfg!(target_os = "linux") && environ_streams(&dump).is_empty() {
        return Err(io::Error::other(
            "the minidump has no readable environment stream",
        ));
    }
    scrub_environment(&mut dump, own_environment());
    let compressed_path = path.with_extension("zstd");
    fs::write(
        &compressed_path,
        zstd::stream::encode_all(dump.as_slice(), 0)?,
    )?;
    fs::rename(&compressed_path, path)
}

const MINIDUMP_SIGNATURE: &[u8] = b"MDMP";
const MINIDUMP_DIRECTORY_ENTRY_SIZE: usize = 12;
const LINUX_ENVIRON_STREAM: u32 = 0x4767_0007;

fn scrub_environment(dump: &mut [u8], environment: Vec<Vec<u8>>) {
    let mut entries = environment
        .into_iter()
        .filter(|entry| entry.contains(&b'='))
        .collect::<HashSet<_>>();
    for stream in environ_streams(dump) {
        entries.extend(
            dump[stream.clone()]
                .split(|byte| *byte == 0)
                .filter(|entry| !entry.is_empty())
                .map(<[u8]>::to_vec),
        );
        dump[stream].fill(0);
    }
    if entries.is_empty() {
        return;
    }
    let mut start = 0;
    while start < dump.len() {
        let end = dump[start..]
            .iter()
            .position(|byte| *byte == 0)
            .map_or(dump.len(), |offset| start + offset);
        if entries.contains(&dump[start..end]) {
            dump[start..end].fill(0);
        }
        start = end + 1;
    }
}

fn environ_streams(dump: &[u8]) -> Vec<Range<usize>> {
    let read_u32 = |offset: usize| {
        let bytes = dump.get(offset..offset.checked_add(size_of::<u32>())?)?;
        Some(u32::from_le_bytes(<[u8; 4]>::try_from(bytes).ok()?))
    };
    let mut streams = Vec::new();
    if dump.get(..MINIDUMP_SIGNATURE.len()) != Some(MINIDUMP_SIGNATURE) {
        return streams;
    }
    let (Some(stream_count), Some(directory)) = (read_u32(8), read_u32(12)) else {
        return streams;
    };
    for index in 0..stream_count as usize {
        let Some(entry) = index
            .checked_mul(MINIDUMP_DIRECTORY_ENTRY_SIZE)
            .and_then(|offset| offset.checked_add(directory as usize))
        else {
            break;
        };
        let (Some(stream_type), Some(size), Some(location)) =
            (read_u32(entry), read_u32(entry + 4), read_u32(entry + 8))
        else {
            break;
        };
        let start = location as usize;
        if stream_type == LINUX_ENVIRON_STREAM
            && let Some(end) = start.checked_add(size as usize)
            && end <= dump.len()
        {
            streams.push(start..end);
        }
    }
    streams
}

#[cfg(unix)]
fn own_environment() -> Vec<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt as _;

    env::vars_os()
        .map(|(name, value)| [name.as_bytes(), b"=", value.as_bytes()].concat())
        .collect()
}

#[cfg(not(unix))]
fn own_environment() -> Vec<Vec<u8>> {
    Vec::new()
}

fn write_log_tail(log_file: &Path, destination: &Path) -> io::Result<()> {
    let mut file = File::open(log_file)?;
    let start = file.metadata()?.len().saturating_sub(LOG_TAIL_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail)?;
    if start > 0 {
        let first_line_end = tail
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(tail.len(), |newline| newline + 1);
        tail.drain(..first_line_end);
    }
    fs::write(destination, tail)
}

/// Rust's string-slicing panics embed the user's string content in the message,
/// e.g. "byte index 4 is out of bounds of `a`". Strip that suffix so we
/// don't upload arbitrary user text in crash reports.
fn strip_user_string_from_panic(message: &str) -> String {
    const STRING_PANIC_PREFIXES: &[&str] = &[
        // Older rustc (pre-1.95):
        "byte index ",
        "begin <= end (",
        // Newer rustc (1.95+):
        // https://github.com/rust-lang/rust/pull/145024
        "start byte index ",
        "end byte index ",
        "begin > end (",
    ];

    if (message.ends_with('`') || message.ends_with("`[...]"))
        && STRING_PANIC_PREFIXES
            .iter()
            .any(|prefix| message.starts_with(prefix))
        && let Some(open) = message.find('`')
    {
        return format!("{} `<redacted>`", &message[..open]);
    }
    message.to_owned()
}

pub fn panic_hook(crash_client: Arc<Client>, message: &str, location: Option<&Location>) {
    let message = strip_user_string_from_panic(message);

    let span = location
        .map(|loc| format!("{}:{}", loc.file(), loc.line()))
        .unwrap_or_default();

    let current_thread = std::thread::current();
    let thread_name = current_thread.name().unwrap_or("<unnamed>");

    let location = location.map_or_else(|| "<unknown>".to_owned(), |location| location.to_string());
    log::error!("thread '{thread_name}' panicked at {location}:\n{message}...");

    send_crash_server_message(
        &crash_client,
        CrashServerMessage::Panic(CrashPanic { message, span }),
    );
    log::error!("triggering a crash to generate a minidump...");

    #[cfg(target_os = "windows")]
    {
        // https://learn.microsoft.com/en-us/windows/win32/debug/system-error-codes--0-499-
        CrashHandler.simulate_exception(Some(234)); // (MORE_DATA_AVAILABLE)
    }
    std::process::abort();
}

#[cfg(target_os = "macos")]
mod macos {
    use mach2::{
        kern_return::{KERN_SUCCESS, kern_return_t},
        mach_port::mach_port_deallocate,
        port::{MACH_PORT_NULL, mach_port_t},
    };

    type Suspend = unsafe extern "C" fn(mach_port_t, *mut mach_port_t) -> kern_return_t;
    type Resume = unsafe extern "C" fn(mach_port_t) -> kern_return_t;

    #[derive(Clone, Copy)]
    pub(super) enum ThreadApi {
        Legacy,
        Tokens { suspend: Suspend, resume: Resume },
    }

    impl ThreadApi {
        pub(super) fn load() -> Self {
            // Resolve both symbols before installing the crash handler. A crashing
            // thread may hold the loader lock, and tokens require a matching resume.
            unsafe {
                let suspend = libc::dlsym(libc::RTLD_DEFAULT, c"thread_suspend2".as_ptr());
                let resume = libc::dlsym(libc::RTLD_DEFAULT, c"thread_resume2".as_ptr());
                if suspend.is_null() || resume.is_null() {
                    return Self::Legacy;
                }
                // SAFETY: These are the libSystem signatures from mach2::thread_act.
                Self::Tokens {
                    suspend: std::mem::transmute::<*mut libc::c_void, Suspend>(suspend),
                    resume: std::mem::transmute::<*mut libc::c_void, Resume>(resume),
                }
            }
        }

        pub(super) unsafe fn suspend_other_threads(self) -> Option<SuspendedThreads> {
            let task = unsafe { mach2::traps::current_task() };
            let current = unsafe { mach2::mach_init::mach_thread_self() };
            if current == MACH_PORT_NULL {
                return None;
            }
            let mut threads = std::ptr::null_mut();
            let mut count = 0;
            if unsafe { mach2::task::task_threads(task, &raw mut threads, &raw mut count) }
                != KERN_SUCCESS
            {
                unsafe { mach_port_deallocate(task, current) };
                return None;
            }
            // Reuse the Mach allocation for resume handles. Allocating a Vec here
            // could deadlock if a suspended thread holds the allocator lock.
            for index in 0..count {
                // SAFETY: task_threads returned count writable ports owned by this task.
                let slot = unsafe { &mut *threads.add(index as usize) };
                let thread = *slot;
                *slot = MACH_PORT_NULL;
                if thread != current {
                    match self {
                        Self::Tokens { suspend, .. } => {
                            let mut token = MACH_PORT_NULL;
                            if unsafe { suspend(thread, &raw mut token) } == KERN_SUCCESS {
                                *slot = token;
                            }
                        }
                        Self::Legacy => {
                            #[expect(
                                deprecated,
                                reason = "Fallback for systems without token-based suspension"
                            )]
                            if unsafe { mach2::thread_act::thread_suspend(thread) } == KERN_SUCCESS
                            {
                                *slot = thread;
                                continue;
                            }
                        }
                    }
                }
                unsafe { mach_port_deallocate(task, thread) };
            }
            unsafe { mach_port_deallocate(task, current) };
            Some(SuspendedThreads {
                api: self,
                threads,
                count,
            })
        }
    }

    pub(super) struct SuspendedThreads {
        api: ThreadApi,
        threads: mach2::mach_types::thread_act_array_t,
        count: u32,
    }

    impl Drop for SuspendedThreads {
        fn drop(&mut self) {
            let task = unsafe { mach2::traps::current_task() };
            for index in 0..self.count {
                // SAFETY: The guard owns the original Mach array until the loop ends.
                // Each non-null slot holds a successful suspension for this API.
                let handle = unsafe { *self.threads.add(index as usize) };
                if handle == MACH_PORT_NULL {
                    continue;
                }
                match self.api {
                    ThreadApi::Tokens { resume, .. } => unsafe {
                        resume(handle);
                    },
                    ThreadApi::Legacy => unsafe {
                        #[expect(
                            deprecated,
                            reason = "Paired with the legacy thread_suspend fallback"
                        )]
                        mach2::thread_act::thread_resume(handle);
                        mach_port_deallocate(task, handle);
                    },
                }
            }
            // SAFETY: Return the unmodified allocation address and byte size exactly once.
            unsafe {
                mach2::vm::mach_vm_deallocate(
                    task,
                    self.threads as u64,
                    u64::from(self.count) * size_of::<mach_port_t>() as u64,
                );
            }
        }
    }

    #[test]
    fn cleanup_uses_only_successful_tokens_even_when_resume_fails() {
        use mach2::kern_return::KERN_FAILURE;
        use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

        static ATTEMPTS: AtomicU32 = AtomicU32::new(0);
        static RESUMES: AtomicU32 = AtomicU32::new(0);
        static RESUMED_TOKEN: AtomicU32 = AtomicU32::new(0);

        unsafe extern "C" fn suspend(_: mach_port_t, token: *mut mach_port_t) -> kern_return_t {
            let index = ATTEMPTS.fetch_add(1, Relaxed);
            // SAFETY: The caller supplies a writable output slot, even for failed calls.
            unsafe { token.write(100 + index) };
            if index == 0 {
                KERN_SUCCESS
            } else {
                KERN_FAILURE
            }
        }

        unsafe extern "C" fn resume(token: mach_port_t) -> kern_return_t {
            RESUMES.fetch_add(1, Relaxed);
            RESUMED_TOKEN.store(token, Relaxed);
            KERN_FAILURE
        }

        // Two waiting peers guarantee a successful and a failed suspension.
        // Only enumeration is native. The mocks never stop the test runner.
        let barrier = std::sync::Barrier::new(3);
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| barrier.wait());
            }
            let api = ThreadApi::Tokens { suspend, resume };
            // SAFETY: The function pointers above match the token API.
            drop(unsafe { api.suspend_other_threads() });
            barrier.wait();
        });
        assert!(ATTEMPTS.load(Relaxed) >= 2);
        assert_eq!(RESUMES.load(Relaxed), 1);
        assert_eq!(RESUMED_TOKEN.load(Relaxed), 100);
    }
}
#[cfg(not(target_os = "windows"))]
fn spawn_crash_handler(exe: &Path, socket_name: &Path) -> async_process::Child {
    async_process::Command::new(exe)
        .arg("--crash-handler")
        .arg(&socket_name)
        .spawn()
        .expect("unable to spawn server process")
}

#[cfg(target_os = "windows")]
fn spawn_crash_handler(exe: &Path, socket_name: &Path) {
    use std::ffi::OsStr;
    use std::iter::once;
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::System::Threading::{
        CreateProcessW, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION, STARTF_FORCEOFFFEEDBACK,
        STARTUPINFOW,
    };
    use windows::core::PWSTR;

    let mut command_line: Vec<u16> = OsStr::new(&format!(
        "\"{}\" --crash-handler \"{}\"",
        exe.display(),
        socket_name.display()
    ))
    .encode_wide()
    .chain(once(0))
    .collect();

    let mut startup_info = STARTUPINFOW::default();
    startup_info.cb = std::mem::size_of::<STARTUPINFOW>() as u32;

    // By default, Windows enables a "busy" cursor when a GUI application is launched.
    // This cursor is disabled once the application starts processing window messages.
    // Since the crash handler process doesn't process messages, this "busy" cursor stays enabled for a long time.
    // Disable the cursor feedback to prevent this from happening.
    startup_info.dwFlags = STARTF_FORCEOFFFEEDBACK;

    let mut process_info = PROCESS_INFORMATION::default();

    unsafe {
        CreateProcessW(
            None,
            Some(PWSTR(command_line.as_mut_ptr())),
            None,
            None,
            false,
            PROCESS_CREATION_FLAGS(0),
            None,
            None,
            &startup_info,
            &mut process_info,
        )
        .expect("unable to spawn server process");

        windows::Win32::Foundation::CloseHandle(process_info.hProcess).ok();
        windows::Win32::Foundation::CloseHandle(process_info.hThread).ok();
    }
}

pub fn crash_server(socket: &Path, logs_dir: PathBuf, log_file: Option<PathBuf>) {
    let Ok(mut server) = Server::with_name(SocketName::Path(socket)) else {
        log::info!("Couldn't create socket, there may already be a running crash server");
        return;
    };

    let shutdown = Arc::new(AtomicBool::new(false));
    let has_connection = Arc::new(AtomicBool::new(false));

    thread::Builder::new()
        .name("CrashServerTimeout".to_owned())
        .spawn({
            let shutdown = shutdown.clone();
            let has_connection = has_connection.clone();
            move || {
                std::thread::sleep(CRASH_HANDLER_CONNECT_TIMEOUT);
                if !has_connection.load(Ordering::SeqCst) {
                    shutdown.store(true, Ordering::SeqCst);
                }
            }
        })
        .unwrap();

    server
        .run(
            Box::new(CrashServer {
                initialization_params: Mutex::default(),
                panic_info: Mutex::default(),
                tags: Mutex::default(),
                abort_message_location: Mutex::default(),
                shutdown: shutdown.clone(),
                has_connection,
                active_gpu: Mutex::default(),
                logs_dir,
                log_file,
            }),
            &shutdown,
            Some(CRASH_HANDLER_PING_TIMEOUT),
        )
        .expect("failed to run server");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Clearing a tag has to remove it rather than record an empty value,
    /// because that is how an application withdraws identifying state from
    /// crashes it has not produced yet.
    #[test]
    fn setting_tags_updates_and_removes_values() {
        let server = test_crash_server();

        server.receive(CrashServerMessage::SetTags(vec![
            (SENTRY_USER_ID.to_string(), Some("metrics-1".to_string())),
            (
                "sentry[user][is_staff]".to_string(),
                Some("true".to_string()),
            ),
            (
                "sentry[tags][custom]".to_string(),
                Some("first".to_string()),
            ),
            (
                "sentry[tags][custom]".to_string(),
                Some("second".to_string()),
            ),
        ]));
        assert_eq!(
            server.tags.lock().clone(),
            BTreeMap::from([
                (SENTRY_USER_ID.to_string(), "metrics-1".to_string()),
                ("sentry[user][is_staff]".to_string(), "true".to_string()),
                ("sentry[tags][custom]".to_string(), "second".to_string()),
            ])
        );

        server.receive(CrashServerMessage::SetTags(vec![
            (SENTRY_USER_ID.to_string(), None),
            ("sentry[user][is_staff]".to_string(), None),
        ]));
        assert_eq!(
            server.tags.lock().clone(),
            BTreeMap::from([("sentry[tags][custom]".to_string(), "second".to_string())])
        );
    }

    /// A crash is reported by the build that starts next, so an upgrade always
    /// reads crash data written by the previous build. Tags were introduced
    /// after `user_info`, and dropping a stale identity is acceptable, but
    /// failing to parse would discard the whole crash.
    #[test]
    fn crash_info_written_before_tags_existed_still_parses() {
        let crash_info: CrashInfo = serde_json::from_str(
            r#"{
                "init": {
                    "session_id": "session-1",
                    "zed_version": "1.2.3",
                    "binary": "zed",
                    "release_channel": "stable",
                    "commit_sha": "abc123"
                },
                "panic": null,
                "minidump_error": null,
                "gpus": [],
                "active_gpu": null,
                "user_info": { "metrics_id": "metrics-1", "is_staff": true }
            }"#,
        )
        .expect("crash data from an older build must still parse");

        assert_eq!(crash_info.init.session_id, "session-1");
        assert!(crash_info.tags.is_empty());
        assert!(!crash_info.environment_scrubbed);
    }

    #[test]
    fn abort_message_read_len_requires_page_rounded_total() {
        assert_eq!(abort_message_read_len(0), None);
        // A message length rather than a mapping total means the glibc layout
        // has changed out from under us.
        assert_eq!(abort_message_read_len(23), None);
        assert_eq!(abort_message_read_len(4097), None);
        // The read must stay within the mapping: one page minus the header.
        assert_eq!(abort_message_read_len(4096), Some(4092));
        // Larger totals (long messages, larger page sizes) are clamped.
        assert_eq!(abort_message_read_len(8192), Some(4092));
        assert_eq!(abort_message_read_len(65536), Some(4092));
    }

    #[test]
    fn parse_abort_message_truncates_at_nul() {
        let mut buffer = b"free(): invalid pointer\n\0".to_vec();
        buffer.resize(4092, 0);
        assert_eq!(
            parse_abort_message(&buffer),
            Some("free(): invalid pointer".to_string())
        );
    }

    #[test]
    fn parse_abort_message_handles_missing_nul() {
        assert_eq!(
            parse_abort_message(b"double free or corruption (out)"),
            Some("double free or corruption (out)".to_string())
        );
    }

    #[test]
    fn parse_abort_message_rejects_empty() {
        assert_eq!(parse_abort_message(&[]), None);
        assert_eq!(parse_abort_message(&[0; 16]), None);
        assert_eq!(parse_abort_message(b"\n \0garbage after nul"), None);
    }

    /// End-to-end check of `read_abort_message` against a synthetic
    /// `abort_msg_s` in this very process (`process_vm_readv` may always read
    /// one's own memory). The message page is followed by a `PROT_NONE` guard
    /// page so the test fails if the read ever extends past the mapping glibc
    /// would have allocated.
    #[cfg(target_os = "linux")]
    #[test]
    fn read_abort_message_reads_glibc_layout_from_a_live_process() {
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        unsafe {
            let mapping = libc::mmap(
                std::ptr::null_mut(),
                2 * page_size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_ANON | libc::MAP_PRIVATE,
                -1,
                0,
            );
            assert_ne!(mapping, libc::MAP_FAILED);
            assert_eq!(
                libc::mprotect(
                    mapping.cast::<u8>().add(page_size).cast(),
                    page_size,
                    libc::PROT_NONE
                ),
                0
            );

            mapping.cast::<u32>().write(page_size as u32);
            let message = b"free(): invalid pointer\n\0";
            std::ptr::copy_nonoverlapping(
                message.as_ptr(),
                mapping.cast::<u8>().add(size_of::<u32>()),
                message.len(),
            );

            // Stands in for the `__abort_msg` global: a pointer variable whose
            // address we hand to the reader.
            let abort_msg: *mut libc::c_void = mapping;
            let location = AbortMessageLocation {
                pid: process::id(),
                address: (&raw const abort_msg) as u64,
            };
            assert_eq!(
                read_abort_message(location),
                Some("free(): invalid pointer".to_string())
            );

            libc::munmap(mapping, 2 * page_size);
        }
    }

    impl CrashServer {
        fn receive(&self, message: CrashServerMessage) {
            use minidumper::ServerHandler as _;

            let message =
                serde_json::to_vec(&message).expect("failed to serialize a crash server message");
            self.on_message(0, message);
        }
    }

    fn test_crash_server() -> CrashServer {
        CrashServer {
            initialization_params: Mutex::default(),
            panic_info: Mutex::default(),
            active_gpu: Mutex::default(),
            tags: Mutex::default(),
            abort_message_location: Mutex::default(),
            shutdown: Arc::default(),
            has_connection: Arc::default(),
            logs_dir: PathBuf::new(),
            log_file: None,
        }
    }

    fn synthetic_minidump(environ: &[u8], stack: &[u8]) -> Vec<u8> {
        let header_size = 32;
        let directory = header_size;
        let stack_location = directory + 2 * MINIDUMP_DIRECTORY_ENTRY_SIZE;
        let environ_location = stack_location + stack.len();
        let mut dump = Vec::new();
        for value in [
            u32::from_le_bytes(*b"MDMP"),
            0xa793,
            2,
            directory as u32,
            0,
            0,
            0,
            0,
        ] {
            dump.extend_from_slice(&value.to_le_bytes());
        }
        for (stream_type, size, location) in [
            (3, stack.len(), stack_location),
            (LINUX_ENVIRON_STREAM, environ.len(), environ_location),
        ] {
            for value in [stream_type, size as u32, location as u32] {
                dump.extend_from_slice(&value.to_le_bytes());
            }
        }
        dump.extend_from_slice(stack);
        dump.extend_from_slice(environ);
        dump
    }

    #[test]
    fn scrub_environment_clears_the_environ_stream_and_its_copies() {
        let environ = b"API_KEY=secret\0SHORT=1\0BARE_TOKEN\0";
        let stack = b"\0/usr/bin/zed\0API_KEY=secret\0SHORT=1\0HOME=/home/u\0BARE_TOKEN\0notAPI_KEY=secret\0";
        let mut dump = synthetic_minidump(environ, stack);
        let original = dump.clone();

        scrub_environment(
            &mut dump,
            vec![b"HOME=/home/u".to_vec(), b"NOEQUALS".to_vec()],
        );

        let header_end = 32 + 2 * MINIDUMP_DIRECTORY_ENTRY_SIZE;
        assert_eq!(dump[..header_end], original[..header_end]);
        let stack_end = header_end + stack.len();
        let cleared = "API_KEY=secret\0SHORT=1\0HOME=/home/u\0BARE_TOKEN\0".len();
        assert_eq!(
            dump[header_end..stack_end],
            [
                b"\0/usr/bin/zed\0".as_slice(),
                &vec![0; cleared],
                b"notAPI_KEY=secret\0",
            ]
            .concat()
        );
        assert!(dump[stack_end..].iter().all(|byte| *byte == 0));
    }

    #[test]
    fn scrub_environment_ignores_malformed_dumps() {
        let stack = b"\0API_KEY=secret\0";
        let valid = synthetic_minidump(b"API_KEY=secret\0", stack);
        let mut out_of_range = valid.clone();
        out_of_range[32 + MINIDUMP_DIRECTORY_ENTRY_SIZE + 8..][..4]
            .copy_from_slice(&u32::MAX.to_le_bytes());
        let mut huge_count = valid.clone();
        huge_count[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut wrong_signature = valid;
        wrong_signature[..4].copy_from_slice(b"XXXX");

        for dump in [Vec::new(), b"MDMP".to_vec(), out_of_range, wrong_signature] {
            let mut scrubbed = dump.clone();
            scrub_environment(&mut scrubbed, Vec::new());
            assert_eq!(scrubbed, dump);
        }

        scrub_environment(&mut huge_count, Vec::new());
        assert!(!huge_count.windows(6).any(|window| window == b"secret"));
        assert_eq!(&huge_count[8..12], &u32::MAX.to_le_bytes());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn scrub_environment_clears_the_environment_from_a_real_minidump() {
        let secret = format!("zed-scrub-test-{}", process::id());
        let mut child = async_process::Command::new("sleep")
            .arg("30")
            .env("ZED_SCRUB_TEST_TOKEN", &secret)
            .kill_on_drop(true)
            .spawn()
            .expect("sleep must start");
        let pid = child.id() as libc::pid_t;
        let mut dump = io::Cursor::new(Vec::new());
        let written =
            minidump_writer::minidump_writer::MinidumpWriterConfig::new(pid, pid).write(&mut dump);
        child.kill().expect("sleep must stop");
        written.expect("the minidump must be written");
        let mut dump = dump.into_inner();
        let count = |dump: &[u8]| {
            dump.windows(secret.len())
                .filter(|window| *window == secret.as_bytes())
                .count()
        };
        assert!(
            count(&dump) >= 2,
            "the environ stream and the stack must both hold the value"
        );

        scrub_environment(&mut dump, Vec::new());
        assert_eq!(count(&dump), 0);
    }

    #[test]
    fn minidumps_are_scrubbed_before_they_are_kept() {
        use minidumper::ServerHandler as _;

        let dir = log_tail_test_dir("scrubbed-minidump");
        let mut server = test_crash_server();
        server.logs_dir = dir.clone();
        server.receive(CrashServerMessage::Init(InitCrashHandler {
            session_id: String::from("session"),
            zed_version: String::from("1.2.3"),
            binary: String::from("zed"),
            release_channel: String::from("stable"),
            commit_sha: String::from("abc123"),
        }));

        let path = dir.join("session.dmp");
        let dump = synthetic_minidump(b"API_KEY=secret\0", b"\0API_KEY=secret\0");
        fs::write(&path, &dump).expect("the minidump must be writable");
        let file = File::open(&path).expect("the minidump must be readable");
        server.on_minidump_created(Ok(MinidumpBinary {
            file,
            path: path.clone(),
            contents: None,
        }));
        let kept = zstd::stream::decode_all(
            fs::read(&path)
                .expect("the minidump must be kept")
                .as_slice(),
        )
        .expect("the minidump must be compressed");
        assert_eq!(kept.len(), dump.len());
        assert!(!kept.windows(6).any(|window| window == b"secret"));
        assert!(!dir.join("session.zstd").exists());
        let crash_info: CrashInfo = serde_json::from_slice(
            &fs::read(dir.join("session.json")).expect("the crash data must be written"),
        )
        .expect("the crash data must parse");
        assert!(crash_info.environment_scrubbed);
        assert_eq!(crash_info.minidump_error, None);

        fs::write(&path, &dump).expect("the minidump must be writable");
        fs::create_dir_all(dir.join("session.zstd")).expect("the directory must be creatable");
        let file = File::open(&path).expect("the minidump must be readable");
        server.on_minidump_created(Ok(MinidumpBinary {
            file,
            path: path.clone(),
            contents: None,
        }));
        assert!(!path.exists(), "an unscrubbed minidump must not be kept");
        let crash_info: CrashInfo = serde_json::from_slice(
            &fs::read(dir.join("session.json")).expect("the crash data must be written"),
        )
        .expect("the crash data must parse");
        assert!(!crash_info.environment_scrubbed);
        assert!(
            crash_info
                .minidump_error
                .is_some_and(|error| error.starts_with(SCRUB_FAILURE))
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_linux_minidump_without_an_environment_stream_fails_to_scrub() {
        let dir = log_tail_test_dir("missing-environ");
        let stack = b"\0API_KEY=secret\0";
        let mut wrong_signature = synthetic_minidump(b"API_KEY=secret\0", stack);
        wrong_signature[..4].copy_from_slice(b"XXXX");
        let mut out_of_range = synthetic_minidump(b"API_KEY=secret\0", stack);
        out_of_range[32 + MINIDUMP_DIRECTORY_ENTRY_SIZE + 8..][..4]
            .copy_from_slice(&u32::MAX.to_le_bytes());
        for dump in [b"MDMP".to_vec(), wrong_signature, out_of_range] {
            let path = dir.join("session.dmp");
            fs::write(&path, &dump).expect("the minidump must be writable");
            assert!(finish_minidump(&path).is_err());
            assert_eq!(fs::read(&path).expect("the minidump must remain"), dump);
        }
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_minidump_that_cannot_be_scrubbed_or_removed_gets_no_crash_report() {
        use minidumper::ServerHandler as _;

        let dir = log_tail_test_dir("unremovable-minidump");
        let mut server = test_crash_server();
        server.logs_dir = dir.clone();
        server.receive(CrashServerMessage::Init(test_init()));

        let readable = dir.join("readable.dmp");
        fs::write(&readable, b"MDMP").expect("the file must be writable");
        let directory = dir.join("session.dmp");
        fs::create_dir_all(&directory).expect("the directory must be creatable");
        let action = server.on_minidump_created(Ok(MinidumpBinary {
            file: File::open(&readable).expect("the file must be readable"),
            path: directory.clone(),
            contents: None,
        }));

        assert!(action == LoopAction::Exit);
        assert!(directory.exists());
        assert!(!dir.join("session.json").exists());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn early_dump_request_does_not_panic_or_create_an_unassociated_file() -> io::Result<()> {
        use minidumper::ServerHandler as _;

        let mut server = test_crash_server();
        let dir = log_tail_test_dir("early-dump");
        server.logs_dir = dir.clone();
        assert!(server.create_minidump_file().is_err());
        assert!(fs::read_dir(&dir)?.next().is_none());

        server.receive(CrashServerMessage::Init(test_init()));
        let (file, path) = server.create_minidump_file()?;
        assert_eq!(path, dir.join("session.dmp"));
        drop(file);
        fs::remove_file(path)?;
        fs::remove_dir(dir)
    }

    fn test_init() -> InitCrashHandler {
        InitCrashHandler {
            session_id: String::from("session"),
            zed_version: String::from("1.2.3"),
            binary: String::from("zed"),
            release_channel: String::from("stable"),
            commit_sha: String::from("abc123"),
        }
    }

    fn log_tail_test_dir(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("zed-crashes-{name}-{}", process::id()));
        fs::create_dir_all(&dir).expect("the test directory must be creatable");
        dir
    }

    #[test]
    fn write_log_tail_copies_a_short_log_whole() {
        let dir = log_tail_test_dir("short-log");
        let log_file = dir.join("Zed.log");
        let destination = dir.join("session.log");
        fs::write(&log_file, "first\nsecond\n").expect("the log must be writable");

        write_log_tail(&log_file, &destination).expect("the tail must be written");

        assert_eq!(
            fs::read_to_string(&destination).expect("the tail must be readable"),
            "first\nsecond\n"
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn write_log_tail_keeps_only_whole_lines_from_the_end() {
        let dir = log_tail_test_dir("long-log");
        let log_file = dir.join("Zed.log");
        let destination = dir.join("session.log");
        let line = "x".repeat(99) + "\n";
        let line_count = (LOG_TAIL_BYTES / line.len() as u64) as usize + 10;
        let mut log = "a partial line that must not survive".to_string();
        for index in 0..line_count {
            log.push_str(&format!("{index:08}{}", &line[8..]));
        }
        fs::write(&log_file, &log).expect("the log must be writable");

        write_log_tail(&log_file, &destination).expect("the tail must be written");

        let tail = fs::read_to_string(&destination).expect("the tail must be readable");
        assert!(tail.len() as u64 <= LOG_TAIL_BYTES);
        assert!(log.ends_with(&tail));
        assert!(
            log[..log.len() - tail.len()].ends_with('\n'),
            "the tail must start at a line boundary"
        );
        assert!(tail.ends_with(&format!("{:08}{}", line_count - 1, &line[8..])));
        fs::remove_dir_all(&dir).ok();
    }
}
