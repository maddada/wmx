use super::protocol::*;
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};
use rand::RngCore;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        mpsc::{sync_channel, RecvTimeoutError, SyncSender, TrySendError},
        Arc, Condvar, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;

/// One write queued for the dedicated ConPTY writer thread so neither the ConPTY
/// reader thread nor IPC handlers ever block on `writer.write_all` while holding
/// `Mutex<Terminal>`.
struct PtyWrite {
    bytes: Vec<u8>,
    reply: Option<SyncSender<std::io::Result<()>>>,
}

const PTY_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

struct Terminal {
    parser: vt100::Parser<super::callbacks::TerminalCallbacks>,
    subscribers: BTreeMap<u64, SyncSender<Vec<u8>>>,
    display: super::display::DisplayPolicy,
    title_subscribers: Vec<SyncSender<String>>,
    titles: super::title_events::Coalescer,
    master: Box<dyn MasterPty + Send>,
    /// The application's current kitty keyboard flags, readable without the lock.
    keyboard: Arc<AtomicU8>,
    /// Open `chat-claim` connections; dropping a sender ends that connection.
    chat_claims: BTreeMap<u64, SyncSender<()>>,
    next_chat_claim: u64,
    /// OSC 7501 records of this terminal (see program_status.rs), the scanner
    /// that finds them in ConPTY output, and the `watch-program-status` streams.
    program_status: super::program_status::Store,
    program_status_scanner: super::program_status::Scanner,
    program_status_subscribers: Vec<SyncSender<Value>>,
    program_status_sent_generation: u64,
    program_status_last_emit: Option<Instant>,
    /// The session shell's child processes when a program first reported
    /// (`None` until then; empty when the shell itself reported), so the
    /// daemon can tell when the reporting program exited.
    program_status_reporter: Option<Vec<super::process_snapshot::ProcessStamp>>,
    program_status_last_exit_check: Instant,
    shell_pid: u32,
}

/// Minimum gap between two program-status snapshots, as in zmx.
const PROGRAM_STATUS_MIN_INTERVAL: Duration = Duration::from_millis(100);

