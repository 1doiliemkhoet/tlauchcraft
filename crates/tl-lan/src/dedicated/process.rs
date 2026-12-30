use super::console::{is_out_of_memory, is_server_ready, OutputStream, ProcessState, ServerEvent};
use super::error::DedicatedServerError;
use std::{
    ffi::OsString,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
        Arc, Condvar, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

type Shared = Arc<(Mutex<Inner>, Condvar)>;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
fn combined_creation_flags(existing: u32) -> u32 {
    existing | CREATE_NO_WINDOW
}

struct Inner {
    state: ProcessState,
    child: Option<Arc<Mutex<Child>>>,
    stdin: Option<ChildStdin>,
    auto_restart: bool,
    stop_timeout: Duration,
    forced_stop: bool,
}

#[derive(Debug, Clone)]
pub struct ProcessOptions {
    pub ready_timeout: Duration,
    pub stop_timeout: Duration,
    pub auto_restart: bool,
    pub environment: Vec<(OsString, OsString)>,
}

impl Default for ProcessOptions {
    fn default() -> Self {
        Self {
            ready_timeout: Duration::from_secs(360),
            stop_timeout: Duration::from_secs(120),
            auto_restart: false,
            environment: Vec::new(),
        }
    }
}

#[derive(Debug)]
pub enum ProcessError {
    AlreadyRunning,
    NotRunning,
    InvalidState(ProcessState),
    InvalidCommand(String),
    StopCommandRequiresGracefulStop,
    Spawn(String),
    Io(String),
    ReadyTimeout,
    StopTimeout,
    AutoRestartUnsupported,
    InvalidTransition {
        from: ProcessState,
        to: ProcessState,
    },
}

impl std::fmt::Display for ProcessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyRunning => f.write_str("dedicated server is already starting or running"),
            Self::NotRunning => f.write_str("dedicated server has no running process"),
            Self::InvalidState(state) => write!(f, "console commands require Running state; current state is {state}"),
            Self::InvalidCommand(reason) => write!(f, "invalid console command: {reason}"),
            Self::StopCommandRequiresGracefulStop => f.write_str("use stop_gracefully() to stop the dedicated server and preserve the process state machine"),
            Self::Spawn(v) => write!(f, "failed to spawn dedicated server: {v}"),
            Self::Io(v) => write!(f, "dedicated server process I/O failed: {v}"),
            Self::ReadyTimeout => f.write_str("server did not report ready before timeout"),
            Self::StopTimeout => {
                f.write_str("server did not stop before timeout and was force-killed")
            }
            Self::AutoRestartUnsupported => {
                f.write_str("automatic restart is disabled in this milestone")
            }
            Self::InvalidTransition { from, to } => {
                write!(f, "invalid process state transition: {from} -> {to}")
            }
        }
    }
}
impl std::error::Error for ProcessError {}

/// Rejects console input that could terminate the server outside the lifecycle manager.
pub fn validate_console_command(command: &str) -> Result<(), ProcessError> {
    if command.trim().is_empty() {
        return Err(ProcessError::InvalidCommand(
            "command must not be empty".into(),
        ));
    }
    if command.len() > 512 {
        return Err(ProcessError::InvalidCommand(
            "command exceeds 512 UTF-8 bytes".into(),
        ));
    }
    if command.chars().any(char::is_control) {
        return Err(ProcessError::InvalidCommand(
            "command must not contain control characters, CR, LF or NUL".into(),
        ));
    }
    let normalized = command.trim().trim_start_matches('/').trim();
    let tokens: Vec<&str> = normalized.split_whitespace().collect();
    let is_stop = |token: &str| {
        let token = token.trim_start_matches('/');
        token.eq_ignore_ascii_case("stop") || token.eq_ignore_ascii_case("minecraft:stop")
    };
    let direct_stop = tokens.first().is_some_and(|token| is_stop(token));
    let execute_stop = tokens.iter().enumerate().any(|(index, token)| {
        token.eq_ignore_ascii_case("run") && tokens.get(index + 1).is_some_and(|next| is_stop(next))
    });
    if direct_stop || execute_stop {
        return Err(ProcessError::StopCommandRequiresGracefulStop);
    }
    Ok(())
}

