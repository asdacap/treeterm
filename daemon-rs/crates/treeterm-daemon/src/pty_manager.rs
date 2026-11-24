use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, CString};
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::io::unix::AsyncFd;
use tokio::signal::unix::{signal, Signal, SignalKind};
use tokio::sync::{broadcast, mpsc, Mutex, RwLock};
use treeterm_proto::treeterm::*;

use crate::terminal_state::{TerminalState, MAX_SEQUENCE};

const RAW_BUFFER_CAP: usize = 500 * 1024;
const RAW_BUFFER_CHUNK_CAP: usize = 1024;
/// Per-subscriber data channel capacity (~10MB at 4KB/read).
const PTY_SUBSCRIBER_CAP: usize = 2560;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BufferEvent {
    Data(Vec<u8>),
    Resize { cols: u16, rows: u16 },
}

pub struct PtySession {
    pub id: String,
    /// Shared AsyncFd for the master fd. The read loop and write() both call
    /// `.readable()` / `.writable()` on the same registration — tokio permits
    /// concurrent readable/writable awaits on a single AsyncFd, but registering
    /// the fd twice via `AsyncFd::new` would fail with EEXIST.
    async_fd: Option<Arc<AsyncFd<FdWrapper>>>,
    /// The PTY master. `kill` and `shutdown` close it, which hangs the shell up (an
    /// interactive shell ignores SIGTERM). A session dropped without them closes it then, as
    /// the daemon's exit would: an in-process daemon (the app's testkit) is dropped that way
    /// when its runtime ends before its shutdown ran, and a master left open there kept the
    /// shell alive.
    /// Declared after `async_fd`: a dropped session releases its registration first.
    master: Option<OwnedFd>,
    pub child_pid: libc::pid_t,
    pub cwd: String,
    pub cols: u16,
    pub rows: u16,
    /// What the output that fell out of `raw_buffer` left.
    pub state: TerminalState,
    pub raw_buffer: VecDeque<BufferEvent>,
    pub raw_buffer_data_bytes: usize,
    pub created_at: i64,
    pub last_activity: i64,
    pub exit_code: Option<i32>,
    pub data_subscribers: Vec<mpsc::Sender<Vec<u8>>>,
    pub exit_tx: broadcast::Sender<(i32, Option<i32>)>,
    pub resize_tx: broadcast::Sender<(i32, i32)>,
    /// Handle to the background read_pty_loop task. Must be aborted before
    /// closing `master` to prevent stale AsyncFd from corrupting tokio's I/O driver
    /// when the fd number is reused by a new PTY session.
    pub reader_handle: Option<tokio::task::JoinHandle<()>>,
    /// Client-supplied idempotency key (see `create_pty`). Kept on the session so
    /// `kill` can clean the handle→session map.
    pub handle: Option<String>,
    /// The attachment that focused most recently; only it may write (see `write_from`).
    /// None until some attachment focuses, or after the owner detaches — then any may write.
    pub input_owner: Option<u64>,
}

impl PtySession {
    /// What an attaching client is sent: the state the older output left, then the recent
    /// output as it was.
    fn initial_events(&mut self) -> Vec<BufferEvent> {
        let mut events = self.state.replay();
        events.extend(self.raw_buffer.iter().cloned());
        events
    }

    /// Keep `output`, folding the oldest of what is kept into the terminal state.
    fn retain_output(&mut self, output: &[u8]) {
        // In ≤1KB chunks for fine-grained eviction
        for sub in output.chunks(RAW_BUFFER_CHUNK_CAP) {
            self.raw_buffer.push_back(BufferEvent::Data(sub.to_vec()));
        }
        self.raw_buffer_data_bytes += output.len();
        while self.raw_buffer_data_bytes > RAW_BUFFER_CAP {
            match self.raw_buffer.pop_front() {
                Some(BufferEvent::Data(data)) => {
                    self.raw_buffer_data_bytes -= data.len();
                    self.fold(&data);
                }
                Some(BufferEvent::Resize { cols, rows }) => self.state.set_size(rows, cols),
                None => break,
            }
        }
    }

    /// Fold the oldest kept output. A sequence it ends within goes back to the front, where
    /// the rest of it is: what a client is sent begins between sequences.
    fn fold(&mut self, data: &[u8]) {
        let mut rest = self.state.fold(data);
        if rest.is_empty() {
            return;
        }
        match self.raw_buffer.front_mut() {
            Some(BufferEvent::Data(next)) if rest.len() <= MAX_SEQUENCE => {
                self.raw_buffer_data_bytes += rest.len();
                rest.append(next);
                *next = rest;
            }
            Some(BufferEvent::Data(_) | BufferEvent::Resize { .. }) | None => self.state.fold_all(&rest),
        }
    }
}

/// A PTY as one daemon hands it to the next.
pub struct HandedPty {
    pub id: String,
    /// `None` once killed.
    pub master: Option<RawFd>,
    pub child_pid: libc::pid_t,
    pub cwd: String,
    pub cols: u16,
    pub rows: u16,
    /// [`TerminalState::replay`].
    pub state: Vec<BufferEvent>,
    pub recent: Vec<BufferEvent>,
    pub created_at: i64,
    pub last_activity: i64,
    pub exit_code: Option<i32>,
    pub handle: Option<String>,
}

#[derive(Clone)]
pub struct PtyManager {
    sessions: Arc<RwLock<HashMap<String, Arc<Mutex<PtySession>>>>>,
    counter: Arc<AtomicUsize>,
    /// handle → live session id. A client that lost its local state (e.g. its
    /// store was rebuilt after a reconnect before the session id reached disk)
    /// re-issues CreatePty with the same handle and gets the running session back
    /// instead of spawning a duplicate that orphans the original.
    handles: Arc<RwLock<HashMap<String, String>>>,
    /// Source of attachment ids — one per PtyStream, for `input_owner`.
    attachments: Arc<AtomicU64>,
}

fn get_login_shell() -> String {
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if !pw.is_null() {
            if let Ok(s) = CStr::from_ptr((*pw).pw_shell).to_str() {
                if !s.is_empty() {
                    return s.to_string();
                }
            }
        }
    }
    std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string())
}

/// `execve` does not search `PATH` (as `execvp` did): resolve a bare shell name here.
fn resolve_on_path(program: &str) -> String {
    if program.contains('/') {
        return program.to_owned();
    }
    std::env::var_os("PATH")
        .and_then(|path| {
            std::env::split_paths(&path)
                .map(|dir| dir.join(program))
                .find(|candidate| candidate.is_file())
        })
        .map_or_else(|| program.to_owned(), |found| found.to_string_lossy().into_owned())
}

/// The child's environment as `KEY=VALUE` C strings: the daemon's own, with `overrides` and
/// then `TERM=xterm-256color` on top. Entries that cannot be C strings (an interior NUL) are
/// dropped. Built before `forkpty`: between fork and exec the child of a multi-threaded
/// process may only make async-signal-safe calls, and `std::env::set_var` takes a lock and
/// allocates (a deadlocked child then holds every inherited descriptor, e.g. the pipes of
/// git commands running at the same time, which never see EOF).
fn child_environment(
    base: impl Iterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
    overrides: &HashMap<String, String>,
) -> Vec<CString> {
    use std::os::unix::ffi::OsStrExt;
    let mut merged: Vec<(Vec<u8>, Vec<u8>)> = base
        .map(|(k, v)| (k.as_bytes().to_vec(), v.as_bytes().to_vec()))
        .collect();
    let mut set = |key: &[u8], value: &[u8]| match merged.iter_mut().find(|(k, _)| k == key) {
        Some(entry) => entry.1 = value.to_vec(),
        None => merged.push((key.to_vec(), value.to_vec())),
    };
    for (k, v) in overrides {
        set(k.as_bytes(), v.as_bytes());
    }
    set(b"TERM", b"xterm-256color");
    merged
        .into_iter()
        .filter_map(|(mut entry, value)| {
            entry.push(b'=');
            entry.extend_from_slice(&value);
            CString::new(entry).ok()
        })
        .collect()
}