/// CDXC:PlatformSupport 2026-09-14 DECISION:
/// User requested native Windows agents and projects without WSL.
/// Each PowerShell session owns its ConPTY in a detached process so closing the desktop or restarting gxserver does not terminate the agent.
pub(crate) fn run(launch: Launch) -> Result<()> {
    super::launch::restore_ctrl_c()?;
    fs::create_dir_all(directory())?;
    let endpoint_path = path(&launch.name);
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(endpoint_path.with_extension("lock"))?;
    lock.try_lock()
        .context("This native session is already running")?;
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let size = PtySize {
        rows: super::display::RESTING_ROWS,
        cols: super::display::RESTING_COLS,
        pixel_width: 0,
        pixel_height: 0,
    };
    let pair = native_pty_system().openpty(size)?;
    let mut command = CommandBuilder::new(&launch.shell);
    command.arg("-NoLogo");
    let startup = launch.startup.unwrap_or_default();
    let encoded = STANDARD.encode(
        startup
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    );
    command.args(["-NoExit", "-EncodedCommand", &encoded]);
    command.cwd(&launch.cwd);
    command.env("TERM", "xterm-256color");
    command.env("COLORTERM", "truecolor");
    command.env(
        "TERM_PROGRAM",
        std::env::var("TERM_PROGRAM").unwrap_or_else(|_| "wmx".into()),
    );
    command.env("WMX_SESSION", &launch.name);
    command.env("ZMX_SESSION", &launch.name);
    if let Some(directory) = std::env::current_exe()?.parent() {
        command.env("PATH", session_path(directory, command.get_env("PATH")));
    }
    let mut reader = pair.master.try_clone_reader()?;
    let writer = pair.master.take_writer()?;
    let mut child = pair.slave.spawn_command(command)?;
    drop(pair.slave);
    let shell_pid = child
        .process_id()
        .context("PowerShell did not return a process id")?;
    let process = Arc::new(
        unsafe {
            std::os::windows::io::BorrowedHandle::borrow_raw(
                child
                    .as_raw_handle()
                    .context("Missing PowerShell process handle")?,
            )
        }
        .try_clone_to_owned()?,
    );
    // Dedicated ConPTY writer thread breaks the full-duplex ConPTY deadlock where a
    // blocked `writer.write_all` under `Mutex<Terminal>` prevents the reader thread
    // from draining ConPTY output.
    let (writer_tx, writer_rx) = sync_channel::<PtyWrite>(256);
    thread::spawn(move || {
        let mut writer = writer;
        while let Ok(job) = writer_rx.recv() {
            let result = writer.write_all(&job.bytes).and_then(|_| writer.flush());
            let failed = result.is_err();
            if let Some(reply) = job.reply {
                let _ = reply.send(result);
            }
            if failed {
                break;
            }
        }
    });
    let terminal = Arc::new(Mutex::new(Terminal {
        parser: vt100::Parser::new_with_callbacks(
            size.rows,
            size.cols,
            10_000,
            super::callbacks::TerminalCallbacks::default(),
        ),
        subscribers: BTreeMap::new(),
        display: super::display::DisplayPolicy::default(),
        title_subscribers: Vec::new(),
        titles: super::title_events::Coalescer::default(),
        master: pair.master,
        keyboard: Arc::new(AtomicU8::new(0)),
        chat_claims: BTreeMap::new(),
        next_chat_claim: 0,
        program_status: Default::default(),
        program_status_scanner: Default::default(),
        program_status_subscribers: Vec::new(),
        program_status_sent_generation: 0,
        program_status_last_emit: None,
        program_status_reporter: None,
        program_status_last_exit_check: Instant::now(),
        shell_pid,
    }));
    let mut secret = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut secret);
    let endpoint = Endpoint {
        protocol: 1,
        name: launch.name,
        port: listener.local_addr()?.port(),
        token: STANDARD.encode(secret),
        pid: std::process::id(),
        shell_pid,
    };
    let alive = Arc::new(AtomicBool::new(true));
    let wake = Arc::new((Mutex::new(0u64), Condvar::new()));
    let output_terminal = terminal.clone();
    let output_writer = writer_tx.clone();
    let output_alive = alive.clone();
    let output_wake = wake.clone();
    thread::spawn(move || {
        let mut buffer = [0u8; 16_384];
        while let Ok(count) = reader.read(&mut buffer) {
            if count == 0 {
                break;
            }
            let (should_wake, pending_writes) = {
                let mut state = output_terminal.lock().unwrap_or_else(|e| e.into_inner());
                let previous_title = state.parser.callbacks().title.clone();
                let previous_status_gen = state.program_status.generation;
                state.parser.process(&buffer[..count]);
                let mut pending_writes = Vec::new();
                scan_program_status(&mut state, &buffer[..count], &mut pending_writes);
                let title = state.parser.callbacks().title.clone();
                let title_changed = title != previous_title;
                if title_changed {
                    state.titles.observe(&title, Instant::now());
                }
                let status_changed = state.program_status.generation != previous_status_gen;
                let keyboard = state
                    .parser
                    .callbacks()
                    .keyboard_flags(state.parser.screen());
                state.keyboard.store(keyboard, Ordering::Release);
                let replies = std::mem::take(&mut state.parser.callbacks_mut().replies);
                if state.subscribers.is_empty() && !replies.is_empty() {
                    pending_writes.extend_from_slice(&replies);
                }
                // The daemon answered any OSC 7501 feature query above, so client
                // terminals must not see (and answer) it again.
                match super::program_status::strip_queries(&buffer[..count]) {
                    Some(stripped) => broadcast_output(&mut state, &stripped),
                    None => broadcast_output(&mut state, &buffer[..count]),
                }
                (title_changed || status_changed, pending_writes)
            };
            if !pending_writes.is_empty() {
                if let Err(TrySendError::Disconnected(_)) = output_writer.try_send(PtyWrite {
                    bytes: pending_writes,
                    reply: None,
                }) {
                    break;
                }
            }
            if should_wake {
                notify_wake(&output_wake);
            }
        }
        output_alive.store(false, Ordering::Release);
        notify_wake(&output_wake);
    });
    // The registry file is published only after ConPTY and its reader are ready.
    let temporary = endpoint_path.with_extension("new");
    fs::write(&temporary, serde_json::to_vec(&endpoint)?)?;
    if endpoint_path.exists() {
        fs::remove_file(&endpoint_path)?;
    }
    fs::rename(temporary, &endpoint_path)?;
    // CDXC:PlatformSupport 2026-12-14 WHY:
    // Non-blocking listener.accept() with thread::sleep(10ms) added a ~10.5 ms latency floor to
    // every IPC (ping, grid, history, list) and kept every idle wmx.exe waking at 100 Hz.
    // Accept on a dedicated blocking thread and sleep the maintenance loop on a Condvar until
    // title/program-status timers, output changes, kill, or a 1 s child-exit check wake it.
    let accepting = Arc::new(AtomicBool::new(true));
    let accept_flag = accepting.clone();
    let accept_terminal = terminal.clone();
    let accept_writer = writer_tx.clone();
    let accept_process = process.clone();
    let accept_endpoint = endpoint.clone();
    let accept_wake = wake.clone();
    let accept_thread = thread::spawn(move || {
        let mut workers: Vec<thread::JoinHandle<()>> = Vec::new();
        while accept_flag.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, _)) => {
                    if !accept_flag.load(Ordering::Acquire) {
                        drop(stream);
                        break;
                    }
                    workers.retain(|worker| !worker.is_finished());
                    if workers.len() >= 64 {
                        drop(stream);
                        continue;
                    }
                    let state = accept_terminal.clone();
                    let writer = accept_writer.clone();
                    let process = accept_process.clone();
                    let endpoint = accept_endpoint.clone();
                    let wake = accept_wake.clone();
                    workers.push(thread::spawn(move || {
                        let mut error_stream = stream.try_clone().ok();
                        if let Err(error) = serve(stream, state, writer, process, &endpoint, &wake)
                        {
                            if let Some(stream) = error_stream.as_mut() {
                                let _ = write_frame(stream, &json!({"error": error.to_string()}));
                            }
                        }
                    }));
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        workers
    });
    while alive.load(Ordering::Acquire) && child.try_wait()?.is_none() {
        let seen_seq = *wake.0.lock().unwrap_or_else(|e| e.into_inner());
        let wait_for = {
            let mut state = terminal.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            if let Some(title) = state.titles.take_due(now) {
                state
                    .title_subscribers
                    .retain(|client| client.try_send(title.clone()).is_ok());
            }
            flush_program_status(&mut state);
            next_maintenance_wait(&state, now)
        };
        if !alive.load(Ordering::Acquire) {
            break;
        }
        let guard = wake.0.lock().unwrap_or_else(|e| e.into_inner());
        if *guard == seen_seq {
            let _ = wake.1.wait_timeout(guard, wait_for);
        }
    }
    accepting.store(false, Ordering::Release);
    let _ = TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], endpoint.port)),
        Duration::from_millis(200),
    );
    let workers = accept_thread.join().unwrap_or_default();
    {
        let mut state = terminal.lock().unwrap_or_else(|error| error.into_inner());
        state.subscribers.clear();
        state.title_subscribers.clear();
        state.program_status_subscribers.clear();
        state.chat_claims.clear();
    }
    drop(writer_tx);
    for worker in workers {
        let _ = worker.join();
    }
    let _ = fs::remove_file(&endpoint_path);
    drop(lock);
    let _ = fs::remove_file(endpoint_path.with_extension("lock"));
    Ok(())
}