pub struct DedicatedServerManager {
    shared: Shared,
    events: Mutex<Receiver<ServerEvent>>,
    events_tx: Sender<ServerEvent>,
}

impl Default for DedicatedServerManager {
    fn default() -> Self {
        Self::new()
    }
}

impl DedicatedServerManager {
    pub fn new() -> Self {
        let (events_tx, events) = mpsc::channel();
        Self {
            shared: Arc::new((
                Mutex::new(Inner {
                    state: ProcessState::Stopped,
                    child: None,
                    stdin: None,
                    auto_restart: false,
                    stop_timeout: Duration::from_secs(120),
                    forced_stop: false,
                }),
                Condvar::new(),
            )),
            events: Mutex::new(events),
            events_tx,
        }
    }

    pub fn state(&self) -> ProcessState {
        self.shared.0.lock().expect("process state poisoned").state
    }

    #[cfg(test)]
    pub(crate) fn simulate_running_for_test(&mut self) {
        self.shared.0.lock().expect("process state poisoned").state = ProcessState::Running;
    }

    pub fn auto_restart(&self) -> bool {
        self.shared
            .0
            .lock()
            .expect("process state poisoned")
            .auto_restart
    }

    pub fn try_event(&self) -> Option<ServerEvent> {
        self.events.lock().ok()?.try_recv().ok()
    }

    /// Drains at most max queued events without holding the process-state lock.
    pub fn drain_events(&self, max: usize) -> Vec<ServerEvent> {
        let Ok(receiver) = self.events.lock() else {
            return Vec::new();
        };
        receiver.try_iter().take(max).collect()
    }

    /// Holds the process-state mutex for the complete filesystem operation. This prevents
    /// a concurrent start from racing a player rename, backup or restore.
    pub fn with_stopped<T>(
        &self,
        busy_error: DedicatedServerError,
        operation: impl FnOnce() -> Result<T, DedicatedServerError>,
    ) -> Result<T, DedicatedServerError> {
        let inner = self.shared.0.lock().map_err(|_| {
            DedicatedServerError::InvalidConfiguration("process state lock poisoned".into())
        })?;
        if inner.state != ProcessState::Stopped {
            return Err(busy_error);
        }
        operation()
    }