impl PtyManager {
    pub fn new() -> Self {
        Self {
            sessions: Arc::new(RwLock::new(HashMap::new())),
            counter: Arc::new(AtomicUsize::new(0)),
            attachments: Arc::new(AtomicU64::new(0)),
            handles: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub async fn create_pty(
        &self,
        cwd: String,
        env: HashMap<String, String>,
        cols: u16,
        rows: u16,
        startup_command: Option<String>,
        handle: Option<String>,
    ) -> Result<String, String> {
        // Idempotency: a repeated create for a known handle returns the live session
        // instead of spawning a duplicate. A handle mapped to an exited session falls
        // through to a fresh create (which re-claims the handle below).
        let handle = handle.filter(|h| !h.is_empty());
        if let Some(h) = &handle {
            let mapped = self.handles.read().await.get(h).cloned();
            if let Some(existing_id) = mapped {
                let existing = self.sessions.read().await.get(&existing_id).cloned();
                if let Some(session) = existing {
                    if session.lock().await.exit_code.is_none() {
                        tracing::info!(session_id = %existing_id, handle = %h, "pty session reused for handle");
                        return Ok(existing_id);
                    }
                }
            }
        }

        // A shell in another directory than asked for would run commands in the wrong place.
        match tokio::fs::metadata(&cwd).await {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(format!("Working directory {cwd:?} is not a directory")),
            Err(error) => return Err(format!("Working directory {cwd:?} cannot be used: {error}")),
        }
        // Before the fork: an exit right after it must not be missed.
        let sigchld = signal(SignalKind::child()).map_err(|e| format!("cannot watch child processes: {e}"))?;

        // Timestamped so ids stay unique across daemon restarts — a bare counter
        // restarts at 1 and lets stale persisted references collide with new sessions.
        let id = format!(
            "pty-{}-{}",
            chrono_now_millis(),
            self.counter.fetch_add(1, Ordering::Relaxed) + 1
        );

        // Everything the child needs, prepared before the fork (see `child_environment`).
        let envp_owned = child_environment(std::env::vars_os(), &env);
        let c_cwd = CString::new(cwd.as_str()).map_err(|_| format!("invalid working directory: {cwd:?}"))?;
        let c_shell = CString::new(resolve_on_path(&get_login_shell())).map_err(|_| "invalid login shell path".to_owned())?;
        let c_arg = CString::new("-l").map_err(|_| "invalid shell argument".to_owned())?;

        let (master, child_pid) = unsafe {
            // Raw pointers stay inside this block (the future must stay `Send`).
            let mut envp: Vec<*const libc::c_char> = envp_owned.iter().map(|e| e.as_ptr()).collect();
            envp.push(std::ptr::null());
            let argv = [c_shell.as_ptr(), c_arg.as_ptr(), std::ptr::null()];
            // Every descriptor above stderr is closed in the child before exec (computed
            // here: the child may only make async-signal-safe calls). Without this each shell
            // inherits the masters of every PTY created before it, so no shell ever sees its
            // terminal close when the daemon exits, and orphaned shells keep PTYs allocated
            // until the system runs out.
            let open_max = libc::sysconf(libc::_SC_OPEN_MAX);
            let max_fd: libc::c_int = if open_max <= 0 || open_max > 65_536 { 65_536 } else { open_max as libc::c_int };
            let mut master: libc::c_int = 0;
            let mut ws = libc::winsize {
                ws_row: rows,
                ws_col: cols,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            let pid = libc::forkpty(
                &mut master,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut ws,
            );
            if pid < 0 {
                return Err(format!("forkpty failed: {}", std::io::Error::last_os_error()));
            }
            if pid == 0 {
                // Child: async-signal-safe calls only.
                if libc::chdir(c_cwd.as_ptr()) != 0 {
                    libc::_exit(1);
                }
                for fd in 3..max_fd {
                    libc::close(fd);
                }
                libc::execve(c_shell.as_ptr(), argv.as_ptr(), envp.as_ptr());
                libc::_exit(1);
            }
            (OwnedFd::from_raw_fd(master), pid)
        };
        // Subscribed before the reader starts, to see the shell's first output.
        let has_startup = startup_command.as_deref().is_some_and(|s| !s.trim().is_empty());
        let (data_subscribers, startup_rx) = if has_startup {
            let (tx, rx) = mpsc::channel(256);
            (vec![tx], Some(rx))
        } else {
            (vec![], None)
        };

        let now = chrono_now_millis();
        let session = PtySession {
            id: id.clone(),
            async_fd: None,
            master: Some(master),
            child_pid,
            cwd,
            cols,
            rows,
            state: TerminalState::new(rows, cols),
            raw_buffer: VecDeque::new(),
            raw_buffer_data_bytes: 0,
            created_at: now,
            last_activity: now,
            exit_code: None,
            data_subscribers,
            exit_tx: broadcast::channel(4).0,
            resize_tx: broadcast::channel(16).0,
            reader_handle: None,
            handle,
            input_owner: None,
        };
        self.install(session, sigchld).await?;

        // Execute startup command once the shell is ready to accept input.
        // Uses PtyManager::write() instead of raw libc::write() to avoid writing
        // to a closed/reused fd if the PTY was killed during the wait.
        if let Some((cmd, mut rx)) = startup_command
            .filter(|s| !s.trim().is_empty())
            .zip(startup_rx)
        {
            let startup_mgr = self.clone();
            let startup_id = id.clone();
            tokio::spawn(async move {
                wait_for_shell_ready(&mut rx).await;
                let data = format!("exec {}\n", cmd.trim());
                let _ = startup_mgr.write(&startup_id, data.as_bytes()).await;
            });
        }

        tracing::info!(session_id = %id, "pty session created");
        Ok(id)
    }

    /// Take `session` in: read its PTY, and wait for its process to exit.
    async fn install(&self, session: PtySession, sigchld: Signal) -> Result<(), String> {
        let (id, handle, child_pid, running) =
            (session.id.clone(), session.handle.clone(), session.child_pid, session.exit_code.is_none());
        let session = Arc::new(Mutex::new(session));
        start_reader(&session).await?;
        self.sessions.write().await.insert(id.clone(), Arc::clone(&session));
        if let Some(h) = handle {
            self.handles.write().await.insert(h, id.clone());
        }
        if running {
            tokio::spawn(async move {
                let (exit_code, signal) = wait_for_exit(child_pid, sigchld).await;
                tracing::info!(session_id = %id, exit_code, ?signal, "pty child exited");
                let mut session = session.lock().await;
                session.exit_code = Some(exit_code);
                let _ = session.exit_tx.send((exit_code, signal));
            });
        }
        Ok(())
    }

    // ---- handing over to the next daemon ----

    /// Stop reading every PTY, so that what it outputs from now on waits for the next daemon,
    /// and say what that needs to go on. The masters stay this process's.
    pub async fn hand_over(&self) -> Vec<HandedPty> {
        let sessions: Vec<_> = self.sessions.read().await.values().cloned().collect();
        let mut handed = Vec::with_capacity(sessions.len());
        for session in sessions {
            let mut session = session.lock().await;
            stop_reader(&mut session).await;
            handed.push(HandedPty {
                id: session.id.clone(),
                master: session.master.as_ref().map(AsRawFd::as_raw_fd),
                child_pid: session.child_pid,
                cwd: session.cwd.clone(),
                cols: session.cols,
                rows: session.rows,
                state: session.state.replay(),
                recent: session.raw_buffer.iter().cloned().collect(),
                created_at: session.created_at,
                last_activity: session.last_activity,
                exit_code: session.exit_code,
                handle: session.handle.clone(),
            });
        }
        handed
    }

    /// The hand-over failed: read every PTY again.
    pub async fn take_back(&self) {
        let sessions: Vec<_> = self.sessions.read().await.values().cloned().collect();
        for session in sessions {
            if let Err(error) = start_reader(&session).await {
                tracing::error!(%error, "a PTY is not read any more");
            }
        }
    }

    /// Go on with a PTY the daemon before this one handed over.
    pub async fn take_over(&self, handed: HandedPty) -> Result<(), String> {
        let sigchld = signal(SignalKind::child()).map_err(|e| format!("cannot watch child processes: {e}"))?;
        let mut state = TerminalState::new(handed.rows, handed.cols);
        state.restore(&handed.state);
        let raw_buffer_data_bytes = handed
            .recent
            .iter()
            .map(|event| match event {
                BufferEvent::Data(data) => data.len(),
                BufferEvent::Resize { .. } => 0,
            })
            .sum();
        let session = PtySession {
            id: handed.id,
            async_fd: None,
            // SAFETY: the master the daemon before this one left open for it, owned by nobody.
            master: handed.master.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) }),
            child_pid: handed.child_pid,
            cwd: handed.cwd,
            cols: handed.cols,
            rows: handed.rows,
            state,
            raw_buffer: handed.recent.into(),
            raw_buffer_data_bytes,
            created_at: handed.created_at,
            last_activity: handed.last_activity,
            exit_code: handed.exit_code,
            data_subscribers: vec![],
            exit_tx: broadcast::channel(4).0,
            resize_tx: broadcast::channel(16).0,
            reader_handle: None,
            handle: handed.handle,
            input_owner: None,
        };
        self.install(session, sigchld).await
    }