fn notify_wake(wake: &(Mutex<u64>, Condvar)) {
    let mut seq = wake.0.lock().unwrap_or_else(|e| e.into_inner());
    *seq = seq.wrapping_add(1);
    wake.1.notify_all();
}

fn next_maintenance_wait(state: &Terminal, now: Instant) -> Duration {
    let mut wait = Duration::from_secs(1);
    if let Some(title_due) = state.titles.next_due(now) {
        wait = wait.min(title_due);
    }
    if state.program_status.generation != state.program_status_sent_generation {
        let status_due = state
            .program_status_last_emit
            .map_or(Duration::ZERO, |last| {
                PROGRAM_STATUS_MIN_INTERVAL.saturating_sub(now.saturating_duration_since(last))
            });
        wait = wait.min(status_due);
    } else if state.program_status_reporter.is_some() {
        let exit_due = Duration::from_secs(1)
            .saturating_sub(now.saturating_duration_since(state.program_status_last_exit_check));
        wait = wait.min(exit_due);
    }
    wait.max(Duration::from_millis(1))
}

fn send_pty_input(writer: &SyncSender<PtyWrite>, bytes: Vec<u8>) -> Result<()> {
    let (reply_tx, reply_rx) = sync_channel(1);
    let mut job = PtyWrite {
        bytes,
        reply: Some(reply_tx),
    };
    let deadline = Instant::now() + PTY_WRITE_TIMEOUT;
    loop {
        match writer.try_send(job) {
            Ok(()) => break,
            Err(TrySendError::Disconnected(_)) => {
                bail!("Terminal writer closed");
            }
            Err(TrySendError::Full(returned)) => {
                if Instant::now() >= deadline {
                    bail!("Timed out queuing input to terminal");
                }
                job = returned;
                thread::sleep(Duration::from_millis(5));
            }
        }
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    match reply_rx.recv_timeout(remaining) {
        Ok(result) => Ok(result?),
        Err(RecvTimeoutError::Timeout) => bail!("Timed out writing to terminal"),
        Err(RecvTimeoutError::Disconnected) => bail!("Terminal writer closed"),
    }
}

fn serve(
    mut stream: TcpStream,
    terminal: Arc<Mutex<Terminal>>,
    writer: SyncSender<PtyWrite>,
    process: Arc<std::os::windows::io::OwnedHandle>,
    endpoint: &Endpoint,
    wake: &(Mutex<u64>, Condvar),
) -> Result<()> {
    // Winsock inherits the listener's nonblocking mode. A client may connect
    // before it writes its first frame, so restore blocking reads with a deadline.
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    stream.set_nodelay(true)?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let request: Request = read_frame(&mut reader)?;
    if request.token.len() != endpoint.token.len()
        || !bool::from(request.token.as_bytes().ct_eq(endpoint.token.as_bytes()))
    {
        bail!("Session authentication failed");
    }
    if request.operation == "watch-title" {
        let (tx, rx) = sync_channel(64);
        let initial_title = {
            let mut state = terminal.lock().unwrap_or_else(|e| e.into_inner());
            let title = state.titles.last_emitted().map(str::to_string);
            state.title_subscribers.push(tx);
            title
        };
        if let Some(title) = initial_title {
            write_frame(&mut stream, &json!({"title": title}))?;
        }
        stream.set_read_timeout(Some(Duration::from_millis(1)))?;
        loop {
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(title) => write_frame(&mut stream, &json!({"title": title}))?,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => match stream.peek(&mut [0u8; 1])
                {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(error) => return Err(error.into()),
                },
            }
        }
        return Ok(());
    }
    if request.operation == "watch-program-status" {
        let (tx, rx) = sync_channel::<Value>(64);
        let initial_status = {
            let mut state = terminal.lock().unwrap_or_else(|e| e.into_inner());
            let snapshot = state.program_status.to_json();
            state.program_status_subscribers.push(tx);
            snapshot
        };
        write_frame(&mut stream, &json!({"programStatus": initial_status}))?;
        stream.set_read_timeout(Some(Duration::from_millis(1)))?;
        loop {
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(snapshot) => write_frame(&mut stream, &json!({"programStatus": snapshot}))?,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => match stream.peek(&mut [0u8; 1])
                {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(error) => return Err(error.into()),
                },
            }
        }
        return Ok(());
    }
    if request.operation == "chat-claim" {
        let (tx, rx) = sync_channel::<()>(1);
        let claim_id;
        {
            let mut state = terminal.lock().unwrap_or_else(|e| e.into_inner());
            state.next_chat_claim += 1;
            claim_id = CHAT_CLAIM_ID_BASE + state.next_chat_claim;
            let rows = state.parser.screen().size().0;
            state.display.claim_chat(claim_id, rows);
            state.chat_claims.insert(claim_id, tx);
            state.elect_grid()?;
        }
        let _claim = ChatClaim {
            terminal: terminal.clone(),
            claim_id,
        };
        write_frame(&mut stream, &json!({"ok": true}))?;
        stream.set_read_timeout(Some(Duration::from_millis(1)))?;
        // Held until the holder closes the connection or the session ends.
        loop {
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    match stream.peek(&mut [0u8; 1]) {
                        Ok(_) => break,
                        Err(error)
                            if matches!(
                                error.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            ) => {}
                        Err(_) => break,
                    }
                }
            }
        }
        return Ok(());
    }
    if request.operation == "attach" {
        let (tx, rx) = sync_channel(256);
        let client_id = request
            .data
            .get("clientId")
            .and_then(Value::as_u64)
            .unwrap_or_else(rand::random);
        let (screen, title, keyboard) = {
            let mut state = terminal.lock().unwrap_or_else(|e| e.into_inner());
            if state.subscribers.contains_key(&client_id) {
                bail!("Duplicate client id");
            }
            let (current_rows, current_cols) = state.parser.screen().size();
            let rows = dimension(&request.data, "rows").unwrap_or(current_rows);
            let cols = dimension(&request.data, "cols").unwrap_or(current_cols);
            let prompt_editor = request
                .data
                .get("promptEditor")
                .and_then(Value::as_str)
                .filter(|value| matches!(*value, "monaco" | "code-server"))
                .map(str::to_string);
            state.display.attach(client_id, rows, cols, prompt_editor);
            state.elect_grid()?;
            let screen = state.parser.screen().clone();
            let title = state.parser.callbacks().title.clone();
            let keyboard = state.keyboard.clone();
            state.subscribers.insert(client_id, tx);
            (screen, title, keyboard)
        };
        let _attachment = Attachment {
            terminal: terminal.clone(),
            client_id,
        };
        let snapshot = format_scrollback_snapshot(screen, &title);
        write_frame(
            &mut stream,
            &json!({"output": STANDARD.encode(snapshot), "keyboard": keyboard.load(Ordering::Acquire)}),
        )?;
        stream.set_read_timeout(Some(Duration::from_millis(1)))?;
        loop {
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(output) => write_frame(
                    &mut stream,
                    &json!({"output": STANDARD.encode(output), "keyboard": keyboard.load(Ordering::Acquire)}),
                )?,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    // Reopening an idle terminal must release the previous attachment even when the shell produces no output.
                    match stream.peek(&mut [0u8; 1]) {
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(error)
                            if matches!(
                                error.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            ) => {}
                        Err(error) => return Err(error.into()),
                    }
                }
            }
        }
        return Ok(());
    }
    if request.operation == "kill" {
        // CDXC:PlatformSupport 2026-09-14 WHY:
        // portable-pty 0.9's cloned Windows killer treats successful TerminateProcess as an error.
        // Use the owned process handle and the Win32 success convention so sleep receives its acknowledgement.
        // Terminate outside `Mutex<Terminal>` so `wmx kill` never blocks behind terminal work.
        use std::os::windows::io::AsRawHandle;
        if unsafe {
            windows_sys::Win32::System::Threading::TerminateProcess(process.as_raw_handle(), 1)
        } == 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        notify_wake(wake);
        return write_frame(&mut stream, &json!({"ok": true}));
    }
    if request.operation == "input" {
        let bytes = STANDARD.decode(
            request
                .data
                .as_str()
                .or_else(|| request.data.get("bytes").and_then(Value::as_str))
                .context("Missing input")?,
        )?;
        {
            let mut state = terminal.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(id) = request.data.get("clientId").and_then(Value::as_u64) {
                state.display.input(id);
                state.elect_grid()?;
            }
            state.program_status.note_input(&bytes);
        }
        send_pty_input(&writer, bytes)?;
        return write_frame(&mut stream, &json!({"ok": true}));
    }
    if request.operation == "history" {
        let vt = request.data.get("vt").and_then(Value::as_bool) == Some(true);
        let scrollback = request
            .data
            .get("scrollback")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .min(10_000) as usize;
        let screen = {
            let state = terminal.lock().unwrap_or_else(|e| e.into_inner());
            state.parser.screen().clone()
        };
        let bytes = super::history::capture(screen, scrollback, vt);
        let response = if vt {
            json!({"output": STANDARD.encode(bytes)})
        } else {
            json!({"text": String::from_utf8_lossy(&bytes)})
        };
        return write_frame(&mut stream, &response);
    }
    let response = {
        let mut state = terminal.lock().unwrap_or_else(|e| e.into_inner());
        match request.operation.as_str() {
            "ping" => {
                json!({"pid": endpoint.pid, "shellPid": endpoint.shell_pid, "name": endpoint.name,
                    "capabilities": ["client-visibility", "refresh", "detach", "keyboard-flags", "chat-claim", "program-status"], "wire_generation": WIRE_GENERATION,
                    "keyboard": state.keyboard.load(Ordering::Acquire)})
            }
            "refresh-if-stale" => {
                let rows = dimension(&request.data, "rows")?;
                let cols = dimension(&request.data, "cols")?;
                let applied = state.parser.screen().size() != (rows, cols);
                if applied {
                    state.resize(rows, cols)?;
                }
                json!({"applied": applied})
            }
            "resize" => {
                let rows = dimension(&request.data, "rows")?;
                let cols = dimension(&request.data, "cols")?;
                if let Some(id) = request.data.get("clientId").and_then(Value::as_u64) {
                    state.display.resize(id, rows, cols);
                    state.elect_grid()?;
                } else {
                    state.resize(rows, cols)?;
                }
                json!({"ok": true})
            }
            "visibility" => {
                let id = request
                    .data
                    .get("clientId")
                    .and_then(Value::as_u64)
                    .context("Missing client id")?;
                let visibility = request
                    .data
                    .get("state")
                    .and_then(Value::as_str)
                    .and_then(super::display::Visibility::parse)
                    .context("Invalid visibility")?;
                let rows = dimension(&request.data, "rows")?;
                let cols = dimension(&request.data, "cols")?;
                state.display.visibility(id, visibility, rows, cols);
                state.elect_grid()?;
                json!({"ok": true})
            }
            "refresh" => {
                let bytes = synchronized_screen(state.parser.screen());
                if let Some(id) = request.data.get("clientId").and_then(Value::as_u64) {
                    if let Some(client) = state.subscribers.get(&id) {
                        let _ = client.try_send(bytes);
                    }
                } else {
                    state
                        .subscribers
                        .retain(|_, client| client.try_send(bytes.clone()).is_ok());
                }
                json!({"ok": true})
            }
            "detach" => {
                state.subscribers.clear();
                state.display.detach_terminals();
                json!({"ok": true})
            }
            "prompt-editor-capability" => json!({"capability": state.display.prompt_editor()}),
            "grid" => {
                let (rows, cols) = state.parser.screen().size();
                state.display.snapshot(rows, cols)
            }
            _ => bail!("Unknown native session operation"),
        }
    };
    write_frame(&mut stream, &response)
}