    /// Starts the child and supervisor without waiting for the server-ready log line.
    /// The manager remains in Starting until the supervisor observes readiness.
    pub fn start_nonblocking(
        &self,
        executable: &Path,
        args: &[String],
        working_directory: &Path,
        options: ProcessOptions,
    ) -> Result<(), ProcessError> {
        if options.auto_restart {
            return Err(ProcessError::AutoRestartUnsupported);
        }
        {
            let mut inner = self
                .shared
                .0
                .lock()
                .map_err(|_| ProcessError::Io("process state lock poisoned".into()))?;
            if inner.state != ProcessState::Stopped {
                return Err(ProcessError::AlreadyRunning);
            }
            transition(&mut inner, ProcessState::Starting, &self.events_tx)?;
            inner.auto_restart = false;
            inner.stop_timeout = options.stop_timeout;
            inner.forced_stop = false;
        }

        let mut command = Command::new(executable);
        command
            .envs(options.environment.iter().cloned())
            .args(args)
            .current_dir(working_directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(combined_creation_flags(0));
        }
        let mut process = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                let mut inner = self
                    .shared
                    .0
                    .lock()
                    .map_err(|_| ProcessError::Io("process state lock poisoned".into()))?;
                let _ = transition(&mut inner, ProcessState::Stopped, &self.events_tx);
                self.shared.1.notify_all();
                return Err(ProcessError::Spawn(error.to_string()));
            }
        };
        let stdin = process.stdin.take();
        let stdout = process.stdout.take();
        let stderr = process.stderr.take();
        let child = Arc::new(Mutex::new(process));
        {
            let mut inner = self
                .shared
                .0
                .lock()
                .map_err(|_| ProcessError::Io("process state lock poisoned".into()))?;
            inner.child = Some(child.clone());
            inner.stdin = stdin;
        }
        let (line_tx, line_rx) = mpsc::channel::<(OutputStream, String)>();
        if let Some(stdout) = stdout {
            spawn_reader(stdout, OutputStream::Stdout, line_tx.clone());
        }
        if let Some(stderr) = stderr {
            spawn_reader(stderr, OutputStream::Stderr, line_tx.clone());
        }
        drop(line_tx);
        let shared = self.shared.clone();
        let event_tx = self.events_tx.clone();
        let supervisor_child = child.clone();
        if let Err(error) = thread::Builder::new()
            .name("tl-dedicated-server-supervisor".into())
            .spawn(move || supervise(shared, supervisor_child, line_rx, event_tx))
        {
            if let Ok(mut child) = child.lock() {
                let _ = child.kill();
            }
            if let Ok(mut inner) = self.shared.0.lock() {
                inner.stdin = None;
                inner.child = None;
                let _ = transition(&mut inner, ProcessState::Stopped, &self.events_tx);
                self.shared.1.notify_all();
            }
            return Err(ProcessError::Spawn(error.to_string()));
        }
        Ok(())
    }

    pub fn stop_gracefully_shared(&self) -> Result<(), ProcessError> {
        self.stop_gracefully()
    }

    pub fn send_command_shared(&self, command: &str) -> Result<(), ProcessError> {
        self.send_command(command)
    }

    pub fn acknowledge_crash_as_stopped_shared(&self) -> Result<(), ProcessError> {
        self.acknowledge_crash_as_stopped()
    }

    pub fn start(
        &mut self,
        executable: &Path,
        args: &[String],
        working_directory: &Path,
        options: ProcessOptions,
    ) -> Result<(), ProcessError> {
        if options.auto_restart {
            return Err(ProcessError::AutoRestartUnsupported);
        }
        {
            let mut inner = self.shared.0.lock().expect("process state poisoned");
            if !matches!(inner.state, ProcessState::Stopped) {
                return Err(ProcessError::AlreadyRunning);
            }
            transition(&mut inner, ProcessState::Starting, &self.events_tx)?;
            inner.auto_restart = false;
            inner.stop_timeout = options.stop_timeout;
            inner.forced_stop = false;
        }

        let mut command = Command::new(executable);
        command
            .envs(options.environment.iter().cloned())
            .args(args)
            .current_dir(working_directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(combined_creation_flags(0));
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                let mut inner = self.shared.0.lock().expect("process state poisoned");
                let _ = transition(&mut inner, ProcessState::Stopped, &self.events_tx);
                return Err(ProcessError::Spawn(error.to_string()));
            }
        };
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let child = Arc::new(Mutex::new(child));
        {
            let mut inner = self.shared.0.lock().expect("process state poisoned");
            inner.child = Some(child.clone());
            inner.stdin = stdin;
        }

        let (line_tx, line_rx) = mpsc::channel::<(OutputStream, String)>();
        if let Some(stdout) = stdout {
            spawn_reader(stdout, OutputStream::Stdout, line_tx.clone());
        }
        if let Some(stderr) = stderr {
            spawn_reader(stderr, OutputStream::Stderr, line_tx.clone());
        }
        drop(line_tx);

        let shared = self.shared.clone();
        let event_tx = self.events_tx.clone();
        thread::Builder::new()
            .name("tl-dedicated-server-supervisor".into())
            .spawn(move || supervise(shared, child, line_rx, event_tx))
            .map_err(|error| ProcessError::Spawn(error.to_string()))?;

        let deadline = Instant::now() + options.ready_timeout;
        let (lock, changed) = &*self.shared;
        let mut inner = lock.lock().expect("process state poisoned");
        loop {
            match inner.state {
                ProcessState::Running => return Ok(()),
                ProcessState::Crashed | ProcessState::OomDetected | ProcessState::Stopped => {
                    return Err(ProcessError::NotRunning)
                }
                _ => {}
            }
            let now = Instant::now();
            if now >= deadline {
                drop(inner);
                let _ = self.stop(Duration::from_secs(2));
                return Err(ProcessError::ReadyTimeout);
            }
            let (next, _) = changed
                .wait_timeout(inner, deadline.saturating_duration_since(now))
                .expect("process state poisoned");
            inner = next;
        }
    }

    /// Sends one validated console command while the supervised process is Running.
    /// The stop command is intentionally reserved for stop_gracefully.
    pub fn send_command(&self, command: &str) -> Result<(), ProcessError> {
        validate_console_command(command)?;
        let mut inner = self
            .shared
            .0
            .lock()
            .map_err(|_| ProcessError::Io("process state lock poisoned".into()))?;
        if inner.state != ProcessState::Running {
            return Err(ProcessError::InvalidState(inner.state));
        }
        let stdin = inner.stdin.as_mut().ok_or(ProcessError::NotRunning)?;
        stdin
            .write_all(command.as_bytes())
            .and_then(|_| stdin.write_all(b"\n"))
            .and_then(|_| stdin.flush())
            .map_err(|error| ProcessError::Io(error.to_string()))
    }

    /// Sends `stop\n`; default timeout is 120 seconds, then the process is force-killed.
    pub fn stop_gracefully(&self) -> Result<(), ProcessError> {
        let timeout = self
            .shared
            .0
            .lock()
            .expect("process state poisoned")
            .stop_timeout;
        self.stop(timeout)
    }

    pub fn stop(&self, timeout: Duration) -> Result<(), ProcessError> {
        let child = {
            let mut inner = self.shared.0.lock().expect("process state poisoned");
            match inner.state {
                ProcessState::Stopped => return Ok(()),
                ProcessState::Crashed | ProcessState::OomDetected => {
                    return Err(ProcessError::NotRunning)
                }
                ProcessState::Starting | ProcessState::Running => {
                    transition(&mut inner, ProcessState::Stopping, &self.events_tx)?;
                }
                ProcessState::Stopping => {}
            }
            if let Some(mut stdin) = inner.stdin.take() {
                stdin
                    .write_all(b"stop\n")
                    .and_then(|_| stdin.flush())
                    .map_err(|error| ProcessError::Io(error.to_string()))?;
            }
            inner.child.clone().ok_or(ProcessError::NotRunning)?
        };

        let deadline = Instant::now() + timeout;
        let (lock, changed) = &*self.shared;
        let mut inner = lock.lock().expect("process state poisoned");
        while inner.state == ProcessState::Stopping {
            let now = Instant::now();
            if now >= deadline {
                inner.forced_stop = true;
                drop(inner);
                if let Ok(mut process) = child.lock() {
                    let _ = process.kill();
                }
                let forced_deadline = Instant::now() + Duration::from_secs(10);
                let mut guard = lock.lock().expect("process state poisoned");
                while !matches!(
                    guard.state,
                    ProcessState::Stopped | ProcessState::Crashed | ProcessState::OomDetected
                ) && Instant::now() < forced_deadline
                {
                    let (next, _) = changed
                        .wait_timeout(guard, Duration::from_millis(100))
                        .expect("process state poisoned");
                    guard = next;
                }
                return Err(ProcessError::StopTimeout);
            }
            let (next, _) = changed
                .wait_timeout(inner, deadline.saturating_duration_since(now))
                .expect("process state poisoned");
            inner = next;
        }
        if inner.state == ProcessState::Stopped {
            Ok(())
        } else {
            Err(ProcessError::NotRunning)
        }
    }

    pub fn acknowledge_crash_as_stopped(&self) -> Result<(), ProcessError> {
        let mut inner = self.shared.0.lock().expect("process state poisoned");
        if !matches!(
            inner.state,
            ProcessState::Crashed | ProcessState::OomDetected
        ) {
            return Err(ProcessError::NotRunning);
        }
        if let Some(child) = &inner.child {
            if child
                .lock()
                .map_err(|_| ProcessError::Io("child lock poisoned".into()))?
                .try_wait()
                .map_err(|error| ProcessError::Io(error.to_string()))?
                .is_none()
            {
                return Err(ProcessError::NotRunning);
            }
        }
        inner.child = None;
        transition(&mut inner, ProcessState::Stopped, &self.events_tx)
    }
}

