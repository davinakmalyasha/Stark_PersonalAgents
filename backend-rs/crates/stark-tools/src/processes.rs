use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dashmap::DashMap;
use portable_pty::{Child as PtyChild, CommandBuilder, MasterPty, PtySize, native_pty_system};
use regex::Regex;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child as TokioChild, ChildStdin, Command};
use tokio::sync::Mutex as AsyncMutex;

use crate::head_tail::HeadTailBuffer;

const POLL_INTERVAL: Duration = Duration::from_millis(50);
const MAX_PROCESSES: usize = 64;

#[derive(Debug, Clone)]
pub enum ProcessStatus {
    Running,
    Exited(Option<i32>),
    Killed,
}

impl ProcessStatus {
    pub fn label(&self) -> String {
        match self {
            Self::Running => "running".to_string(),
            Self::Exited(Some(code)) => format!("exited({code})"),
            Self::Exited(None) => "exited(unknown)".to_string(),
            Self::Killed => "killed".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SpawnedProcess {
    pub id: i32,
    pub name: String,
    pub pid: u32,
}

/// Fully-resolved spawn description (upstream `ShellSelect` output plus
/// capture plumbing): program + argv, extra environment, an optional
/// append-only output file, and an optional per-chunk observer.
pub type ChunkHook = Arc<dyn Fn(&[u8]) + Send + Sync>;

#[derive(Clone)]
pub struct SpawnSpec {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub sink: Option<PathBuf>,
    pub on_chunk: Option<ChunkHook>,
    /// Initial PTY size (cols, rows); pipes ignore it.
    pub size: Option<(u16, u16)>,
}

impl SpawnSpec {
    pub fn new(program: impl Into<String>, args: Vec<String>) -> Self {
        Self {
            program: program.into(),
            args,
            env: Vec::new(),
            sink: None,
            on_chunk: None,
            size: None,
        }
    }
}

struct PipesIo {
    child: Mutex<Option<TokioChild>>,
    stdin: AsyncMutex<Option<ChildStdin>>,
}

/// An AppContainer child (Windows): stdio parent ends converted to the
/// async pump shapes; the `Spawned` owns the Job Object, so dropping it
/// (or `terminate`) stops the tree.
#[cfg(windows)]
struct ContainerIo {
    spawned: Mutex<Option<stark_sandbox::appcontainer::Spawned>>,
    stdin: AsyncMutex<Option<tokio::fs::File>>,
}

struct PtyIo {
    child: Mutex<Option<Box<dyn PtyChild + Send>>>,
    writer: Mutex<Option<Box<dyn Write + Send>>>,
    _master: Mutex<Option<Box<dyn MasterPty + Send>>>,
}

enum ProcessIo {
    Pipes(Box<PipesIo>),
    Pty(Box<PtyIo>),
    #[cfg(windows)]
    Container(Box<ContainerIo>),
}

#[cfg_attr(not(windows), allow(dead_code))]
type SpawnIoResult = Result<
    (
        ProcessIo,
        u32,
        Option<stark_sandbox::process_tree::ProcessTree>,
    ),
    String,
>;

struct ManagedProcess {
    id: i32,
    name: String,
    command: String,
    owner: String,
    pid: u32,
    io: Box<ProcessIo>,
    output: Arc<Mutex<HeadTailBuffer>>,
    read_pos: Arc<Mutex<usize>>,
    status: Arc<Mutex<ProcessStatus>>,
    started: Instant,
    /// Job Object / process group owner for this tree. `None` means kernel
    /// containment could not be created; the child is still killed directly.
    tree: Option<stark_sandbox::process_tree::ProcessTree>,
}

impl ManagedProcess {
    fn try_wait(&self) -> Result<Option<Option<i32>>, String> {
        match self.io.as_ref() {
            ProcessIo::Pipes(process) => {
                let mut child = process.child.lock().unwrap();
                match child.as_mut() {
                    Some(child) => child
                        .try_wait()
                        .map(|status| status.map(|status| status.code()))
                        .map_err(|error| format!("failed to poll process: {error}")),
                    None => Ok(Some(None)),
                }
            }
            ProcessIo::Pty(process) => {
                let mut child = process.child.lock().unwrap();
                match child.as_mut() {
                    Some(child) => child
                        .try_wait()
                        .map(|status| status.map(|status| Some(status.exit_code() as i32)))
                        .map_err(|error| format!("failed to poll process: {error}")),
                    None => Ok(Some(None)),
                }
            }
            #[cfg(windows)]
            ProcessIo::Container(process) => {
                let spawned = process.spawned.lock().unwrap();
                match spawned.as_ref() {
                    Some(spawned) => spawned
                        .try_wait()
                        .map(|code| code.map(|code| Some(code as i32)))
                        .map_err(|error| format!("failed to poll process: {error}")),
                    None => Ok(Some(None)),
                }
            }
        }
    }

    fn refresh_status(&self) {
        if matches!(*self.status.lock().unwrap(), ProcessStatus::Killed) {
            return;
        }
        if let Ok(Some(code)) = self.try_wait() {
            *self.status.lock().unwrap() = ProcessStatus::Exited(code);
        }
    }

    fn output_text(&self) -> String {
        let output = self.output.lock().unwrap();
        String::from_utf8_lossy(&output.to_bytes_with_omission_marker()).into_owned()
    }

    fn pending_text(&self) -> String {
        let full = self.output_text();
        let mut position = self.read_pos.lock().unwrap();
        let start = (*position).min(full.len());
        let pending = full[start..].to_string();
        *position = full.len();
        pending
    }

    pub fn mark_read(&self) {
        let full = self.output_text();
        *self.read_pos.lock().unwrap() = full.len();
    }

    fn write_pty(&self, input: &str) -> Result<(), String> {
        let ProcessIo::Pty(process) = self.io.as_ref() else {
            return Err("process is not a PTY".to_string());
        };
        let mut writer = process.writer.lock().unwrap();
        let Some(writer) = writer.as_mut() else {
            return Err("process PTY is closed".to_string());
        };
        writer
            .write_all(input.as_bytes())
            .and_then(|_| writer.flush())
            .map_err(|error| format!("failed to write PTY input: {error}"))
    }

    fn terminate_tree(&self) {
        if let Some(tree) = &self.tree
            && let Err(error) = tree.terminate()
        {
            tracing::warn!("failed to terminate process tree {}: {error}", self.pid);
        }
    }

    fn kill(&self) -> Result<(), String> {
        // Kill the whole tree first. On Windows TerminateJobObject also stops
        // the root; on Unix killpg reaches descendants in the group. The
        // direct child kill below is a fallback for jobs without containment.
        self.terminate_tree();
        match self.io.as_ref() {
            ProcessIo::Pipes(process) => {
                let mut child = process.child.lock().unwrap();
                if let Some(child) = child.as_mut()
                    && !matches!(*self.status.lock().unwrap(), ProcessStatus::Exited(_))
                {
                    let _ = child.start_kill();
                }
            }
            ProcessIo::Pty(process) => {
                let mut child = process.child.lock().unwrap();
                if let Some(child) = child.as_mut()
                    && !matches!(*self.status.lock().unwrap(), ProcessStatus::Exited(_))
                {
                    let _ = child.kill();
                }
            }
            #[cfg(windows)]
            ProcessIo::Container(process) => {
                let spawned = process.spawned.lock().unwrap();
                if let Some(spawned) = spawned.as_ref()
                    && !matches!(*self.status.lock().unwrap(), ProcessStatus::Exited(_))
                {
                    let _ = spawned.terminate();
                }
            }
        }
        let mut status = self.status.lock().unwrap();
        if !matches!(*status, ProcessStatus::Exited(_)) {
            *status = ProcessStatus::Killed;
        }
        Ok(())
    }
}

impl Drop for ManagedProcess {
    fn drop(&mut self) {
        // Closing a Windows job with KILL_ON_JOB_CLOSE is the final backstop
        // for descendants that outlived a normal root exit. On Unix this is a
        // no-op when the tree was already terminated.
        self.terminate_tree();
    }
}

#[derive(Clone)]
pub struct ProcessManager {
    processes: Arc<DashMap<String, Arc<ManagedProcess>>>,
    by_id: Arc<DashMap<i32, Arc<ManagedProcess>>>,
    next_id: Arc<AtomicI32>,
}

impl Default for ProcessManager {
    fn default() -> Self {
        Self {
            processes: Arc::new(DashMap::new()),
            by_id: Arc::new(DashMap::new()),
            next_id: Arc::new(AtomicI32::new(1)),
        }
    }
}

impl ProcessManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn spawn_background(
        &self,
        command: &str,
        workdir: &Path,
        owner: &str,
        tty: bool,
    ) -> Result<SpawnedProcess, String> {
        if let Some(existing) = self.processes.get(command) {
            // Idempotent retry: return the existing handle instead of making
            // the model guess a new command string.
            return Ok(SpawnedProcess {
                id: existing.id,
                name: existing.name.clone(),
                pid: existing.pid,
            });
        }
        let spec = crate::shell_select::legacy_bash_spec(command);
        self.spawn_spec(
            &spec,
            command,
            workdir,
            owner,
            Some(command.to_string()),
            tty,
        )
    }

    pub fn spawn_session(
        &self,
        command: &str,
        workdir: &Path,
        owner: &str,
        tty: bool,
    ) -> Result<SpawnedProcess, String> {
        let spec = crate::shell_select::legacy_bash_spec(command);
        self.spawn_spec(&spec, command, workdir, owner, None, tty)
    }

    /// Spawn with a fully-resolved spec (shell/PTY services).
    pub fn spawn_spec(
        &self,
        spec: &SpawnSpec,
        command: &str,
        workdir: &Path,
        owner: &str,
        name: Option<String>,
        tty: bool,
    ) -> Result<SpawnedProcess, String> {
        self.spawn_inner(spec, command, workdir, owner, name, tty)
    }

    fn allocate_id(&self) -> i32 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    fn spawn_inner(
        &self,
        spec: &SpawnSpec,
        command: &str,
        workdir: &Path,
        owner: &str,
        name: Option<String>,
        tty: bool,
    ) -> Result<SpawnedProcess, String> {
        if self.by_id.len() >= MAX_PROCESSES {
            return Err(format!(
                "unified exec process limit reached ({MAX_PROCESSES}). List jobs, read their logs, then kill finished ones before starting another."
            ));
        }

        let id = self.allocate_id();
        let name = name.unwrap_or_else(|| format!("exec-{id}"));
        let output = Arc::new(Mutex::new(HeadTailBuffer::default()));
        let (io, pid, tree) = if tty {
            stark_sandbox::ensure_enforced(workdir)?;
            self.spawn_pty(spec, workdir, owner, output.clone())?
        } else {
            #[cfg(windows)]
            {
                let profile = stark_sandbox::for_workspace(workdir);
                if stark_sandbox::appcontainer::would_enforce(&profile) {
                    // Fail closed: an opted-in sandbox never silently
                    // degrades to unenforced pipes (appcontainer.rs
                    // `Prepared::for_profile` contract).
                    self.spawn_container(&profile, spec, workdir, owner, output.clone())?
                } else {
                    stark_sandbox::ensure_enforced(workdir)?;
                    self.spawn_pipes(spec, workdir, owner, output.clone())?
                }
            }
            #[cfg(not(windows))]
            {
                stark_sandbox::ensure_enforced(workdir)?;
                self.spawn_pipes(spec, workdir, owner, output.clone())?
            }
        };
        let io = Box::new(io);
        let managed = Arc::new(ManagedProcess {
            id,
            name: name.clone(),
            command: command.to_string(),
            owner: owner.to_string(),
            pid,
            io,
            output,
            read_pos: Arc::new(Mutex::new(0)),
            status: Arc::new(Mutex::new(ProcessStatus::Running)),
            started: Instant::now(),
            tree,
        });
        self.processes.insert(name.clone(), managed.clone());
        self.by_id.insert(id, managed.clone());
        monitor(managed);

        Ok(SpawnedProcess { id, name, pid })
    }

    /// Launch through the Windows AppContainer when the profile would
    /// enforce. Failures are errors: the caller only routes here when
    /// `would_enforce` holds, and an opted-in sandbox must not silently
    /// degrade to the tokio pipes path.
    #[cfg(windows)]
    fn spawn_container(
        &self,
        profile: &stark_sandbox::SandboxProfile,
        spec: &SpawnSpec,
        workdir: &Path,
        owner: &str,
        output: Arc<Mutex<HeadTailBuffer>>,
    ) -> SpawnIoResult {
        use std::ffi::OsString;

        let prepared = match stark_sandbox::appcontainer::Prepared::for_profile(profile) {
            Ok(Some(prepared)) => prepared,
            Ok(None) => {
                return Err(
                    "AppContainer declined this profile; refusing unenforced spawn".to_string(),
                );
            }
            Err(error) => {
                return Err(format!(
                    "AppContainer preparation failed; refusing unenforced spawn: {error}"
                ));
            }
        };
        let mut command = stark_sandbox::appcontainer::ContainerCommand::for_profile(
            profile,
            spec.program.clone(),
            spec.args.iter().map(OsString::from).collect(),
            workdir,
        );
        // Container children cannot write the parent TEMP (not granted):
        // give them a workspace-local temp dir under the DACL grant.
        let container_tmp = workdir.join(".deep_agents").join("sandbox-tmp");
        let _ = std::fs::create_dir_all(&container_tmp);
        command.env.push((
            OsString::from("TEMP"),
            container_tmp.as_os_str().to_os_string(),
        ));
        command.env.push((
            OsString::from("TMP"),
            container_tmp.as_os_str().to_os_string(),
        ));
        command.env.push((
            OsString::from("STARK_WORKSPACE"),
            workdir.as_os_str().to_os_string(),
        ));
        command
            .env
            .push((OsString::from("STARK_SESSION_ID"), OsString::from(owner)));
        for (key, value) in &spec.env {
            command
                .env
                .push((OsString::from(key), OsString::from(value)));
        }
        let mut spawned = match prepared.spawn(&command) {
            Ok(spawned) => spawned,
            Err(error) => {
                return Err(format!(
                    "AppContainer launch failed; refusing unenforced spawn: {error}"
                ));
            }
        };
        let pid = spawned.pid();
        if let Some(stdout) = spawned.take_stdout() {
            pump_blocking(
                stdout,
                output.clone(),
                spec.sink.clone(),
                spec.on_chunk.clone(),
            );
        }
        if let Some(stderr) = spawned.take_stderr() {
            pump_blocking(
                stderr,
                output.clone(),
                spec.sink.clone(),
                spec.on_chunk.clone(),
            );
        }
        let stdin = spawned.take_stdin().map(tokio::fs::File::from_std);
        Ok((
            ProcessIo::Container(Box::new(ContainerIo {
                spawned: Mutex::new(Some(spawned)),
                stdin: AsyncMutex::new(stdin),
            })),
            pid,
            None,
        ))
    }

    fn spawn_pipes(
        &self,
        spec: &SpawnSpec,
        workdir: &Path,
        owner: &str,
        output: Arc<Mutex<HeadTailBuffer>>,
    ) -> Result<
        (
            ProcessIo,
            u32,
            Option<stark_sandbox::process_tree::ProcessTree>,
        ),
        String,
    > {
        let mut process = Command::new(&spec.program);
        process
            .args(&spec.args)
            .current_dir(workdir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        {
            // Put the shell in its own process group so a timeout can kill
            // descendants as well as the shell.
            process.process_group(0);
        }
        stark_sandbox::for_workspace(workdir).wrap_tokio_command(&mut process);
        // Tokio has no `get_envs`, and isolation clears the environment, so
        // per-spawn variables must be set after wrapping.
        process
            .env("STARK_WORKSPACE", workdir)
            .env("STARK_SESSION_ID", owner);
        for (key, value) in &spec.env {
            process.env(key, value);
        }

        let mut child = process
            .spawn()
            .map_err(|error| {
                format!(
                    "failed to start process: {error}. If bash is missing, install Git Bash or set STARK_BASH to a bash executable."
                )
            })?;
        let pid = child.id().unwrap_or(0);
        #[cfg(windows)]
        let mut tree = stark_sandbox::process_tree::create().ok();
        #[cfg(unix)]
        let tree = stark_sandbox::process_tree::ProcessTree::for_pid(pid).ok();
        #[cfg(not(any(windows, unix)))]
        let tree = None;

        #[cfg(windows)]
        if let Some(job) = tree.as_ref() {
            match child.raw_handle() {
                Some(handle) => {
                    if let Err(error) = job.assign(handle) {
                        tracing::warn!(
                            "Windows process-tree containment unavailable for pid {pid}: {error}"
                        );
                        tree = None;
                    }
                }
                None => {
                    tracing::warn!(
                        "Windows process-tree containment unavailable for pid {pid}: missing process handle"
                    );
                    tree = None;
                }
            }
        }

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let stdin = child.stdin.take();

        if let Some(stream) = stdout {
            pump_async(
                stream,
                output.clone(),
                spec.sink.clone(),
                spec.on_chunk.clone(),
            );
        }
        if let Some(stream) = stderr {
            pump_async(stream, output, spec.sink.clone(), spec.on_chunk.clone());
        }

        Ok((
            ProcessIo::Pipes(Box::new(PipesIo {
                child: Mutex::new(Some(child)),
                stdin: AsyncMutex::new(stdin),
            })),
            pid,
            tree,
        ))
    }

    fn spawn_pty(
        &self,
        spec: &SpawnSpec,
        workdir: &Path,
        owner: &str,
        output: Arc<Mutex<HeadTailBuffer>>,
    ) -> Result<
        (
            ProcessIo,
            u32,
            Option<stark_sandbox::process_tree::ProcessTree>,
        ),
        String,
    > {
        let (cols, rows) = spec.size.unwrap_or((80, 24));
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: rows.max(1),
                cols: cols.max(1),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|error| format!("failed to allocate PTY: {error}"))?;
        let mut builder = CommandBuilder::new(&spec.program);
        builder.args(&spec.args);
        builder.cwd(workdir);
        // Build a fresh environment: portable-pty's builder otherwise inherits
        // the server process environment, including provider keys.
        builder.env_clear();
        for (key, value) in stark_sandbox::secrets::env_pairs() {
            builder.env(key, value);
        }
        if !spec.env.iter().any(|(key, _)| key == "TERM") {
            builder.env("TERM", "xterm-256color");
        }
        builder.env("STARK_WORKSPACE", workdir.to_string_lossy().as_ref());
        builder.env("STARK_SESSION_ID", owner);
        for (key, value) in stark_sandbox::for_workspace(workdir).env() {
            builder.env(key, value);
        }
        for (key, value) in &spec.env {
            builder.env(key, value);
        }

        let child = pair
            .slave
            .spawn_command(builder)
            .map_err(|error| {
                format!(
                    "failed to start PTY process: {error}. If bash is missing, install Git Bash or set STARK_BASH to a bash executable."
                )
            })?;
        let pid = child.process_id().unwrap_or(0);
        #[cfg(windows)]
        let mut tree = stark_sandbox::process_tree::create().ok();
        #[cfg(unix)]
        let tree = stark_sandbox::process_tree::ProcessTree::for_pid(pid).ok();
        #[cfg(not(any(windows, unix)))]
        let tree = None;
        #[cfg(windows)]
        if let Some(job) = tree.as_ref() {
            match child.as_raw_handle() {
                Some(handle) => {
                    if let Err(error) = job.assign(handle) {
                        tracing::warn!(
                            "Windows PTY process-tree containment unavailable for pid {pid}: {error}"
                        );
                        tree = None;
                    }
                }
                None => {
                    tracing::warn!(
                        "Windows PTY process-tree containment unavailable for pid {pid}: missing process handle"
                    );
                    tree = None;
                }
            }
        }
        let reader = pair
            .master
            .try_clone_reader()
            .map_err(|error| format!("failed to read PTY output: {error}"))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|error| format!("failed to write PTY input: {error}"))?;
        let master = pair.master;
        drop(pair.slave);
        pump_blocking(reader, output, spec.sink.clone(), spec.on_chunk.clone());

        Ok((
            ProcessIo::Pty(Box::new(PtyIo {
                child: Mutex::new(Some(child)),
                writer: Mutex::new(Some(writer)),
                _master: Mutex::new(Some(master)),
            })),
            pid,
            tree,
        ))
    }

    fn get(&self, target: &str) -> Result<Arc<ManagedProcess>, String> {
        if let Ok(id) = target.parse::<i32>()
            && let Some(process) = self.by_id.get(&id)
        {
            return Ok(process.value().clone());
        }
        self.processes
            .get(target)
            .map(|process| process.value().clone())
            .ok_or_else(|| format!("unknown process: {target}"))
    }

    pub fn exists(&self, target: &str) -> bool {
        self.get(target).is_ok()
    }

    pub fn list(&self) -> String {
        if self.by_id.is_empty() {
            return "No background processes.".to_string();
        }
        let mut rows: Vec<String> = self
            .by_id
            .iter()
            .map(|entry| {
                let process = entry.value();
                process.refresh_status();
                let status = process.status.lock().unwrap().label();
                format!(
                    "- #{} {} (PID {}, {}, {}s) — {}",
                    process.id,
                    process.name,
                    process.pid,
                    status,
                    process.started.elapsed().as_secs(),
                    process.command
                )
            })
            .collect();
        rows.sort();
        rows.join("\n")
    }

    pub fn list_for(&self, owner: &str) -> String {
        let mut rows: Vec<String> = self
            .by_id
            .iter()
            .filter(|entry| entry.value().owner == owner)
            .map(|entry| {
                let process = entry.value();
                process.refresh_status();
                let status = process.status.lock().unwrap().label();
                format!(
                    "- #{} {} (PID {}, {}, {}s) — {}",
                    process.id,
                    process.name,
                    process.pid,
                    status,
                    process.started.elapsed().as_secs(),
                    process.command
                )
            })
            .collect();
        if rows.is_empty() {
            return "No background jobs.".to_string();
        }
        rows.sort();
        rows.join("\n")
    }

    pub fn logs(&self, target: &str, tail_lines: usize) -> Result<String, String> {
        let process = self.get(target)?;
        process.refresh_status();
        let output = process.output_text();
        if output.is_empty() {
            return Ok("(no output)".to_string());
        }
        let lines: Vec<&str> = output.lines().collect();
        let start = lines.len().saturating_sub(tail_lines.max(1));
        Ok(lines[start..].join("\n"))
    }

    /// Output since the previous read. Matches DeepSeek's `job_output`
    /// contract for streaming jobs.
    pub fn read_output(&self, target: &str) -> Result<String, String> {
        let process = self.get(target)?;
        process.refresh_status();
        let text = process.pending_text();
        if text.is_empty() {
            Ok("(no new output)".to_string())
        } else {
            Ok(text)
        }
    }

    pub fn kill(&self, target: &str) -> Result<(), String> {
        let process = self.get(target)?;
        process.refresh_status();
        process.kill()
    }

    pub fn remove(&self, target: &str) -> bool {
        let Ok(process) = self.get(target) else {
            return false;
        };
        // A command may have exited while leaving a daemon in its tree; do not
        // let that descendant outlive the job entry.
        process.terminate_tree();
        self.by_id.remove(&process.id);
        self.processes.remove(&process.name);
        true
    }

    pub fn kill_all(&self) -> usize {
        let mut count = 0;
        for entry in self.by_id.iter() {
            let process = entry.value();
            if !matches!(*process.status.lock().unwrap(), ProcessStatus::Exited(_))
                && process.kill().is_ok()
            {
                count += 1;
            }
        }
        count
    }

    pub fn cleanup_owner(&self, owner: &str) -> usize {
        let ids: Vec<i32> = self
            .by_id
            .iter()
            .filter(|entry| entry.value().owner == owner)
            .map(|entry| *entry.key())
            .collect();
        let mut count = 0;
        for id in ids {
            if self.kill(&id.to_string()).is_ok() {
                count += 1;
            }
        }
        count
    }

    pub async fn wait_status(
        &self,
        target: &str,
        timeout_ms: u64,
    ) -> Result<(ProcessStatus, String), String> {
        let process = self.get(target)?;
        let started = Instant::now();
        loop {
            process.refresh_status();
            let status = process.status.lock().unwrap().clone();
            if !matches!(status, ProcessStatus::Running) {
                tokio::time::sleep(Duration::from_millis(75)).await;
                return Ok((status, process.output_text()));
            }
            if started.elapsed() >= Duration::from_millis(timeout_ms) {
                return Ok((ProcessStatus::Running, process.output_text()));
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    pub async fn wait(&self, target: &str, timeout_ms: u64) -> Result<String, String> {
        let (status, _) = self.wait_status(target, timeout_ms).await?;
        if matches!(status, ProcessStatus::Running) {
            return Err(format!(
                "Timed out waiting for '{target}' after {timeout_ms}ms"
            ));
        }
        Ok(format!("Process '{target}' {}", status.label()))
    }

    pub async fn wait_ready(
        &self,
        target: &str,
        pattern: &str,
        timeout_ms: u64,
    ) -> Result<String, String> {
        let regex =
            Regex::new(pattern).map_err(|error| format!("invalid expect regex: {error}"))?;
        let process = self.get(target)?;
        let started = Instant::now();
        loop {
            if regex.is_match(&process.output_text()) {
                return Ok(format!("[READY] '{target}' matched /{pattern}/"));
            }
            process.refresh_status();
            let status = process.status.lock().unwrap().clone();
            if !matches!(status, ProcessStatus::Running) {
                return Err(format!(
                    "Process '{target}' {} before matching /{pattern}/",
                    status.label()
                ));
            }
            if started.elapsed() >= Duration::from_millis(timeout_ms) {
                return Err(format!(
                    "Timed out waiting for /{pattern}/ after {timeout_ms}ms"
                ));
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    pub fn mark_read(&self, target: &str) {
        if let Ok(process) = self.get(target) {
            process.mark_read();
        }
    }

    /// Current status without consuming any output.
    pub fn status(&self, target: &str) -> Result<ProcessStatus, String> {
        let process = self.get(target)?;
        process.refresh_status();
        Ok(process.status.lock().unwrap().clone())
    }

    /// Write to stdin/PTY without reading or advancing output. The UI terminal
    /// uses this so keystrokes and the output poll stay independent.
    pub async fn write_input(&self, target: &str, input: &str) -> Result<(), String> {
        if input.is_empty() {
            return Ok(());
        }
        let process = self.get(target)?;
        match process.io.as_ref() {
            ProcessIo::Pipes(process) => {
                let mut stdin = process.stdin.lock().await;
                let Some(stdin) = stdin.as_mut() else {
                    return Err(format!("process '{target}' has no stdin"));
                };
                stdin
                    .write_all(input.as_bytes())
                    .await
                    .map_err(|error| format!("failed to write stdin: {error}"))?;
                stdin
                    .flush()
                    .await
                    .map_err(|error| format!("failed to flush stdin: {error}"))?;
            }
            ProcessIo::Pty(_) => {
                let process = process.clone();
                let input = input.to_string();
                tokio::task::spawn_blocking(move || process.write_pty(&input))
                    .await
                    .map_err(|error| format!("failed to join PTY write: {error}"))??;
            }
            #[cfg(windows)]
            ProcessIo::Container(process) => {
                let mut stdin = process.stdin.lock().await;
                let Some(stdin) = stdin.as_mut() else {
                    return Err(format!("process '{target}' has no stdin"));
                };
                stdin
                    .write_all(input.as_bytes())
                    .await
                    .map_err(|error| format!("failed to write stdin: {error}"))?;
                stdin
                    .flush()
                    .await
                    .map_err(|error| format!("failed to flush stdin: {error}"))?;
            }
        }
        Ok(())
    }

    /// Resize a PTY (upstream `Pty.update` size). No-op error for pipes.
    pub fn resize_pty(&self, target: &str, cols: u16, rows: u16) -> Result<(), String> {
        let process = self.get(target)?;
        let ProcessIo::Pty(pty) = process.io.as_ref() else {
            return Err(format!("process '{target}' has no PTY to resize"));
        };
        let master = pty._master.lock().unwrap();
        let Some(master) = master.as_ref() else {
            return Err(format!("process '{target}' PTY is closed"));
        };
        master
            .resize(PtySize {
                rows: rows.max(1),
                cols: cols.max(1),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|error| format!("failed to resize PTY: {error}"))
    }

    /// Graceful SIGTERM to the process group (Unix). Returns false when the
    /// platform or process cannot be signaled gracefully (Windows job
    /// termination is the fallback in `kill`).
    pub fn signal_term(&self, target: &str) -> bool {
        let Ok(process) = self.get(target) else {
            return false;
        };
        #[cfg(unix)]
        {
            if process.pid > 0 {
                let rc = unsafe { libc::kill(-(process.pid as i32), libc::SIGTERM) };
                if rc == 0 {
                    return true;
                }
                let rc = unsafe { libc::kill(process.pid as i32, libc::SIGTERM) };
                return rc == 0;
            }
        }
        #[cfg(not(unix))]
        {
            let _ = &process;
        }
        false
    }

    pub async fn send(
        &self,
        target: &str,
        input: &str,
        yield_ms: u64,
    ) -> Result<(ProcessStatus, String), String> {
        let process = self.get(target)?;
        self.write_input(target, input).await?;

        if yield_ms > 0 {
            let started = Instant::now();
            loop {
                process.refresh_status();
                if !matches!(*process.status.lock().unwrap(), ProcessStatus::Running)
                    || started.elapsed() >= Duration::from_millis(yield_ms)
                {
                    break;
                }
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        }
        process.refresh_status();
        let status = process.status.lock().unwrap().clone();
        Ok((status, process.pending_text()))
    }
}

fn open_sink(path: &Path) -> Option<std::fs::File> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()
}

fn pump_async<R>(
    mut reader: R,
    output: Arc<Mutex<HeadTailBuffer>>,
    sink: Option<PathBuf>,
    on_chunk: Option<ChunkHook>,
) where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut file = sink.as_deref().and_then(open_sink);
        let mut buffer = [0u8; 4096];
        loop {
            match reader.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    let chunk = &buffer[..count];
                    if let Some(file) = file.as_mut() {
                        use std::io::Write as _;
                        let _ = file.write_all(chunk);
                        let _ = file.flush();
                    }
                    output.lock().unwrap().push_chunk(chunk);
                    if let Some(on_chunk) = &on_chunk {
                        on_chunk(chunk);
                    }
                }
            }
        }
    });
}

fn pump_blocking<R>(
    mut reader: R,
    output: Arc<Mutex<HeadTailBuffer>>,
    sink: Option<PathBuf>,
    on_chunk: Option<ChunkHook>,
) where
    R: Read + Send + 'static,
{
    std::thread::spawn(move || {
        let mut file = sink.as_deref().and_then(open_sink);
        let mut buffer = [0u8; 4096];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    let chunk = &buffer[..count];
                    if let Some(file) = file.as_mut() {
                        use std::io::Write as _;
                        let _ = file.write_all(chunk);
                        let _ = file.flush();
                    }
                    output.lock().unwrap().push_chunk(chunk);
                    if let Some(on_chunk) = &on_chunk {
                        on_chunk(chunk);
                    }
                }
            }
        }
    });
}

fn monitor(process: Arc<ManagedProcess>) {
    tokio::spawn(async move {
        loop {
            process.refresh_status();
            if !matches!(*process.status.lock().unwrap(), ProcessStatus::Running) {
                break;
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    });
}

pub(crate) fn find_bash() -> PathBuf {
    if let Ok(path) = std::env::var("STARK_BASH")
        && Path::new(&path).is_file()
    {
        return path.into();
    }
    for path in [
        r"C:\Program Files\Git\bin\bash.exe",
        r"C:\Program Files\Git\usr\bin\bash.exe",
        r"C:\Program Files (x86)\Git\bin\bash.exe",
    ] {
        if Path::new(path).is_file() {
            return path.into();
        }
    }
    "bash".into()
}