/// CDXC:PlatformSupport 2026-09-28 WHY:
/// A new session must see tools installed after gxserver started, as a new Windows Terminal tab does. `CommandBuilder` already reads the current Machine;User `Path` from the registry; replacing it with this daemon's inherited PATH (a copy of gxserver's startup snapshot) left `claude` and `codex` "not recognized" in every new terminal until the app and background service were restarted. Keep the registry value first, then the entries only the parent process had.
fn session_path(
    wmx_directory: &std::path::Path,
    registry_path: Option<&std::ffi::OsStr>,
) -> std::ffi::OsString {
    let mut paths = vec![wmx_directory.to_path_buf()];
    let inherited = std::env::var_os("PATH");
    for value in [registry_path, inherited.as_deref()].into_iter().flatten() {
        for entry in std::env::split_paths(value) {
            let key = path_key(&entry);
            if !key.is_empty() && !paths.iter().any(|known| path_key(known) == key) {
                paths.push(entry);
            }
        }
    }
    std::env::join_paths(paths).unwrap_or_else(|_| inherited.unwrap_or_default())
}

fn path_key(path: &std::path::Path) -> String {
    path.to_string_lossy()
        .trim()
        .trim_end_matches(['\\', '/'])
        .to_lowercase()
}

fn dimension(data: &Value, key: &str) -> Result<u16> {
    data.get(key)
        .and_then(Value::as_u64)
        .filter(|value| (1..=2000).contains(value))
        .map(|value| value as u16)
        .with_context(|| format!("Invalid terminal {key}"))
}