    /// How many PTYs were started, so that the next daemon's ids go on from there.
    pub fn started(&self) -> usize {
        self.counter.load(Ordering::Relaxed)
    }

    pub fn set_started(&self, count: usize) {
        self.counter.store(count, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub async fn get_initial_state(&self, session_id: &str) -> Result<Vec<BufferEvent>, String> {
        let session = {
            let sessions = self.sessions.read().await;
            Arc::clone(sessions
                .get(session_id)
                .ok_or_else(|| format!("session {} not found", session_id))?)
        };
        let mut session = session.lock().await;
        Ok(session.initial_events())
    }

    /// A fresh id for one attachment (PtyStream) to a session.
    pub fn next_attachment_id(&self) -> u64 {
        self.attachments.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Make `attachment` the only one allowed to write to the session.
    pub async fn focus(&self, session_id: &str, attachment: u64) -> Result<(), String> {
        let session = self.get_session(session_id).await?;
        session.lock().await.input_owner = Some(attachment);
        Ok(())
    }

    /// Give up ownership when `attachment` detaches, so the remaining ones can write.
    pub async fn release(&self, session_id: &str, attachment: u64) {
        let Ok(session) = self.get_session(session_id).await else { return };
        let mut session = session.lock().await;
        if session.input_owner == Some(attachment) {
            session.input_owner = None;
        }
    }

    /// Write on behalf of an attachment. Every attached terminal answers the program's
    /// queries; of the `gated` (terminal) attachments, only the focused one's answers and
    /// keystrokes reach the PTY. Ungated (background) writes always land. Returns whether
    /// the data was written.
    pub async fn write_from(&self, session_id: &str, attachment: u64, gated: bool, data: &[u8]) -> Result<bool, String> {
        let owner = self.get_session(session_id).await?.lock().await.input_owner;
        if gated && owner.is_some_and(|owner| owner != attachment) {
            return Ok(false);
        }
        self.write(session_id, data).await?;
        Ok(true)
    }

    pub async fn write(&self, session_id: &str, data: &[u8]) -> Result<(), String> {
        let async_fd = {
            let session = {
                let sessions = self.sessions.read().await;
                Arc::clone(sessions
                    .get(session_id)
                    .ok_or_else(|| format!("session {} not found", session_id))?)
            };
            let session = session.lock().await;
            if session.exit_code.is_some() {
                return Ok(());
            }
            match &session.async_fd {
                Some(afd) => Arc::clone(afd),
                None => return Err("pty master fd already released".to_string()),
            }
        };

        let mut offset = 0;
        while offset < data.len() {
            let mut guard = async_fd
                .writable()
                .await
                .map_err(|e| format!("writable await failed: {}", e))?;

            match guard.try_io(|fd| {
                let slice = &data[offset..];
                let n = unsafe {
                    libc::write(
                        fd.as_raw_fd(),
                        slice.as_ptr() as *const libc::c_void,
                        slice.len(),
                    )
                };
                if n < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            }) {
                Ok(Ok(n)) => offset += n,
                Ok(Err(e)) => {
                    // EIO on the master side means the child has closed its
                    // slave — i.e. the process exited just before/between the
                    // exit_code check and this write. Treat it as a benign
                    // race: the remaining bytes have nowhere to go, so return
                    // success (mirrors the behaviour of the early exit_code
                    // short-circuit above, and matches how the read loop
                    // treats EIO).
                    if e.raw_os_error() == Some(libc::EIO) {
                        return Ok(());
                    }
                    return Err(format!("write failed: {}", e));
                }
                // try_io observed WouldBlock — loop and re-await writability.
                Err(_would_block) => continue,
            }
        }
        Ok(())
    }

    pub async fn resize(&self, session_id: &str, cols: u16, rows: u16) -> Result<(), String> {
        let session = {
            let sessions = self.sessions.read().await;
            Arc::clone(sessions
                .get(session_id)
                .ok_or_else(|| format!("session {} not found", session_id))?)
        };
        let mut session = session.lock().await;
        if session.exit_code.is_some() {
            return Ok(());
        }
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let Some(master) = &session.master else {
            return Err("pty master fd already released".to_string());
        };
        let ret = unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &ws) };
        if ret < 0 {
            return Err(format!(
                "ioctl TIOCSWINSZ failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        session.cols = cols;
        session.rows = rows;
        session.raw_buffer.push_back(BufferEvent::Resize { cols, rows });
        session.last_activity = chrono_now_millis();
        let _ = session.resize_tx.send((cols as i32, rows as i32));
        Ok(())
    }

    pub async fn kill(&self, session_id: &str) {
        let removed = self.sessions.write().await.remove(session_id);
        if let Some(session) = removed {
            let mut session = session.lock().await;
            // Release the idempotency handle — but only if it still maps to this
            // session (a newer session may have re-claimed it after this one exited).
            if let Some(h) = session.handle.take() {
                let mut handles = self.handles.write().await;
                if handles.get(&h).is_some_and(|mapped| mapped.as_str() == session_id) {
                    handles.remove(&h);
                }
            }
            stop_reader(&mut session).await;
            let pid = session.child_pid;
            let mut exit_rx = session.exit_tx.subscribe();
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
            drop(session.master.take());
            // Release lock so the waitpid task can access the session to broadcast exit
            drop(session);
            // SIGKILL fallback: if process doesn't exit within 5s after SIGTERM,
            // send SIGKILL to prevent zombie processes from SIGTERM-immune processes.
            // Safe because waitpid hasn't reaped the child yet, so PID is still ours.
            tokio::spawn(async move {
                if tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    exit_rx.recv(),
                )
                .await
                .is_err()
                {
                    tracing::warn!(pid, "process did not exit after SIGTERM, sending SIGKILL");
                    unsafe { libc::kill(pid, libc::SIGKILL); }
                }
            });
            tracing::info!(session_id, "pty session killed");
        } else {
            tracing::warn!(session_id, "kill: session not found");
        }
    }

    pub async fn list_sessions(&self) -> Vec<PtySessionInfo> {
        let sessions = self.sessions.read().await;
        let mut result = Vec::with_capacity(sessions.len());
        for session in sessions.values() {
            let s = session.lock().await;
            result.push(PtySessionInfo {
                id: s.id.clone(),
                cwd: s.cwd.clone(),
                cols: s.cols as i32,
                rows: s.rows as i32,
                created_at: s.created_at,
                last_activity: s.last_activity,
            });
        }
        result
    }

    /// Atomically subscribe to live data AND snapshot initial state under one lock.
    /// This eliminates the race where data arriving between get_initial_state()
    /// and subscribe_data() would be lost, corrupting the terminal.
    ///
    /// Each subscriber gets its own ~10MB mpsc buffer. The read loop fans out
    /// directly to all subscribers via try_send() — no intermediate broadcast
    /// or bridge tasks. A slow gRPC client whose buffer fills is dropped.
    pub async fn subscribe_with_initial_state(
        &self,
        session_id: &str,
    ) -> Result<(Vec<BufferEvent>, mpsc::Receiver<Vec<u8>>), String> {
        let session = self.get_session(session_id).await?;
        let mut session = session.lock().await;

        // Register subscriber first — any data arriving after this point
        // goes into the mpsc buffer via the read loop.
        let (tx, rx) = mpsc::channel(PTY_SUBSCRIBER_CAP);
        session.data_subscribers.push(tx);

        // Snapshot state — guaranteed no gap between snapshot and subscription
        let events = session.initial_events();
        Ok((events, rx))
    }

    /// Subscribe to exit broadcasts for a session.
    pub async fn subscribe_exit(
        &self,
        session_id: &str,
    ) -> Result<broadcast::Receiver<(i32, Option<i32>)>, String> {
        let session = self.get_session(session_id).await?;
        let session = session.lock().await;
        Ok(session.exit_tx.subscribe())
    }

    /// Subscribe to resize broadcasts for a session.
    pub async fn subscribe_resize(
        &self,
        session_id: &str,
    ) -> Result<broadcast::Receiver<(i32, i32)>, String> {
        let session = self.get_session(session_id).await?;
        let session = session.lock().await;
        Ok(session.resize_tx.subscribe())
    }

    /// Get the current terminal size for a session.
    pub async fn get_size(&self, session_id: &str) -> Result<(i32, i32), String> {
        let session = self.get_session(session_id).await?;
        let session = session.lock().await;
        Ok((session.cols as i32, session.rows as i32))
    }

    /// Get the exit code for a session (if already exited).
    pub async fn get_exit_code(&self, session_id: &str) -> Result<Option<i32>, String> {
        let session = self.get_session(session_id).await?;
        let session = session.lock().await;
        Ok(session.exit_code)
    }

    /// Look up a session by ID (read-locks the map briefly, returns Arc to per-session mutex).
    async fn get_session(&self, session_id: &str) -> Result<Arc<Mutex<PtySession>>, String> {
        let sessions = self.sessions.read().await;
        sessions
            .get(session_id)
            .cloned()
            .ok_or_else(|| format!("session {} not found", session_id))
    }

    pub async fn shutdown(&self) {
        // Drain sessions from map first, releasing the write lock to avoid
        // blocking all other operations during per-session cleanup.
        let drained: Vec<_> = self.sessions.write().await.drain().collect();
        self.handles.write().await.clear();

        let mut sigkill_tasks = Vec::new();
        for (id, session) in drained {
            let mut session = session.lock().await;
            stop_reader(&mut session).await;
            let pid = session.child_pid;
            let mut exit_rx = session.exit_tx.subscribe();
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
            drop(session.master.take());
            drop(session);
            sigkill_tasks.push(tokio::spawn(async move {
                if tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    exit_rx.recv(),
                )
                .await
                .is_err()
                {
                    tracing::warn!(pid, "process did not exit after SIGTERM during shutdown, sending SIGKILL");
                    unsafe { libc::kill(pid, libc::SIGKILL); }
                }
            }));
            tracing::info!(session_id = %id, "pty session killed during shutdown");
        }

        // Wait for all SIGKILL fallback tasks (max 5s total since they run concurrently)
        for task in sigkill_tasks {
            let _ = task.await;
        }
    }
}

/// Wait until the shell is ready to accept input by detecting silence after output.
///
/// Phase 1: wait for the first PTY output chunk (shell has started). 5s timeout.
/// Phase 2: wait for 200ms of silence after the last output (shell prompt drawn, init done). 30s timeout.
async fn wait_for_shell_ready(rx: &mut mpsc::Receiver<Vec<u8>>) {
    // Phase 1: wait for first output (5s timeout)
    let phase1_timeout = tokio::time::sleep(std::time::Duration::from_secs(5));
    tokio::pin!(phase1_timeout);

    loop {
        tokio::select! {
            result = rx.recv() => {
                match result {
                    Some(_) => break,
                    None => return,
                }
            }
            _ = &mut phase1_timeout => {
                tracing::warn!("wait_for_shell_ready: timed out waiting for first output");
                return;
            }
        }
    }

    // Phase 2: wait for 200ms of silence (30s timeout)
    let phase2_timeout = tokio::time::sleep(std::time::Duration::from_secs(30));
    tokio::pin!(phase2_timeout);

    loop {
        let silence = tokio::time::sleep(std::time::Duration::from_millis(200));
        tokio::select! {
            result = rx.recv() => {
                match result {
                    Some(_) => continue,
                    None => return,
                }
            }
            _ = silence => return,
            _ = &mut phase2_timeout => {
                tracing::warn!("wait_for_shell_ready: timed out waiting for silence");
                return;
            }
        }
    }
}

/// Wrapper so AsyncFd can own something with AsRawFd.
struct FdWrapper(RawFd);

impl AsRawFd for FdWrapper {
    fn as_raw_fd(&self) -> RawFd {
        self.0
    }
}

async fn read_pty_loop(
    async_fd: Arc<AsyncFd<FdWrapper>>,
    session: Arc<Mutex<PtySession>>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    loop {
        let mut guard = async_fd.readable().await?;
        let mut buf = [0u8; 4096];
        match guard.try_io(|fd| {
            let n = unsafe {
                libc::read(
                    fd.as_raw_fd(),
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                )
            };
            if n < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(n as usize)
            }
        }) {
            Ok(Ok(0)) => break, // EOF
            Ok(Ok(n)) => {
                let chunk = buf[..n].to_vec();

                // Fan out to subscribers + update raw_buffer under lock
                {
                    let mut session = session.lock().await;
                    session.last_activity = chrono_now_millis();

                    // Fan out directly to per-subscriber mpsc channels (non-blocking)
                    session.data_subscribers.retain(|tx| {
                        tx.try_send(chunk.clone()).is_ok()
                    });

                    session.retain_output(&chunk);
                }
            }
            Ok(Err(e)) => {
                // EIO is normal when child exits
                if e.raw_os_error() == Some(libc::EIO) {
                    break;
                }
                return Err(e.into());
            }
            Err(_would_block) => continue,
        }
    }
    Ok(())
}


/// How `child_pid` ended: its exit code, and the signal that killed it.
fn try_wait(child_pid: libc::pid_t) -> Option<(i32, Option<i32>)> {
    let mut status: libc::c_int = 0;
    // SAFETY: writes to `status` alone.
    match unsafe { libc::waitpid(child_pid, &mut status, libc::WNOHANG) } {
        0 => None,
        pid if pid < 0 => {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                return None;
            }
            // Reaped already, by the daemon before this one as it handed over.
            tracing::warn!(child_pid, %error, "a process's exit status is lost");
            Some((-1, None))
        }
        _ if libc::WIFEXITED(status) => Some((libc::WEXITSTATUS(status), None)),
        _ if libc::WIFSIGNALED(status) => Some((-1, Some(libc::WTERMSIG(status)))),
        _ => Some((-1, None)),
    }
}