fn transition(
    inner: &mut Inner,
    to: ProcessState,
    events: &Sender<ServerEvent>,
) -> Result<(), ProcessError> {
    let from = inner.state;
    let valid = matches!(
        (from, to),
        (ProcessState::Stopped, ProcessState::Starting)
            | (ProcessState::Starting, ProcessState::Running)
            | (ProcessState::Starting, ProcessState::Stopping)
            | (ProcessState::Starting, ProcessState::OomDetected)
            | (ProcessState::Starting, ProcessState::Crashed)
            | (ProcessState::Starting, ProcessState::Stopped)
            | (ProcessState::Running, ProcessState::Stopping)
            | (ProcessState::Running, ProcessState::Crashed)
            | (ProcessState::Running, ProcessState::OomDetected)
            | (ProcessState::Stopping, ProcessState::Stopped)
            | (ProcessState::Stopping, ProcessState::Crashed)
            | (ProcessState::Stopping, ProcessState::OomDetected)
            | (ProcessState::Crashed, ProcessState::Stopped)
            | (ProcessState::OomDetected, ProcessState::Stopped)
    );
    if !valid {
        return Err(ProcessError::InvalidTransition { from, to });
    }
    inner.state = to;
    let _ = events.send(ServerEvent::StateChanged { from, to });
    Ok(())
}