/// Feed ConPTY output to the OSC 7501 scanner: store reports, queue any
/// feature-query replies for the writer thread (always, unlike device queries:
/// an attached client terminal does not know the protocol), and apply the
/// prompt-start and reset lifetimes.
fn scan_program_status(state: &mut Terminal, output: &[u8], pending_writes: &mut Vec<u8>) {
    use super::program_status::{parse_body, query_reply, Body, Event};
    let mut events = Vec::new();
    state.program_status_scanner.feed(output, &mut events);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0);
    for event in events {
        match event {
            Event::ProgramStatus { body: None, .. } => {}
            Event::ProgramStatus {
                body: Some(body),
                sequence_len,
                terminator,
            } => match parse_body(&body, sequence_len) {
                Body::Query => {
                    pending_writes.extend_from_slice(query_reply(terminator));
                }
                Body::Report(report) => {
                    state.program_status.apply(report, now_ms);
                    if state.program_status_reporter.is_none() {
                        state.program_status_reporter =
                            Some(super::process_snapshot::children(state.shell_pid));
                    }
                }
                Body::Ignored => {}
            },
            // CDXC:SessionStatus 2026-10-17 WHY: the spec has the shell emit OSC 133, so a mark written while the program that reported still runs is that program's own output (Pi 1.3 frames every message it draws in OSC 133 zones) and ends none of its records; the shell's prompt after the program exits still does.
            // SEE-ALSO: .dependencies/zmx/src/program_status.zig `onPromptStart`.
            Event::PromptStart => {
                let reporter_running =
                    state
                        .program_status_reporter
                        .as_ref()
                        .is_some_and(|reporter| {
                            reporter
                                .iter()
                                .any(|stamp| super::process_snapshot::is_alive(*stamp))
                        });
                if !reporter_running {
                    state.program_status.on_prompt_start();
                }
            }
            Event::FullReset => state.program_status.on_full_reset(),
        }
    }
}