/// Wait for `child_pid` to exit. No thread waits with it: there can be more PTYs than the
/// runtime has blocking threads, which file operations need too.
async fn wait_for_exit(child_pid: libc::pid_t, mut sigchld: Signal) -> (i32, Option<i32>) {
    loop {
        if let Some(exit) = try_wait(child_pid) {
            return exit;
        }
        if sigchld.recv().await.is_none() {
            std::future::pending::<()>().await; // the runtime is ending
        }
    }
}

/// Read `session`'s PTY, if it has one and is not read yet.
async fn start_reader(session: &Arc<Mutex<PtySession>>) -> Result<(), String> {
    let mut locked = session.lock().await;
    let Some(master) = &locked.master else {
        return Ok(()); // killed
    };
    if locked.async_fd.is_some() {
        return Ok(());
    }
    let master_fd = master.as_raw_fd();
    // Non-blocking, and close-on-exec so processes the daemon runs later (exec
    // requests) don't hold this PTY open either.
    unsafe {
        let flags = libc::fcntl(master_fd, libc::F_GETFL);
        libc::fcntl(master_fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        let fd_flags = libc::fcntl(master_fd, libc::F_GETFD);
        libc::fcntl(master_fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
    }
    // Register the non-blocking fd with tokio's I/O driver once. Both the
    // reader loop and PtyManager::write share this registration via Arc —
    // a second registration of the same fd would fail with EEXIST.
    let async_fd = Arc::new(AsyncFd::new(FdWrapper(master_fd)).map_err(|e| format!("AsyncFd::new failed: {e}"))?);
    locked.async_fd = Some(Arc::clone(&async_fd));
    let (reader_session, reader_id) = (Arc::clone(session), locked.id.clone());
    locked.reader_handle = Some(tokio::spawn(async move {
        if let Err(e) = read_pty_loop(async_fd, reader_session).await {
            tracing::debug!(session_id = %reader_id, error = %e, "pty reader ended");
        }
    }));
    Ok(())
}

/// Stop reading a PTY. abort() only schedules cancellation; the task (and its AsyncFd) may
/// still be alive until tokio processes it. Awaiting ensures the AsyncFd is fully dropped and
/// deregistered from epoll BEFORE the fd is closed, preventing fd-reuse corruption in tokio's
/// I/O driver. In-flight writes that still hold their own Arc will observe EBADF.
async fn stop_reader(session: &mut PtySession) {
    if let Some(handle) = session.reader_handle.take() {
        handle.abort();
        let _ = handle.await;
    }
    let _ = session.async_fd.take();
}

fn chrono_now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_shell_names_are_found_on_path() {
        assert_eq!(resolve_on_path("/bin/zsh"), "/bin/zsh");
        assert!(resolve_on_path("sh").ends_with("/sh"));
        assert_eq!(resolve_on_path("definitely-not-a-shell-xyz"), "definitely-not-a-shell-xyz");
    }

    #[test]
    fn the_child_environment_overrides_and_sets_term() {
        let base = vec![
            ("PATH".into(), "/bin".into()),
            ("TERM".into(), "dumb".into()),
            ("KEEP".into(), "1".into()),
        ];
        let mut overrides = HashMap::new();
        overrides.insert("PATH".to_owned(), "/usr/bin".to_owned());
        overrides.insert("NEW".to_owned(), "x".to_owned());
        overrides.insert("BAD".to_owned(), "a\0b".to_owned());
        let env: Vec<String> = child_environment(base.into_iter(), &overrides)
            .into_iter()
            .map(|c| c.into_string().unwrap())
            .collect();
        assert!(env.contains(&"PATH=/usr/bin".to_owned()));
        assert!(env.contains(&"TERM=xterm-256color".to_owned()));
        assert!(env.contains(&"KEEP=1".to_owned()));
        assert!(env.contains(&"NEW=x".to_owned()));
        assert!(!env.iter().any(|e| e.starts_with("BAD=")), "an interior NUL cannot be passed");
        assert_eq!(env.iter().filter(|e| e.starts_with("PATH=")).count(), 1);
    }

    #[test]
    fn get_login_shell_returns_nonempty() {
        let shell = get_login_shell();
        assert!(!shell.is_empty());
        // Should be a valid path
        assert!(shell.starts_with('/'));
    }

    #[test]
    fn chrono_now_millis_returns_positive() {
        let ms = chrono_now_millis();
        assert!(ms > 0);
    }

    #[tokio::test]
    async fn pty_manager_new_has_no_sessions() {
        let mgr = PtyManager::new();
        let sessions = mgr.list_sessions().await;
        assert!(sessions.is_empty());
    }

    #[tokio::test]
    async fn create_pty_returns_id() {
        let mgr = PtyManager::new();
        let id = mgr
            .create_pty("/tmp".into(), HashMap::new(), 80, 24, None, None)
            .await
            .unwrap();

        assert!(id.starts_with("pty-"));

        let sessions = mgr.list_sessions().await;
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, id);
        assert_eq!(sessions[0].cols, 80);
        assert_eq!(sessions[0].rows, 24);

        mgr.kill(&id).await;
    }

    /// Descriptors of `pid` that are PTY masters (`/dev/ptmx`).
    fn ptmx_fds(pid: libc::pid_t) -> usize {
        if cfg!(target_os = "linux") {
            std::fs::read_dir(format!("/proc/{pid}/fd"))
                .map(|dir| {
                    dir.filter_map(|e| e.ok())
                        .filter(|e| std::fs::read_link(e.path()).is_ok_and(|t| t.to_string_lossy().contains("ptmx")))
                        .count()
                })
                .unwrap_or(0)
        } else {
            let out = std::process::Command::new("lsof").args(["-n", "-P", "-p", &pid.to_string()]).output().unwrap();
            String::from_utf8_lossy(&out.stdout).lines().filter(|l| l.contains("/dev/ptmx")).count()
        }
    }

    #[tokio::test]
    async fn a_shell_holds_no_other_pty_open() {
        let mgr = PtyManager::new();
        let first = mgr.create_pty("/tmp".into(), HashMap::new(), 80, 24, None, None).await.unwrap();
        let second = mgr.create_pty("/tmp".into(), HashMap::new(), 80, 24, None, None).await.unwrap();
        let session = mgr.sessions.read().await.get(&second).unwrap().clone();
        let pid = session.lock().await.child_pid;
        // Past exec: the shell is running.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert_eq!(ptmx_fds(pid), 0, "the second shell inherited a PTY master");
        mgr.kill(&first).await;
        mgr.kill(&second).await;
    }

    #[tokio::test]
    async fn create_pty_distinct_ids() {
        let mgr = PtyManager::new();
        let id1 = mgr.create_pty("/tmp".into(), HashMap::new(), 80, 24, None, None).await.unwrap();
        let id2 = mgr.create_pty("/tmp".into(), HashMap::new(), 80, 24, None, None).await.unwrap();

        assert_ne!(id1, id2);
        assert!(id1.starts_with("pty-"));
        assert!(id2.starts_with("pty-"));

        mgr.kill(&id1).await;
        mgr.kill(&id2).await;
    }

    #[tokio::test]
    async fn create_pty_same_handle_returns_existing_session() {
        let mgr = PtyManager::new();
        let handle = Some("handle-a".to_string());
        let id1 = mgr.create_pty("/tmp".into(), HashMap::new(), 80, 24, None, handle.clone()).await.unwrap();
        let id2 = mgr.create_pty("/tmp".into(), HashMap::new(), 80, 24, None, handle).await.unwrap();

        assert_eq!(id1, id2);
        assert_eq!(mgr.list_sessions().await.len(), 1);

        mgr.kill(&id1).await;
    }

    #[tokio::test]
    async fn create_pty_handle_released_on_kill() {
        let mgr = PtyManager::new();
        let handle = Some("handle-b".to_string());
        let id1 = mgr.create_pty("/tmp".into(), HashMap::new(), 80, 24, None, handle.clone()).await.unwrap();
        mgr.kill(&id1).await;

        let id2 = mgr.create_pty("/tmp".into(), HashMap::new(), 80, 24, None, handle).await.unwrap();
        assert_ne!(id1, id2);

        mgr.kill(&id2).await;
    }

    #[tokio::test]
    async fn create_pty_empty_handle_never_deduplicates() {
        let mgr = PtyManager::new();
        let id1 = mgr.create_pty("/tmp".into(), HashMap::new(), 80, 24, None, Some(String::new())).await.unwrap();
        let id2 = mgr.create_pty("/tmp".into(), HashMap::new(), 80, 24, None, Some(String::new())).await.unwrap();

        assert_ne!(id1, id2);

        mgr.kill(&id1).await;
        mgr.kill(&id2).await;
    }

    #[tokio::test]
    async fn create_pty_handle_of_exited_session_creates_fresh() {
        let mgr = PtyManager::new();
        let handle = Some("handle-c".to_string());
        let id1 = mgr.create_pty("/tmp".into(), HashMap::new(), 80, 24, None, handle.clone()).await.unwrap();

        // Simulate the child having exited without the session being killed.
        {
            let sessions = mgr.sessions.read().await;
            sessions.get(&id1).unwrap().lock().await.exit_code = Some(0);
        }

        let id2 = mgr.create_pty("/tmp".into(), HashMap::new(), 80, 24, None, handle).await.unwrap();
        assert_ne!(id1, id2);

        // The handle now maps to the fresh session; killing the old one must not
        // release the remapped handle.
        mgr.kill(&id1).await;
        let id3 = mgr.create_pty("/tmp".into(), HashMap::new(), 80, 24, None, Some("handle-c".to_string())).await.unwrap();
        assert_eq!(id2, id3);

        mgr.kill(&id2).await;
    }

    #[tokio::test]
    async fn write_to_nonexistent_session_errors() {
        let mgr = PtyManager::new();
        let result = mgr.write("nonexistent", b"hello").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn resize_nonexistent_session_errors() {
        let mgr = PtyManager::new();
        let result = mgr.resize("nonexistent", 120, 40).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn get_exit_code_nonexistent_errors() {
        let mgr = PtyManager::new();
        let result = mgr.get_exit_code("nonexistent").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn get_size_returns_initial_dimensions() {
        let mgr = PtyManager::new();
        let id = mgr.create_pty("/tmp".into(), HashMap::new(), 100, 50, None, None).await.unwrap();

        let (cols, rows) = mgr.get_size(&id).await.unwrap();
        assert_eq!(cols, 100);
        assert_eq!(rows, 50);

        mgr.kill(&id).await;
    }

    #[tokio::test]
    async fn write_large_payload_completes_via_backpressure() {
        // Regression guard for the macOS paste hang: writes larger than the
        // PTY slave input buffer (~1KB on macOS, ~4KB on Linux) must loop on
        // EAGAIN via AsyncFd::writable() until every byte lands. The shell
        // echoes input back, which drains the slave buffer through the reader
        // task — so write() completes only if the loop is correctly yielding
        // back to the runtime.
        let mgr = PtyManager::new();
        let id = mgr
            .create_pty("/tmp".into(), HashMap::new(), 80, 24, None, None)
            .await
            .unwrap();

        // 64KB of printable bytes terminated by a newline — well past
        // MAX_CANON on both platforms, so EAGAIN is exercised.
        let mut payload = vec![b'a'; 64 * 1024];
        payload.push(b'\n');

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            mgr.write(&id, &payload),
        )
        .await;

        assert!(result.is_ok(), "write did not complete within 10s");
        assert!(result.unwrap().is_ok(), "write returned an error");

        mgr.kill(&id).await;
    }

    #[tokio::test]
    async fn any_attachment_writes_until_one_focuses() {
        let mgr = PtyManager::new();
        let id = mgr.create_pty("/tmp".into(), HashMap::new(), 80, 24, None, None).await.unwrap();
        let (a, b) = (mgr.next_attachment_id(), mgr.next_attachment_id());
        assert_ne!(a, b);

        assert!(mgr.write_from(&id, a, true, b"x").await.unwrap());
        assert!(mgr.write_from(&id, b, true, b"x").await.unwrap());

        mgr.kill(&id).await;
    }

    #[tokio::test]
    async fn only_the_most_recently_focused_attachment_writes() {
        let mgr = PtyManager::new();
        let id = mgr.create_pty("/tmp".into(), HashMap::new(), 80, 24, None, None).await.unwrap();
        let (a, b) = (mgr.next_attachment_id(), mgr.next_attachment_id());

        mgr.focus(&id, a).await.unwrap();
        assert!(mgr.write_from(&id, a, true, b"x").await.unwrap());
        assert!(!mgr.write_from(&id, b, true, b"\x1b[?1;2c").await.unwrap());

        mgr.focus(&id, b).await.unwrap();
        assert!(!mgr.write_from(&id, a, true, b"\x1b[?1;2c").await.unwrap());
        assert!(mgr.write_from(&id, b, true, b"x").await.unwrap());

        mgr.kill(&id).await;
    }

    #[tokio::test]
    async fn background_attachments_write_regardless_of_focus() {
        let mgr = PtyManager::new();
        let id = mgr.create_pty("/tmp".into(), HashMap::new(), 80, 24, None, None).await.unwrap();
        let (terminal, background) = (mgr.next_attachment_id(), mgr.next_attachment_id());
        mgr.focus(&id, terminal).await.unwrap();

        assert!(mgr.write_from(&id, background, false, b"prompt\n").await.unwrap());

        mgr.kill(&id).await;
    }

    #[tokio::test]
    async fn releasing_the_owner_lets_every_attachment_write_again() {
        let mgr = PtyManager::new();
        let id = mgr.create_pty("/tmp".into(), HashMap::new(), 80, 24, None, None).await.unwrap();
        let (a, b) = (mgr.next_attachment_id(), mgr.next_attachment_id());
        mgr.focus(&id, a).await.unwrap();

        // A non-owner detaching leaves ownership alone.
        mgr.release(&id, b).await;
        assert!(!mgr.write_from(&id, b, true, b"x").await.unwrap());

        mgr.release(&id, a).await;
        assert!(mgr.write_from(&id, b, true, b"x").await.unwrap());

        mgr.kill(&id).await;
    }

    #[tokio::test]
    async fn focus_on_a_missing_session_errors() {
        let mgr = PtyManager::new();
        assert!(mgr.focus("nonexistent", 1).await.is_err());
        assert!(mgr.write_from("nonexistent", 1, true, b"x").await.is_err());
        mgr.release("nonexistent", 1).await;
    }

    #[tokio::test]
    async fn write_and_get_initial_state() {
        let mgr = PtyManager::new();
        let id = mgr.create_pty("/tmp".into(), HashMap::new(), 80, 24, None, None).await.unwrap();

        // Write something to the pty
        let _ = mgr.write(&id, b"echo hello\n").await;

        // Give the pty a moment to process
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let events = mgr.get_initial_state(&id).await;
        assert!(events.is_ok());
        let events = events.unwrap();
        assert!(!events.is_empty());

        mgr.kill(&id).await;
    }

    #[tokio::test]
    async fn resize_pty_updates_dimensions() {
        let mgr = PtyManager::new();
        let id = mgr.create_pty("/tmp".into(), HashMap::new(), 80, 24, None, None).await.unwrap();

        mgr.resize(&id, 120, 40).await.unwrap();
        let (cols, rows) = mgr.get_size(&id).await.unwrap();
        assert_eq!(cols, 120);
        assert_eq!(rows, 40);

        mgr.kill(&id).await;
    }

    #[tokio::test]
    async fn kill_removes_session() {
        let mgr = PtyManager::new();
        let id = mgr.create_pty("/tmp".into(), HashMap::new(), 80, 24, None, None).await.unwrap();

        mgr.kill(&id).await;

        let sessions = mgr.list_sessions().await;
        assert!(sessions.is_empty());
    }

    #[tokio::test]
    async fn kill_nonexistent_is_noop() {
        let mgr = PtyManager::new();
        mgr.kill("nonexistent").await; // should not panic
    }

    #[tokio::test]
    async fn subscribe_with_initial_state_nonexistent_errors() {
        let mgr = PtyManager::new();
        assert!(mgr.subscribe_with_initial_state("nonexistent").await.is_err());
    }

    #[tokio::test]
    async fn subscribe_exit_nonexistent_errors() {
        let mgr = PtyManager::new();
        assert!(mgr.subscribe_exit("nonexistent").await.is_err());
    }

    #[tokio::test]
    async fn subscribe_resize_nonexistent_errors() {
        let mgr = PtyManager::new();
        assert!(mgr.subscribe_resize("nonexistent").await.is_err());
    }

    #[tokio::test]
    async fn get_size_nonexistent_errors() {
        let mgr = PtyManager::new();
        assert!(mgr.get_size("nonexistent").await.is_err());
    }

    #[tokio::test]
    async fn shutdown_clears_all_sessions() {
        let mgr = PtyManager::new();
        mgr.create_pty("/tmp".into(), HashMap::new(), 80, 24, None, None).await.unwrap();
        mgr.create_pty("/tmp".into(), HashMap::new(), 80, 24, None, None).await.unwrap();

        assert_eq!(mgr.list_sessions().await.len(), 2);

        mgr.shutdown().await;
        assert!(mgr.list_sessions().await.is_empty());
    }

    #[tokio::test]
    async fn get_exit_code_initially_none() {
        let mgr = PtyManager::new();
        let id = mgr.create_pty("/tmp".into(), HashMap::new(), 80, 24, None, None).await.unwrap();

        let exit_code = mgr.get_exit_code(&id).await.unwrap();
        assert!(exit_code.is_none());

        mgr.kill(&id).await;
    }

    #[tokio::test]
    async fn raw_buffer_starts_empty() {
        let mgr = PtyManager::new();
        let id = mgr.create_pty("/tmp".into(), HashMap::new(), 80, 24, None, None).await.unwrap();

        let sessions = mgr.sessions.read().await;
        let session = sessions.get(&id).unwrap().lock().await;
        assert!(session.raw_buffer.is_empty());
        assert_eq!(session.raw_buffer_data_bytes, 0);
        drop(session);
        drop(sessions);

        mgr.kill(&id).await;
    }

    #[tokio::test]
    async fn raw_buffer_accumulates_data() {
        let mgr = PtyManager::new();
        let id = mgr.create_pty("/tmp".into(), HashMap::new(), 80, 24, None, None).await.unwrap();

        // Write data and wait for read loop to process
        mgr.write(&id, b"echo test\n").await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let sessions = mgr.sessions.read().await;
        let session = sessions.get(&id).unwrap().lock().await;
        // Buffer should have accumulated some data events
        assert!(session.raw_buffer_data_bytes > 0);
        assert!(!session.raw_buffer.is_empty());
        drop(session);
        drop(sessions);

        mgr.kill(&id).await;
    }

    #[tokio::test]
    async fn raw_buffer_flush_cap() {
        let mgr = PtyManager::new();
        let id = mgr.create_pty("/tmp".into(), HashMap::new(), 80, 24, None, None).await.unwrap();

        {
            let sessions = mgr.sessions.read().await;
            let mut session = sessions.get(&id).unwrap().lock().await;

            session.retain_output(&vec![b'A'; RAW_BUFFER_CAP + 100]);

            // After flush, buffer should be within cap
            assert!(session.raw_buffer_data_bytes <= RAW_BUFFER_CAP);
        }

        mgr.kill(&id).await;
    }

    fn data(events: &[BufferEvent]) -> Vec<u8> {
        events
            .iter()
            .flat_map(|event| match event {
                BufferEvent::Data(data) => data.clone(),
                BufferEvent::Resize { .. } => Vec::new(),
            })
            .collect()
    }

    #[tokio::test]
    async fn the_recent_output_begins_between_sequences() {
        let mgr = PtyManager::new();
        let id = mgr.create_pty("/tmp".into(), HashMap::new(), 80, 24, None, None).await.unwrap();
        let session = mgr.get_session(&id).await.unwrap();
        stop_reader(&mut *session.lock().await).await;
        let mut session = session.lock().await;
        session.raw_buffer.clear();
        session.raw_buffer_data_bytes = 0;

        // Chunks of 1 KB split every sequence somewhere else; the oldest keep falling out.
        let sequence = "\x1b[38;2;10;20;30mé✓🎉\x1b]0;a title\x07";
        let output = sequence.repeat((RAW_BUFFER_CAP + 40_000) / sequence.len());
        for piece in output.as_bytes().chunks(777) {
            session.retain_output(piece);
        }
        assert!(session.raw_buffer_data_bytes <= RAW_BUFFER_CAP);
        let kept: Vec<BufferEvent> = session.raw_buffer.iter().cloned().collect();
        let kept = data(&kept);
        assert_eq!(kept.len(), session.raw_buffer_data_bytes);
        assert!(output.as_bytes().ends_with(&kept));
        let at = output.len() - kept.len();
        let within = at % sequence.len();
        let bounds: Vec<usize> = [0, "\x1b[38;2;10;20;30m".len()]
            .into_iter()
            .chain("é✓🎉".char_indices().map(|(i, c)| "\x1b[38;2;10;20;30m".len() + i + c.len_utf8()))
            .collect();
        assert!(bounds.contains(&within), "{within} in {bounds:?}");

        // A resize right after an unfinished sequence: there is nothing to put it back on.
        session.raw_buffer = VecDeque::from([BufferEvent::Resize { cols: 10, rows: 5 }]);
        session.raw_buffer_data_bytes = 0;
        session.fold(b"x\x1b[3");
        assert!(matches!(session.raw_buffer.front(), Some(BufferEvent::Resize { .. })));
        drop(session);
        mgr.kill(&id).await;
    }

    #[tokio::test]
    async fn a_shell_is_not_started_in_another_directory() {
        let mgr = PtyManager::new();
        let create = |cwd: &str| mgr.create_pty(cwd.to_owned(), HashMap::new(), 80, 24, None, None);
        let missing = create("/nonexistent/dir").await.unwrap_err();
        assert!(missing.contains("/nonexistent/dir") && missing.contains("cannot be used"), "{missing}");
        let file = tempfile::NamedTempFile::new().unwrap();
        let file = create(file.path().to_str().unwrap()).await.unwrap_err();
        assert!(file.contains("is not a directory"), "{file}");
        assert!(mgr.list_sessions().await.is_empty());
    }

    #[tokio::test]
    async fn every_exit_is_seen_whoever_exits_meanwhile() {
        let mgr = PtyManager::new();
        let mut exits = Vec::new();
        for code in 0..20 {
            let id = mgr
                .create_pty("/tmp".into(), HashMap::new(), 80, 24, Some(format!("sh -c 'exit {code}'")), None)
                .await
                .unwrap();
            exits.push((code, mgr.subscribe_exit(&id).await.unwrap()));
        }
        for (code, mut exit) in exits {
            let seen = tokio::time::timeout(std::time::Duration::from_secs(60), exit.recv()).await;
            assert_eq!(seen.unwrap().unwrap(), (code, None));
        }
    }

    #[tokio::test]
    async fn a_reaped_process_counts_as_exited() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        child.wait().unwrap();
        assert_eq!(try_wait(child.id() as libc::pid_t), Some((-1, None)));
        let mut running = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        assert_eq!(try_wait(running.id() as libc::pid_t), None);
        running.kill().unwrap();
        let sigchld = signal(SignalKind::child()).unwrap();
        assert_eq!(wait_for_exit(running.id() as libc::pid_t, sigchld).await, (-1, Some(libc::SIGKILL)));
    }

    #[tokio::test]
    async fn a_handed_over_pty_goes_on() {
        let first = PtyManager::new();
        let env = HashMap::from([("PS1".to_owned(), "$ ".to_owned())]);
        let id = first.create_pty("/tmp".into(), env, 90, 30, None, Some("h1".into())).await.unwrap();
        let (_, mut rx) = first.subscribe_with_initial_state(&id).await.unwrap();
        first.write(&id, b"KEPT=forty-two; echo first-$((40+2))\n").await.unwrap();
        wait_for(&mut rx, "first-42").await;

        let mut handed = first.hand_over().await;
        assert_eq!(handed.len(), 1);
        // Nothing reads it now, and it goes on for the first daemon if that has to.
        assert!(first.write(&id, b"x").await.is_err());
        first.take_back().await;
        first.take_back().await; // once is enough
        first.write(&id, b"echo second-$((40+2))\n").await.unwrap();
        wait_for(&mut rx, "second-42").await;

        // The next daemon has the same descriptors; here it gets copies.
        handed = first.hand_over().await;
        let mut pty = handed.remove(0);
        // SAFETY: duplicates a descriptor the first manager keeps open.
        pty.master = pty.master.map(|fd| unsafe { libc::dup(fd) });
        let second = PtyManager::new();
        second.set_started(first.started());
        second.take_over(pty).await.unwrap();
        assert_eq!(second.started(), 1);
        let (events, mut rx) = second.subscribe_with_initial_state(&id).await.unwrap();
        let seen = String::from_utf8_lossy(&data(&events)).into_owned();
        assert!(seen.contains("first-42") && seen.contains("second-42"), "{seen:?}");
        assert!(matches!(events[0], BufferEvent::Resize { cols: 90, rows: 30 }));
        second.write(&id, b"echo third-$KEPT\n").await.unwrap();
        wait_for(&mut rx, "third-forty-two").await;
        // Its handle still finds it.
        let same = second.create_pty("/tmp".into(), HashMap::new(), 80, 24, None, Some("h1".into())).await.unwrap();
        assert_eq!(same, id);
        second.kill(&id).await;
        first.kill(&id).await;
    }

    #[tokio::test]
    async fn an_exited_pty_is_handed_over_as_exited() {
        let mgr = PtyManager::new();
        let handed = HandedPty {
            id: "pty-1-1".into(),
            master: None,
            child_pid: 0,
            cwd: "/tmp".into(),
            cols: 80,
            rows: 24,
            state: vec![],
            recent: vec![BufferEvent::Data(b"bye".to_vec()), BufferEvent::Resize { cols: 1, rows: 1 }],
            created_at: 1,
            last_activity: 2,
            exit_code: Some(7),
            handle: None,
        };
        mgr.take_over(handed).await.unwrap();
        assert_eq!(mgr.get_exit_code("pty-1-1").await.unwrap(), Some(7));
        let (events, _) = mgr.subscribe_with_initial_state("pty-1-1").await.unwrap();
        assert!(data(&events).ends_with(b"bye"));
        let handed = mgr.hand_over().await;
        assert_eq!((handed[0].exit_code, handed[0].master), (Some(7), None));
        mgr.take_back().await;
    }

    async fn wait_for(rx: &mut mpsc::Receiver<Vec<u8>>, text: &str) {
        let mut seen = String::new();
        let found = async {
            while !seen.contains(text) {
                seen.push_str(&String::from_utf8_lossy(&rx.recv().await.expect("the PTY is read")));
            }
        };
        if tokio::time::timeout(std::time::Duration::from_secs(20), found).await.is_err() {
            panic!("no {text:?} in {seen:?}");
        }
    }

    #[tokio::test]
    async fn resize_adds_buffer_event() {
        let mgr = PtyManager::new();
        let id = mgr.create_pty("/tmp".into(), HashMap::new(), 80, 24, None, None).await.unwrap();

        mgr.resize(&id, 120, 40).await.unwrap();

        let sessions = mgr.sessions.read().await;
        let session = sessions.get(&id).unwrap().lock().await;

        // Should have at least one resize event in buffer
        let has_resize = session.raw_buffer.iter().any(|e| {
            matches!(e, BufferEvent::Resize { cols: 120, rows: 40 })
        });
        assert!(has_resize);
        drop(session);
        drop(sessions);

        mgr.kill(&id).await;
    }

    #[tokio::test]
    async fn initial_state_includes_parser_size() {
        let mgr = PtyManager::new();
        let id = mgr.create_pty("/tmp".into(), HashMap::new(), 80, 24, None, None).await.unwrap();

        let events = mgr.get_initial_state(&id).await.unwrap();

        // Should contain a resize event with the parser's size
        let has_resize = events.iter().any(|e| {
            matches!(e, BufferEvent::Resize { cols: 80, rows: 24 })
        });
        assert!(has_resize);

        mgr.kill(&id).await;
    }

    #[tokio::test]
    async fn initial_state_includes_buffer_events_after_parser_size() {
        let mgr = PtyManager::new();
        let id = mgr.create_pty("/tmp".into(), HashMap::new(), 80, 24, None, None).await.unwrap();

        // Resize to new dimensions — this goes into the buffer
        mgr.resize(&id, 100, 30).await.unwrap();

        let events = mgr.get_initial_state(&id).await.unwrap();

        // Find the parser size resize (80x24) and the buffer resize (100x30)
        let resize_events: Vec<_> = events.iter().filter(|e| {
            matches!(e, BufferEvent::Resize { .. })
        }).collect();

        // Should have at least 2 resizes: parser size + buffer resize
        assert!(resize_events.len() >= 2);

        // The buffer resize (100x30) should come after the parser size (80x24)
        let parser_size_idx = events.iter().position(|e| {
            matches!(e, BufferEvent::Resize { cols: 80, rows: 24 })
        }).unwrap();
        let buffer_resize_idx = events.iter().position(|e| {
            matches!(e, BufferEvent::Resize { cols: 100, rows: 30 })
        }).unwrap();
        assert!(buffer_resize_idx > parser_size_idx);

        mgr.kill(&id).await;
    }

    #[tokio::test]
    async fn get_initial_state_nonexistent_errors() {
        let mgr = PtyManager::new();
        assert!(mgr.get_initial_state("nonexistent").await.is_err());
    }

    #[tokio::test]
    async fn wait_for_shell_ready_detects_silence() {
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(16);

        let start = std::time::Instant::now();
        let handle = tokio::spawn(async move {
            wait_for_shell_ready(&mut rx).await;
        });

        // Simulate shell producing output for 100ms
        tx.send(b"some output".to_vec()).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        tx.send(b"more output".to_vec()).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        tx.send(b"prompt: ".to_vec()).await.unwrap();
        // Then silence — wait_for_shell_ready should return after 200ms of silence

        handle.await.unwrap();
        let elapsed = start.elapsed();

        // Should have returned after ~300ms (100ms output + 200ms silence), well under 5s
        assert!(elapsed < std::time::Duration::from_secs(2));
        // Should have waited at least 200ms for the silence window
        assert!(elapsed >= std::time::Duration::from_millis(200));
    }

    #[tokio::test]
    async fn wait_for_shell_ready_channel_closed() {
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(16);

        // Send one chunk then drop sender (simulates channel close)
        tx.send(b"output".to_vec()).await.unwrap();
        drop(tx);

        let start = std::time::Instant::now();
        wait_for_shell_ready(&mut rx).await;
        // Should return quickly once channel closes
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
    }

    #[tokio::test]
    async fn wait_for_shell_ready_no_output_times_out() {
        let (_tx, mut rx) = mpsc::channel::<Vec<u8>>(16);

        let start = std::time::Instant::now();
        wait_for_shell_ready(&mut rx).await;
        let elapsed = start.elapsed();

        // Should time out after 5s (Phase 1 timeout)
        assert!(elapsed >= std::time::Duration::from_secs(5));
        assert!(elapsed < std::time::Duration::from_secs(7));
    }

    #[tokio::test]
    async fn wait_for_shell_ready_continuous_output_waits_for_silence() {
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(16);

        let start = std::time::Instant::now();
        let handle = tokio::spawn(async move {
            wait_for_shell_ready(&mut rx).await;
        });

        // Simulate shell outputting continuously for 6 seconds (beyond old 5s shared timeout)
        for _ in 0..60 {
            tx.send(b"loading...".to_vec()).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        // Stop sending — silence should be detected after 200ms

        handle.await.unwrap();
        let elapsed = start.elapsed();

        // Should wait for all output (~6s) plus 200ms silence, not bail at 5s
        assert!(elapsed >= std::time::Duration::from_secs(6));
        assert!(elapsed < std::time::Duration::from_secs(8));
    }
}