fn spawn_reader<R: std::io::Read + Send + 'static>(
    reader: R,
    stream: OutputStream,
    tx: Sender<(OutputStream, String)>,
) {
    thread::spawn(move || {
        for line in BufReader::new(reader).lines() {
            match line {
                Ok(line) => {
                    if tx.send((stream, line)).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
}

fn supervise(
    shared: Shared,
    child: Arc<Mutex<Child>>,
    lines: Receiver<(OutputStream, String)>,
    events: Sender<ServerEvent>,
) {
    let mut oom = false;
    let mut ready = false;
    loop {
        match lines.recv_timeout(Duration::from_millis(40)) {
            Ok((stream, line)) => {
                let _ = events.send(ServerEvent::Output {
                    stream,
                    line: line.clone(),
                });
                if stream == OutputStream::Stderr && is_out_of_memory(&line) && !oom {
                    oom = true;
                    let mut inner = shared.0.lock().expect("process state poisoned");
                    if matches!(
                        inner.state,
                        ProcessState::Starting | ProcessState::Running | ProcessState::Stopping
                    ) {
                        let _ = transition(&mut inner, ProcessState::OomDetected, &events);
                    }
                    let _ = events.send(ServerEvent::OutOfMemory { line });
                    if let Ok(mut process) = child.lock() {
                        let _ = process.kill();
                    }
                } else if !ready && is_server_ready(&line) {
                    ready = true;
                    let mut inner = shared.0.lock().expect("process state poisoned");
                    if inner.state == ProcessState::Starting
                        && transition(&mut inner, ProcessState::Running, &events).is_ok()
                    {
                        let _ = events.send(ServerEvent::Ready);
                        shared.1.notify_all();
                    }
                }
            }
            Err(RecvTimeoutError::Disconnected) | Err(RecvTimeoutError::Timeout) => {}
        }
        let status = child
            .lock()
            .ok()
            .and_then(|mut process| process.try_wait().ok().flatten());
        if let Some(status) = status {
            let exit_code = status.code();
            let mut inner = shared.0.lock().expect("process state poisoned");
            match inner.state {
                ProcessState::Stopping => {
                    if inner.forced_stop {
                        let _ = transition(&mut inner, ProcessState::Crashed, &events);
                        let _ = events.send(ServerEvent::ForceKilled { exit_code });
                        let _ = events.send(ServerEvent::Crashed { exit_code });
                    } else {
                        let _ = transition(&mut inner, ProcessState::Stopped, &events);
                        let _ = events.send(ServerEvent::Stopped {
                            forced: false,
                            exit_code,
                        });
                    }
                }
                ProcessState::OomDetected => {}
                ProcessState::Starting | ProcessState::Running => {
                    let _ = transition(
                        &mut inner,
                        if oom {
                            ProcessState::OomDetected
                        } else {
                            ProcessState::Crashed
                        },
                        &events,
                    );
                    if !oom {
                        let _ = events.send(ServerEvent::Crashed { exit_code });
                    }
                }
                _ => {}
            }
            inner.stdin = None;
            shared.1.notify_all();
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{env, path::PathBuf};

    const STUB: &str = "dedicated::process::tests::process_stub_entrypoint";

    #[test]
    fn validates_all_stop_command_forms() {
        for command in [
            "minecraft:stop",
            "/minecraft:stop",
            "/ stop",
            "stop now",
            "execute as @a run stop",
            "execute as @a run minecraft:stop",
        ] {
            assert!(
                matches!(
                    validate_console_command(command),
                    Err(ProcessError::StopCommandRequiresGracefulStop)
                ),
                "{command}"
            );
        }
        assert!(validate_console_command("say stop").is_ok());
        assert!(validate_console_command("list").is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn creation_flags_preserve_existing_flags_and_suppress_console() {
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        assert_eq!(
            combined_creation_flags(CREATE_NEW_PROCESS_GROUP),
            CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW
        );
        assert_eq!(combined_creation_flags(CREATE_NO_WINDOW), CREATE_NO_WINDOW);
    }

    #[test]
    #[ignore]
    fn process_stub_entrypoint() {
        let mode = env::var("TL_DEDICATED_STUB_MODE").unwrap_or_default();
        match mode.as_str() {
            "crash" => {
                println!("Exception in server tick loop");
                std::process::exit(7);
            }
            "oom" => {
                eprintln!("java.lang.OutOfMemoryError: Java heap space");
                std::process::exit(9);
            }
            "slow" => {
                thread::sleep(Duration::from_millis(250));
                println!("[Server thread/INFO]: Done (1.234s)! For help, type \"help\"");
                let stdin = std::io::stdin();
                for line in stdin.lock().lines().map_while(|line| line.ok()) {
                    if line.trim() == "stop" {
                        break;
                    }
                }
            }
            "hang" => {
                println!("[Server thread/INFO]: Done (1.234s)! For help, type \"help\"");
                loop {
                    thread::sleep(Duration::from_secs(1));
                }
            }
            _ => {
                println!("[Server thread/INFO]: Done (1.234s)! For help, type \"help\"");
                let stdin = std::io::stdin();
                for line in stdin.lock().lines().map_while(|line| line.ok()) {
                    if line.trim() == "stop" {
                        println!("Stopping server");
                        break;
                    }
                }
            }
        }
    }

    fn stub_command(mode: &str) -> (PathBuf, Vec<String>) {
        let exe = env::current_exe().unwrap();
        let args = vec![
            "--exact".into(),
            STUB.into(),
            "--ignored".into(),
            "--nocapture".into(),
        ];
        let _ = mode;
        (exe, args)
    }

    #[test]
    fn starts_ready_stops_and_rejects_double_start() {
        let (exe, args) = stub_command("normal");
        let mut manager = DedicatedServerManager::new();
        let options = ProcessOptions {
            ready_timeout: Duration::from_secs(8),
            stop_timeout: Duration::from_secs(3),
            ..Default::default()
        };
        manager
            .start(
                &exe,
                &args,
                Path::new(env!("CARGO_MANIFEST_DIR")),
                options.clone(),
            )
            .unwrap();
        assert_eq!(manager.state(), ProcessState::Running);
        assert!(matches!(
            manager.start(&exe, &args, Path::new(env!("CARGO_MANIFEST_DIR")), options),
            Err(ProcessError::AlreadyRunning)
        ));
        manager.stop(Duration::from_secs(3)).unwrap();
        assert_eq!(manager.state(), ProcessState::Stopped);
    }

    #[test]
    fn nonblocking_start_and_shared_stop_drain_lifecycle_events() {
        let (exe, args) = stub_command("slow");
        let manager = DedicatedServerManager::new();
        manager
            .start_nonblocking(
                &exe,
                &args,
                Path::new(env!("CARGO_MANIFEST_DIR")),
                ProcessOptions {
                    ready_timeout: Duration::from_secs(5),
                    stop_timeout: Duration::from_secs(3),
                    environment: vec![("TL_DEDICATED_STUB_MODE".into(), "slow".into())],
                    ..Default::default()
                },
            )
            .unwrap();
        let started = manager.drain_events(8);
        assert!(started.iter().any(|event| matches!(
            event,
            ServerEvent::StateChanged {
                to: ProcessState::Starting,
                ..
            }
        )));
        let deadline = Instant::now() + Duration::from_secs(5);
        while manager.state() != ProcessState::Running && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(manager.state(), ProcessState::Running);
        manager.stop_gracefully_shared().unwrap();
        let stopped = manager.drain_events(16);
        assert!(stopped.iter().any(|event| matches!(
            event,
            ServerEvent::StateChanged {
                to: ProcessState::Stopping,
                ..
            }
        )));
        assert_eq!(manager.state(), ProcessState::Stopped);
    }

    #[test]
    fn graceful_stop_timeout_force_kills_and_requires_explicit_acknowledgement() {
        let (exe, args) = stub_command("hang");
        let mut manager = DedicatedServerManager::new();
        let options = ProcessOptions {
            ready_timeout: Duration::from_secs(5),
            stop_timeout: Duration::from_millis(100),
            environment: vec![("TL_DEDICATED_STUB_MODE".into(), "hang".into())],
            ..Default::default()
        };
        manager
            .start(&exe, &args, Path::new(env!("CARGO_MANIFEST_DIR")), options)
            .unwrap();
        assert!(matches!(
            manager.stop_gracefully(),
            Err(ProcessError::StopTimeout)
        ));
        assert_eq!(manager.state(), ProcessState::Crashed);
        manager.acknowledge_crash_as_stopped().unwrap();
        assert_eq!(manager.state(), ProcessState::Stopped);
    }

    #[test]
    fn detects_crash_and_oom_as_distinct_states() {
        for (mode, expected) in [
            ("crash", ProcessState::Crashed),
            ("oom", ProcessState::OomDetected),
        ] {
            let (exe, args) = stub_command(mode);
            let mut manager = DedicatedServerManager::new();
            let options = ProcessOptions {
                ready_timeout: Duration::from_secs(5),
                environment: vec![("TL_DEDICATED_STUB_MODE".into(), mode.into())],
                ..Default::default()
            };
            let start_result =
                manager.start(&exe, &args, Path::new(env!("CARGO_MANIFEST_DIR")), options);
            let observed_events: Vec<_> = std::iter::from_fn(|| manager.try_event()).collect();
            assert!(
                matches!(start_result, Err(ProcessError::NotRunning | ProcessError::ReadyTimeout)),
                "mode={mode}, start_result={start_result:?}, state={:?}, events={observed_events:?}",
                manager.state()
            );
            let deadline = Instant::now() + Duration::from_secs(5);
            while manager.state() != expected && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(manager.state(), expected);
            manager.acknowledge_crash_as_stopped().unwrap();
            assert_eq!(manager.state(), ProcessState::Stopped);
        }
    }
    #[test]
    fn send_command_rejects_invalid_input_and_non_running_state() {
        let mut manager = DedicatedServerManager::new();
        assert!(matches!(
            manager.send_command("say hi"),
            Err(ProcessError::InvalidState(ProcessState::Stopped))
        ));
        manager.simulate_running_for_test();
        for command in ["", "  ", "say\nstop", "say\0hi", "say\rhi", "say\thi"] {
            assert!(
                matches!(
                    manager.send_command(command),
                    Err(ProcessError::InvalidCommand(_))
                ),
                "{command:?}"
            );
        }
        assert!(matches!(
            manager.send_command(&"x".repeat(513)),
            Err(ProcessError::InvalidCommand(_))
        ));
        assert!(matches!(
            manager.send_command("stop"),
            Err(ProcessError::StopCommandRequiresGracefulStop)
        ));
        assert!(matches!(
            manager.send_command("/STOP"),
            Err(ProcessError::StopCommandRequiresGracefulStop)
        ));
    }

    #[test]
    fn send_command_writes_one_line_to_running_server() {
        let (exe, args) = stub_command("normal");
        let mut manager = DedicatedServerManager::new();
        manager
            .start(
                &exe,
                &args,
                Path::new(env!("CARGO_MANIFEST_DIR")),
                ProcessOptions {
                    ready_timeout: Duration::from_secs(8),
                    stop_timeout: Duration::from_secs(3),
                    ..Default::default()
                },
            )
            .unwrap();
        manager.send_command("say bridge works").unwrap();
        manager.stop_gracefully().unwrap();
    }
}