/// Send a snapshot to `watch-program-status` streams when the records changed
/// and the minimum interval passed.
///
/// CDXC:SessionStatus 2026-10-15 DECISION:
/// User: "fix that": under Auto a session must not stay on program status after the program that reported exits. Windows has no process groups, so the reporter is the shell's child processes at the first report; once none of them runs the session stops counting as reporting (its done and error records stay), and the next report captures the new program.
/// SEE-ALSO: .dependencies/zmx/src/program_status.zig `dropExitedReporter` (the process-group twin).
fn flush_program_status(state: &mut Terminal) {
    if state.program_status_last_exit_check.elapsed() >= Duration::from_secs(1) {
        state.program_status_last_exit_check = Instant::now();
        let exited = state
            .program_status_reporter
            .as_ref()
            .is_some_and(|reporter| {
                !reporter.is_empty()
                    && !reporter
                        .iter()
                        .any(|stamp| super::process_snapshot::is_alive(*stamp))
            });
        if exited {
            state.program_status_reporter = None;
            state.program_status.end_reporting();
        }
    }
    if state.program_status.generation == state.program_status_sent_generation {
        return;
    }
    if state
        .program_status_last_emit
        .is_some_and(|last| last.elapsed() < PROGRAM_STATUS_MIN_INTERVAL)
    {
        return;
    }
    let snapshot = state.program_status.to_json();
    state
        .program_status_subscribers
        .retain(|client| client.try_send(snapshot.clone()).is_ok());
    state.program_status_sent_generation = state.program_status.generation;
    state.program_status_last_emit = Some(Instant::now());
}

/// CDXC:Terminal 2026-09-22 WHY:
/// Screen diffs discard scrollback and terminal controls unknown to vt100. Like zmx, forward original PTY output to attached clients and answer device queries only when no client can answer them.
fn broadcast_output(state: &mut Terminal, output: &[u8]) {
    state
        .subscribers
        .retain(|_, client| client.try_send(output.to_vec()).is_ok());
}

/// CDXC:Zmx 2026-09-25 WHY:
/// A repaint of the visible screen (a resize or `refresh`) is wrapped in its own synchronized-output pair (DECSET 2026), so a terminal that honors the mode paints the finished screen once instead of the states in between when the bytes arrive over several reads. The pair closes inside the same message; terminals that ignore the private mode are unaffected. The attach snapshot with scrollback is left as it is, like zmx's.
/// SEE-ALSO: .dependencies/zmx/src/util.zig `serializeVisibleTerminalState` wraps its refresh the same way.
fn synchronized_screen(screen: &vt100::Screen) -> Vec<u8> {
    let mut output = b"\x1b[?2026h".to_vec();
    output.extend_from_slice(&screen.state_formatted());
    output.extend_from_slice(b"\x1b[?2026l");
    output
}

fn append_title(output: &mut Vec<u8>, title: &str) {
    if !title.is_empty() {
        output.extend_from_slice(b"\x1b]2;");
        output.extend_from_slice(title.as_bytes());
        output.push(7);
    }
}

fn format_scrollback_snapshot(screen: vt100::Screen, title: &str) -> Vec<u8> {
    let mut output = super::history::snapshot(screen);
    append_title(&mut output, title);
    output
}

impl Terminal {
    fn visible_snapshot(&self) -> Vec<u8> {
        let mut output = synchronized_screen(self.parser.screen());
        append_title(&mut output, &self.parser.callbacks().title);
        output
    }

    fn resize(&mut self, rows: u16, cols: u16) -> Result<()> {
        if self.parser.screen().size() == (rows, cols) {
            return Ok(());
        }
        self.master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        self.parser.screen_mut().set_size(rows, cols);
        let snapshot = self.visible_snapshot();
        self.subscribers
            .retain(|_, client| client.try_send(snapshot.clone()).is_ok());
        Ok(())
    }
    fn elect_grid(&mut self) -> Result<()> {
        let (rows, cols) = self.display.grid(self.parser.screen().size());
        self.resize(rows, cols)
    }
}

struct Attachment {
    terminal: Arc<Mutex<Terminal>>,
    client_id: u64,
}
impl Drop for Attachment {
    fn drop(&mut self) {
        let mut state = self
            .terminal
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.subscribers.remove(&self.client_id);
        state.display.remove(self.client_id);
        let _ = state.elect_grid();
    }
}

/// Chat-claim ids live above every attach client id (random `u32`s or a caller's own).
const CHAT_CLAIM_ID_BASE: u64 = 1 << 62;

struct ChatClaim {
    terminal: Arc<Mutex<Terminal>>,
    claim_id: u64,
}
impl Drop for ChatClaim {
    /// Dropping a chat claim never narrows an unattended grid (`DisplayPolicy::grid`).
    fn drop(&mut self) {
        let mut state = self
            .terminal
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.chat_claims.remove(&self.claim_id);
        state.display.remove(self.claim_id);
        let _ = state.elect_grid();
    }
}
