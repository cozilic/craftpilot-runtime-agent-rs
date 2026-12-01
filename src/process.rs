//! Native process runtime: en server som `java.exe` direkt på värden.
//!
//! Masterns kontrakt står i `docs/RUNTIME-NODE-PROCESS.md` i CraftPilot-repot.
//! Modulen äger bara det som skiljer sig från containerläget:
//!
//! - START-payloadens `process`-block (argv, java_major, port, minne, cpus)
//! - Job Object med minnes-/CPU-tak och kill-on-close
//! - konsolen via pipes i stället för `docker logs`
//! - telemetri ur processtider och working set i stället för `docker stats`
//!
//! Ingen shell, ingen tolkning av argv (AGENTS §1 i mastern): kommandot är
//! exakt den lista mastern skickade.

use std::collections::{HashMap, VecDeque};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tracing::{debug, warn};

use crate::error::{AgentError, Result};

/// Samma fönster som rapporten tar emot (masterns `logs` max 400).
pub const MAX_CONSOLE_LINES: usize = 400;

/// En JVM kan skriva en godtyckligt lång rad; masterns `text` är kapad.
const MAX_LOG_LINE_CHARS: usize = 4096;

/// Högsta tillåtna argv i tecken. Masterns startkommandon ligger långt under.
const MAX_ARGV_CHARS: usize = 4096;

/// Skydd mot fork-bomber, inte en policy: en modpack med kraftiga plugins
/// kan starta flera processer, men aldrig obegränsat.
const MAX_ACTIVE_PROCESSES: u32 = 128;

/// START-payloadens `process`-block, validerat.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessSpec {
    pub server_id: String,
    /// `None` när servern är en nativ binär (Pumpkin) — då finns ingen JVM.
    pub java_major: Option<u32>,
    pub native_binary: bool,
    /// Auktoritativ argv. Aldrig en sträng, aldrig ett shell.
    pub command: Vec<String>,
    pub port: u16,
    /// Serverns `max_memory_mb`, alltså JVM:ens `-Xmx`.
    pub memory_mb: u64,
    pub cpus: f64,
}

impl ProcessSpec {
    /// Läser START-payloaden. Ett payload utan `process` är ett fel — en
    /// process-nod ska aldrig gissa ur ett container-block.
    pub fn parse(payload: &Value) -> Result<Self> {
        let server_id = crate::docker::server_id(payload)?;
        let process = payload
            .get("process")
            .and_then(Value::as_object)
            .ok_or_else(|| AgentError::Runtime("start payload has no process block".into()))?;

        let java_major = match process.get("java_major") {
            None | Some(Value::Null) => None,
            Some(value) => Some(
                value
                    .as_u64()
                    .filter(|major| (1..=100).contains(major))
                    .ok_or_else(|| AgentError::Runtime("process java_major is invalid".into()))?
                    as u32,
            ),
        };
        let native_binary = process
            .get("native_binary")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let command = process
            .get("command")
            .and_then(Value::as_array)
            .ok_or_else(|| AgentError::Runtime("process command is missing".into()))?
            .iter()
            .map(|token| {
                token.as_str().map(str::to_string).ok_or_else(|| {
                    AgentError::Runtime("process command has a non-string token".into())
                })
            })
            .collect::<Result<Vec<_>>>()?;

        validate_argv(&command, native_binary)?;

        if !native_binary && java_major.is_none() {
            return Err(AgentError::Runtime(
                "process payload has neither a JRE nor a native binary".into(),
            ));
        }

        let port = process
            .get("port")
            .and_then(Value::as_u64)
            .filter(|port| (1..=65535).contains(port))
            .ok_or_else(|| AgentError::Runtime("process port is invalid".into()))?
            as u16;

        // Noll minne är ett trasigt payload, inte en server utan gräns.
        let memory_mb = process
            .get("memory_mb")
            .and_then(Value::as_u64)
            .filter(|mb| *mb > 0)
            .ok_or_else(|| AgentError::Runtime("process memory_mb is invalid".into()))?;

        let cpus = process
            .get("cpus")
            .and_then(Value::as_f64)
            .filter(|cpus| *cpus > 0.0)
            .unwrap_or(1.0);

        Ok(Self {
            server_id,
            java_major,
            native_binary,
            command,
            port,
            memory_mb,
            cpus,
        })
    }

    /// Job Object-gränsen. `memory_mb` är `-Xmx` (heapen); processen behöver
    /// dessutom metaspace, kodbufferter och trådstackar. Sätts gränsen till
    /// exakt `memory_mb` dör en frisk server när heapen är full, så taket är
    /// en skälig marginal över budgeten — en skyddsräfsa, inte budgeten.
    pub fn job_memory_limit_mb(&self) -> u64 {
        (self.memory_mb + self.memory_mb / 2).max(self.memory_mb + 512)
    }

    /// CPU-tak i procent (1–100), som `JOB_OBJECT_CPU_RATE_CONTROL` vill ha.
    pub fn cpu_rate_percent(&self) -> u32 {
        let percent = (self.cpus * 100.0).round();
        percent.clamp(1.0, 100.0) as u32
    }

    /// Katalogen servern kör i: data root + server-id, alltid byggd ur id:t.
    pub fn work_dir(&self, data_root: &Path) -> PathBuf {
        data_root.join(&self.server_id)
    }
}

/// Reglerna masterns design slår fast för argv. Avvisar det som aldrig kan
/// vara ett legitimt startkommando, inte det som bara ser ovanligt ut.
fn validate_argv(command: &[String], native_binary: bool) -> Result<()> {
    if command.is_empty() {
        return Err(AgentError::Runtime("process command is empty".into()));
    }

    let total: usize = command.iter().map(|token| token.chars().count() + 1).sum();
    if total > MAX_ARGV_CHARS {
        return Err(AgentError::Runtime("process command is too long".into()));
    }

    for token in command {
        if token.is_empty() {
            return Err(AgentError::Runtime(
                "process command has an empty token".into(),
            ));
        }
        if token
            .chars()
            .any(|ch| ch == '\0' || ch == '\n' || ch == '\r')
        {
            return Err(AgentError::Runtime(
                "process command contains a control character".into(),
            ));
        }
    }

    let program = &command[0];
    if native_binary {
        // En nativ binär är en relativ sökväg i serverroten. Absoluta
        // sökvägar och parent-steg skulle peka utanför den.
        if program.contains(':')
            || program.starts_with('/')
            || program.starts_with('\\')
            || program.contains("..")
        {
            return Err(AgentError::Runtime(
                "process binary must be a relative path inside the server directory".into(),
            ));
        }
    } else if program != "java" {
        // Mastern skickar alltid `java` som första token. Allt annat vore
        // ett försök att köra en annan binär än JVM:en.
        return Err(AgentError::Runtime(
            "process command must start with java".into(),
        ));
    }

    Ok(())
}

/// Hittar `java` för en huvudversion under agentens egen runtime-katalog.
///
/// Katalogerna är versionskvalificerade (`temurin-21-amd64-<build>`), så en
/// pågående server behåller sin JRE när en ny patchversion installeras.
pub fn resolve_java(runtime_dir: &Path, java_home: Option<&Path>, major: u32) -> Option<PathBuf> {
    // En uttalad `CRAFTPILOT_JAVA_HOME` används bara när versionen är exakt
    // den servern kräver — aldrig som en gissning.
    if let Some(home) = java_home {
        if crate::java::java_major_of(home) == Some(major) {
            return Some(crate::java::java_binary(home));
        }
    }

    let prefix = format!("temurin-{major}-");
    let entries = std::fs::read_dir(runtime_dir).ok()?;
    let mut candidates: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(&prefix))
        })
        .collect();
    // Nyaste bygget först (namnen sorterar på build-nummer).
    candidates.sort();
    candidates
        .into_iter()
        .rev()
        .map(|dir| dir.join("bin").join(java_exe()))
        .find(|exe| exe.is_file())
}

fn java_exe() -> &'static str {
    if cfg!(windows) {
        "java.exe"
    } else {
        "java"
    }
}

pub struct StartOutcome {
    pub already_running: bool,
}

pub struct StopOutcome {
    pub already_stopped: bool,
}

/// Telemetri för en körande (eller nyss avslutad) process.
pub struct ProcessSample {
    pub status: &'static str,
    pub port: u16,
    pub cpu_percent: Option<f64>,
    pub memory_used_mb: Option<u64>,
    pub memory_limit_mb: Option<u64>,
    pub uptime_seconds: Option<u64>,
    pub logs: Vec<(String, String)>,
    /// Sekvensen för den sista raden i `logs`, att spara som nästa `since`.
    pub cursor: u64,
}

/// En konsolrad ur en pipe. Sekvensen är monoton per server och fungerar som
/// loggkursor: masterns `since` är annars en tidsstämpel, men två rader kan
/// skrivas samma sekund.
struct ConsoleLine {
    sequence: u64,
    ts: String,
    text: String,
}

struct Running {
    child: Child,
    stdin: Option<tokio::process::ChildStdin>,
    job: job::JobObject,
    spec: ProcessSpec,
    started_at: Instant,
    /// Senaste (kernel+user) processtid i 100 ns-enheter, för CPU-deltat.
    last_cpu_100ns: Option<u64>,
    last_sample_at: Option<Instant>,
    console: Arc<StdMutex<VecDeque<ConsoleLine>>>,
}

/// Kör servrar som barnprocesser. En instans per agent.
pub struct ProcessManager {
    inner: Mutex<HashMap<String, Running>>,
    runtime_dir: PathBuf,
    /// `CRAFTPILOT_JAVA_HOME`: används bara när versionen matchar exakt.
    java_home: Option<PathBuf>,
    stop_grace: Duration,
}

impl ProcessManager {
    pub fn new(runtime_dir: PathBuf, java_home: Option<PathBuf>, stop_grace: Duration) -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            runtime_dir,
            java_home,
            stop_grace,
        }
    }

    /// Startar servern ur `process`-blocket. Idempotent: en server som redan
    /// kör returnerar `already_running` i stället för en andra process.
    pub async fn start(&self, payload: &Value, data_root: &Path) -> Result<StartOutcome> {
        let spec = ProcessSpec::parse(payload)?;

        if self.inner.lock().await.contains_key(&spec.server_id) {
            return Ok(StartOutcome {
                already_running: true,
            });
        }

        let work_dir = spec.work_dir(data_root);
        let program = if spec.native_binary {
            let candidate = work_dir.join(&spec.command[0]);
            if !candidate.is_file() {
                return Err(AgentError::Runtime(format!(
                    "the native binary {} is missing in the server directory",
                    spec.command[0]
                )));
            }
            candidate
        } else {
            let major = spec.java_major.expect("validated: icke-nativ har en JRE");
            resolve_java(&self.runtime_dir, self.java_home.as_deref(), major).ok_or_else(|| {
                AgentError::Runtime(format!("this node has no Java {major} runtime"))
            })?
        };

        self.start_program(spec, program, work_dir).await
    }

    /// Startar med en redan upplöst programväg. Skild från `start` så att
    /// testerna kan köra en riktig process utan att en JRE måste finnas.
    pub async fn start_program(
        &self,
        spec: ProcessSpec,
        program: PathBuf,
        work_dir: PathBuf,
    ) -> Result<StartOutcome> {
        port_is_free(spec.port)?;
        if !work_dir.is_dir() {
            return Err(AgentError::Runtime(format!(
                "the server directory {} does not exist",
                work_dir.display()
            )));
        }

        let mut command = Command::new(&program);
        // `command[0]` är programmet; resten är argv exakt som mastern byggde.
        command.args(&spec.command[1..]);
        command.current_dir(&work_dir);
        command.stdin(Stdio::piped());
        command.stdout(Stdio::piped());
        command.stderr(Stdio::piped());
        // Agentens egen hemlighet får aldrig ärvas av servern.
        command.env_clear();
        for key in ["PATH", "SystemRoot", "TEMP", "TMP", "USERPROFILE", "WINDIR"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        if let Some(major) = spec.java_major {
            if let Some(java) = resolve_java(&self.runtime_dir, self.java_home.as_deref(), major) {
                if let Some(home) = java.parent().and_then(Path::parent) {
                    command.env("JAVA_HOME", home);
                }
            }
        }
        #[cfg(windows)]
        {
            // Egen konsol skulle annars kunna poppa upp ett fönster.
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }

        let mut child = command.spawn()?;
        let pid = child.id().unwrap_or(0);

        let job = job::JobObject::create(
            spec.job_memory_limit_mb(),
            spec.cpu_rate_percent(),
            MAX_ACTIVE_PROCESSES,
        )?;
        // Processen läggs i jobbet direkt efter spawn. Ett barn som hinner
        // startas i millisekunden innan dess hamnar utanför jobbet — därför
        // är det här en andra klassens skydd, inte en säkerhetsgräns.
        if let Err(err) = job.assign(pid) {
            warn!(server_id = %spec.server_id, pid, error = %err, "assigning the job object failed");
        }

        let stdin = child.stdin.take();
        let console = Arc::new(StdMutex::new(VecDeque::new()));
        // 0 betyder "från början"; första raden får 1.
        let sequence = Arc::new(AtomicU64::new(1));
        spawn_reader(child.stdout.take(), console.clone(), sequence.clone());
        spawn_reader(child.stderr.take(), console.clone(), sequence.clone());

        debug!(server_id = %spec.server_id, pid, "process started");
        self.inner.lock().await.insert(
            spec.server_id.clone(),
            Running {
                child,
                stdin,
                job,
                spec: spec.clone(),
                started_at: Instant::now(),
                last_cpu_100ns: None,
                last_sample_at: None,
                console,
            },
        );

        Ok(StartOutcome {
            already_running: false,
        })
    }

    /// Graceful stop: `stop\n` till stdin, vänta, och terminera jobbet först
    /// när servern inte svarat.
    pub async fn stop(&self, payload: &Value) -> Result<StopOutcome> {
        let server_id = crate::docker::server_id(payload)?;
        let mut guard = self.inner.lock().await;
        let Some(mut running) = guard.remove(&server_id) else {
            return Ok(StopOutcome {
                already_stopped: true,
            });
        };

        if let Some(stdin) = running.stdin.as_mut() {
            // En server som redan stängt sin stdin får inte stoppa stoppen.
            let _ = stdin.write_all(b"stop\n").await;
            let _ = stdin.flush().await;
        }

        let deadline = Instant::now() + self.stop_grace;
        while Instant::now() < deadline {
            match running.child.try_wait() {
                Ok(Some(_)) => {
                    return Ok(StopOutcome {
                        already_stopped: false,
                    })
                }
                Ok(None) => tokio::time::sleep(Duration::from_millis(200)).await,
                Err(_) => break,
            }
        }

        running.job.terminate();
        let _ = running.child.try_wait();
        Ok(StopOutcome {
            already_stopped: false,
        })
    }

    /// Konsolkommando: en rad till serverns stdin. Svaret är raden som
    /// skrevs, så acken kan visa samma sak som containerläget.
    pub async fn console(&self, payload: &Value) -> Result<String> {
        let server_id = crate::docker::server_id(payload)?;
        let raw = payload
            .get("command")
            .and_then(Value::as_str)
            .ok_or_else(|| AgentError::Runtime("console command is invalid".into()))?;
        let line = raw.trim();
        if line.is_empty() || line.chars().count() > 1000 || line.chars().any(char::is_control) {
            return Err(AgentError::Runtime("console command is invalid".into()));
        }

        let mut guard = self.inner.lock().await;
        let running = guard
            .get_mut(&server_id)
            .ok_or_else(|| AgentError::Runtime("the server is not running".into()))?;
        let stdin = running
            .stdin
            .as_mut()
            .ok_or_else(|| AgentError::Runtime("the server has no console".into()))?;
        stdin.write_all(format!("{line}\n").as_bytes()).await?;
        stdin.flush().await?;

        Ok(line.to_string())
    }

    pub async fn is_running(&self, server_id: &str) -> bool {
        self.inner.lock().await.contains_key(server_id)
    }

    /// Nya konsolrader till masterns snabba väg. Ringbufferten behålls: både
    /// 1 s-posten och 10 s-rapporten läser ur samma fönster och cursorn avgör
    /// vad som redan skickats, precis som `docker logs --since` i
    /// containerläget. `None` när servern inte körs som en process.
    pub async fn new_lines(
        &self,
        server_id: &str,
        since: Option<u64>,
    ) -> Option<(Vec<(String, String)>, u64)> {
        let guard = self.inner.lock().await;
        let running = guard.get(server_id)?;
        let buffer = running.console.lock().ok()?;
        Some(window_lines(&buffer, since))
    }

    /// Ett prov för rapporten. `None` när servern inte körs som en process —
    /// då äger container-vägen rapporten.
    pub async fn sample(&self, server_id: &str, since: Option<u64>) -> Option<ProcessSample> {
        let mut guard = self.inner.lock().await;
        let running = guard.get_mut(server_id)?;

        let (status, exit_note) = match running.child.try_wait() {
            Ok(Some(exit)) => {
                let status = if exit.success() { "OFFLINE" } else { "CRASHED" };
                (status, Some(exit.to_string()))
            }
            Ok(None) => ("ONLINE", None),
            Err(_) => ("CRASHED", None),
        };
        if let Some(note) = exit_note {
            debug!(server_id, %note, "process exited");
        }

        let pid = running.child.id().unwrap_or(0);
        let metrics = job::process_metrics(pid);

        let now = Instant::now();
        let cpu_percent = match (
            metrics.as_ref(),
            running.last_cpu_100ns,
            running.last_sample_at,
        ) {
            (Some(metrics), Some(previous), Some(at)) => {
                let elapsed = now.duration_since(at).as_secs_f64();
                let delta = metrics.cpu_100ns.saturating_sub(previous) as f64;
                // 100 ns-enheter → sekunder CPU; andel av väggklockan.
                (elapsed > 0.0).then(|| (delta / 10_000_000.0 / elapsed) * 100.0)
            }
            _ => None,
        };
        if let Some(metrics) = metrics.as_ref() {
            running.last_cpu_100ns = Some(metrics.cpu_100ns);
            running.last_sample_at = Some(now);
        }

        let memory_used_mb = metrics.map(|metrics| metrics.working_set / (1024 * 1024));
        let memory_limit_mb = if status == "ONLINE" {
            Some(running.spec.job_memory_limit_mb())
        } else {
            None
        };
        let uptime_seconds = (status == "ONLINE").then(|| running.started_at.elapsed().as_secs());

        let (logs, cursor) = running
            .console
            .lock()
            .map(|buffer| window_lines(&buffer, since))
            .unwrap_or_else(|_| (Vec::new(), since.unwrap_or(0)));

        Some(ProcessSample {
            status,
            port: running.spec.port,
            cpu_percent,
            memory_used_mb,
            memory_limit_mb,
            uptime_seconds,
            logs,
            cursor,
        })
    }

    /// Stoppar allt som kör. Anropas vid avstängning; jobbets
    /// kill-on-close tar även det som skulle läcka.
    pub async fn shutdown(&self) {
        let mut guard = self.inner.lock().await;
        for (server_id, mut running) in guard.drain() {
            warn!(server_id = %server_id, "terminating the process on shutdown");
            running.job.terminate();
            let _ = running.child.start_kill();
        }
    }
}

fn port_is_free(port: u16) -> Result<()> {
    // Servern binder alla gränssnitt, så provet gör det också. Ett fel här
    // är ett tydligt `port_in_use` i panelen i stället för en krasch.
    match TcpListener::bind(("0.0.0.0", port)) {
        Ok(listener) => {
            drop(listener);
            Ok(())
        }
        Err(_) => Err(AgentError::Runtime(format!(
            "port {port} is already in use on this node"
        ))),
    }
}

/// Läser en pipe rad för rad in i konsolbufferten. Tidsstämpeln skrivs i
/// RFC 3339, samma form som masterns `logs.*.ts` validerar.
fn spawn_reader(
    stream: Option<impl tokio::io::AsyncRead + Unpin + Send + 'static>,
    console: Arc<StdMutex<VecDeque<ConsoleLine>>>,
    sequence: Arc<AtomicU64>,
) {
    let Some(stream) = stream else { return };
    tokio::spawn(async move {
        let mut lines = BufReader::new(stream).lines();
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => {
                    let Some(text) = clean_line(&line) else {
                        continue;
                    };
                    if let Ok(mut buffer) = console.lock() {
                        if buffer.len() >= MAX_CONSOLE_LINES {
                            buffer.pop_front();
                        }
                        let sequence = sequence.fetch_add(1, Ordering::Relaxed);
                        buffer.push_back(ConsoleLine {
                            sequence,
                            ts: rfc3339_now(),
                            text,
                        });
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    debug!(error = %err, "reading the process console failed");
                    break;
                }
            }
        }
    });
}

/// Rader efter `since` ur ringbufferten, med sekvensen som cursor. Rader som
/// fallit ur fönstret kan inte längre skickas — det är samma förlust som
/// `docker logs` utan lagrad backlog.
fn window_lines(
    buffer: &VecDeque<ConsoleLine>,
    since: Option<u64>,
) -> (Vec<(String, String)>, u64) {
    let mut cursor = since.unwrap_or(0);
    let mut lines = Vec::new();
    for line in buffer {
        if since.is_some_and(|since| line.sequence <= since) {
            continue;
        }
        cursor = cursor.max(line.sequence);
        lines.push((line.ts.clone(), line.text.clone()));
    }
    (lines, cursor)
}

/// JVM:ens rad kan innehålla ANSI-koder och kontrolltecken som masterns
/// `logs.*.text` inte tar emot. Tomma rader finns det ingen panel för.
fn clean_line(raw: &str) -> Option<String> {
    let mut text = String::with_capacity(raw.len().min(MAX_LOG_LINE_CHARS));
    let mut chars = 0;
    let mut in_escape = false;
    for ch in raw.chars() {
        if in_escape {
            // CSI/OSC avslutas med en bokstav ("\u{1b}[32m" → "m").
            if ch.is_ascii_alphabetic() {
                in_escape = false;
            }
            continue;
        }
        if ch == '\u{1b}' {
            in_escape = true;
            continue;
        }
        if ch == '\r' || (ch.is_control() && ch != '\t') {
            continue;
        }
        if chars >= MAX_LOG_LINE_CHARS {
            break;
        }
        text.push(ch);
        chars += 1;
    }

    let text = text.trim_end();
    (!text.trim().is_empty()).then(|| text.to_string())
}

fn rfc3339_now() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    rfc3339_from_unix(seconds as i64)
}

/// Unix-sekunder → `YYYY-MM-DDTHH:MM:SSZ`. Egen implementation i stället för
/// en ny dependency: agenten behöver bara UTC utan bråkdelssekunder.
pub fn rfc3339_from_unix(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400);
    let rem = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Howard Hinnants days-to-civil, utan tabeller.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Windows Job Object. På andra plattformar finns inget tak — process-läget
/// är ett Windows-läge, och en Linux-nod använder containrar.
#[cfg(windows)]
mod job {
    use std::ffi::c_void;

    use tracing::warn;

    use crate::error::{AgentError, Result};
    use crate::process::ProcessMetrics;

    type Handle = *mut c_void;

    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct BasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ExtendedLimitInformation {
        basic: BasicLimitInformation,
        io: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[repr(C)]
    #[derive(Default)]
    struct CpuRateControlInformation {
        control_flags: u32,
        cpu_rate: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(attributes: *mut c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(job: Handle, class: i32, info: *const c_void, len: u32) -> i32;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn TerminateJobObject(job: Handle, exit_code: u32) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        fn GetProcessTimes(
            process: Handle,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
        fn K32GetProcessMemoryInfo(
            process: Handle,
            counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }

    const JOB_OBJECT_LIMIT_PROCESS_MEMORY: u32 = 0x0000_0100;
    const JOB_OBJECT_LIMIT_ACTIVE_PROCESS: u32 = 0x0000_0008;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const JOB_OBJECT_CPU_RATE_CONTROL_ENABLE: u32 = 0x0000_0001;
    const JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP: u32 = 0x0000_0004;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;
    const JOB_OBJECT_CPU_RATE_CONTROL_INFORMATION: i32 = 15;
    const PROCESS_SET_QUOTA: u32 = 0x0100;
    const PROCESS_TERMINATE: u32 = 0x0001;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;

    pub struct JobObject(Handle);

    // Handtaget är processunikt och får flyttas mellan trådar.
    unsafe impl Send for JobObject {}
    unsafe impl Sync for JobObject {}

    impl JobObject {
        pub fn create(memory_mb: u64, cpu_percent: u32, active_processes: u32) -> Result<Self> {
            unsafe {
                let job = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
                if job.is_null() {
                    return Err(AgentError::Runtime("creating the job object failed".into()));
                }

                let mut limits = ExtendedLimitInformation::default();
                limits.basic.limit_flags = JOB_OBJECT_LIMIT_PROCESS_MEMORY
                    | JOB_OBJECT_LIMIT_ACTIVE_PROCESS
                    | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                limits.basic.active_process_limit = active_processes;
                // MiB → byte. `usize` är 64 bitars på de Windows-versioner
                // agenten bygger för.
                limits.process_memory_limit = (memory_mb as usize).saturating_mul(1024 * 1024);
                let ok = SetInformationJobObject(
                    job,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                    &limits as *const _ as *const c_void,
                    std::mem::size_of::<ExtendedLimitInformation>() as u32,
                );
                if ok == 0 {
                    CloseHandle(job);
                    return Err(AgentError::Runtime(
                        "setting the job object memory limit failed".into(),
                    ));
                }

                let cpu = CpuRateControlInformation {
                    control_flags: JOB_OBJECT_CPU_RATE_CONTROL_ENABLE
                        | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP,
                    // CpuRate är hundradels procent.
                    cpu_rate: cpu_percent.clamp(1, 100) * 100,
                };
                if SetInformationJobObject(
                    job,
                    JOB_OBJECT_CPU_RATE_CONTROL_INFORMATION,
                    &cpu as *const _ as *const c_void,
                    std::mem::size_of::<CpuRateControlInformation>() as u32,
                ) == 0
                {
                    // Ett CPU-tak som inte går att sätta får inte stoppa
                    // servern — minnesgränsen och kill-on-close gäller ändå.
                    warn!("setting the job object cpu rate failed");
                }
                Ok(Self(job))
            }
        }

        pub fn assign(&self, pid: u32) -> Result<()> {
            unsafe {
                let process = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
                if process.is_null() {
                    return Err(AgentError::Runtime(
                        "opening the started process failed".into(),
                    ));
                }
                let ok = AssignProcessToJobObject(self.0, process);
                CloseHandle(process);
                if ok == 0 {
                    return Err(AgentError::Runtime(
                        "assigning the process to the job object failed".into(),
                    ));
                }
                Ok(())
            }
        }

        pub fn terminate(&self) {
            unsafe {
                TerminateJobObject(self.0, 1);
            }
        }
    }

    impl Drop for JobObject {
        fn drop(&mut self) {
            // KILL_ON_JOB_CLOSE: när agenten dör stängs handtaget och
            // servern följer med. Utan det hade java.exe hållit porten.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    /// CPU-tid (100 ns) och working set för en process. `None` när
    /// processen redan avslutats — då finns inget att mäta.
    pub fn process_metrics(pid: u32) -> Option<ProcessMetrics> {
        if pid == 0 {
            return None;
        }
        unsafe {
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if process.is_null() {
                return None;
            }
            let mut creation = FileTime::default();
            let mut exit = FileTime::default();
            let mut kernel = FileTime::default();
            let mut user = FileTime::default();
            let ok =
                GetProcessTimes(process, &mut creation, &mut exit, &mut kernel, &mut user) != 0;
            let mut counters = ProcessMemoryCounters {
                cb: std::mem::size_of::<ProcessMemoryCounters>() as u32,
                ..Default::default()
            };
            let memory = K32GetProcessMemoryInfo(
                process,
                &mut counters,
                std::mem::size_of::<ProcessMemoryCounters>() as u32,
            ) != 0;
            CloseHandle(process);
            if !ok {
                return None;
            }
            let to_u64 = |time: &FileTime| ((time.high as u64) << 32) | time.low as u64;
            Some(ProcessMetrics {
                cpu_100ns: to_u64(&kernel) + to_u64(&user),
                working_set: if memory {
                    counters.working_set_size as u64
                } else {
                    0
                },
            })
        }
    }
}

#[cfg(not(windows))]
mod job {
    use crate::error::{AgentError, Result};
    use crate::process::ProcessMetrics;

    pub struct JobObject;

    impl JobObject {
        pub fn create(_memory_mb: u64, _cpu_percent: u32, _active: u32) -> Result<Self> {
            Ok(Self)
        }

        pub fn assign(&self, _pid: u32) -> Result<()> {
            Err(AgentError::Runtime(
                "the native process runtime requires Windows".into(),
            ))
        }

        pub fn terminate(&self) {}
    }

    pub fn process_metrics(_pid: u32) -> Option<ProcessMetrics> {
        None
    }
}

pub struct ProcessMetrics {
    pub cpu_100ns: u64,
    pub working_set: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn payload(overrides: Value) -> Value {
        let mut base = json!({
            "server_id": "1f0a9c1e-0000-4000-8000-000000000001",
            "process": {
                "java_major": 21,
                "native_binary": false,
                "command": ["java", "-Xms1024M", "-Xmx4096M", "-jar", "server.jar", "nogui"],
                "port": 25571,
                "memory_mb": 4096,
                "cpus": 1.0
            }
        });
        if let (Some(base), Value::Object(overrides)) = (base.as_object_mut(), overrides) {
            base.extend(overrides);
        }
        base
    }

    #[test]
    fn a_process_payload_is_parsed_as_argv() {
        let spec = ProcessSpec::parse(&payload(json!({}))).expect("valid payload");
        assert_eq!(spec.java_major, Some(21));
        assert_eq!(spec.command[0], "java");
        assert_eq!(spec.port, 25571);
        assert_eq!(spec.memory_mb, 4096);
        assert!(!spec.native_binary);
    }

    #[test]
    fn a_container_payload_is_rejected() {
        let container = json!({
            "server_id": "1f0a9c1e-0000-4000-8000-000000000001",
            "container": {"image": "eclipse-temurin:21-jre"}
        });
        let err = ProcessSpec::parse(&container).expect_err("container payload");
        assert!(err.to_string().contains("no process block"));
    }

    #[test]
    fn a_command_that_is_not_java_is_rejected() {
        let err = ProcessSpec::parse(&payload(json!({
            "process": {
                "java_major": 21, "native_binary": false,
                "command": ["cmd.exe", "/c", "whoami"],
                "port": 25571, "memory_mb": 4096, "cpus": 1.0
            }
        })))
        .expect_err("shell command");
        assert!(err.to_string().contains("must start with java"));
    }

    #[test]
    fn a_control_character_in_argv_is_rejected() {
        let err = ProcessSpec::parse(&payload(json!({
            "process": {
                "java_major": 21, "native_binary": false,
                "command": ["java", "-jar\nrm -rf /"],
                "port": 25571, "memory_mb": 4096, "cpus": 1.0
            }
        })))
        .expect_err("newline in argv");
        assert!(err.to_string().contains("control character"));
    }

    #[test]
    fn a_native_binary_must_stay_inside_the_server_directory() {
        let err = ProcessSpec::parse(&payload(json!({
            "process": {
                "java_major": null, "native_binary": true,
                "command": ["..\\..\\windows\\system32\\cmd.exe"],
                "port": 25571, "memory_mb": 512, "cpus": 1.0
            }
        })))
        .expect_err("parent traversal");
        assert!(err.to_string().contains("relative path"));
    }

    #[test]
    fn a_payload_without_jre_or_binary_is_rejected() {
        let err = ProcessSpec::parse(&payload(json!({
            "process": {
                "java_major": null, "native_binary": false,
                "command": ["java", "-version"],
                "port": 25571, "memory_mb": 512, "cpus": 1.0
            }
        })))
        .expect_err("no runtime");
        assert!(err.to_string().contains("neither a JRE"));
    }

    #[test]
    fn the_job_memory_limit_keeps_headroom_over_the_heap() {
        let spec = ProcessSpec::parse(&payload(json!({}))).expect("valid payload");
        // 4 GiB heap → 6 GiB tak, aldrig exakt heapan.
        assert_eq!(spec.job_memory_limit_mb(), 6144);

        let small = ProcessSpec::parse(&payload(json!({
            "process": {
                "java_major": 17, "native_binary": false,
                "command": ["java", "-jar", "server.jar"],
                "port": 25572, "memory_mb": 512, "cpus": 1.0
            }
        })))
        .expect("valid payload");
        // Halva heapen (256 MB) är mindre än golvet: 512 + 512.
        assert_eq!(small.job_memory_limit_mb(), 1024);
    }

    #[test]
    fn the_cpu_rate_is_clamped_to_what_windows_accepts() {
        let one = ProcessSpec::parse(&payload(json!({}))).expect("valid payload");
        assert_eq!(one.cpu_rate_percent(), 100);

        let half = ProcessSpec::parse(&payload(json!({
            "process": {
                "java_major": 21, "native_binary": false,
                "command": ["java", "-jar", "server.jar"],
                "port": 25573, "memory_mb": 1024, "cpus": 0.5
            }
        })))
        .expect("valid payload");
        assert_eq!(half.cpu_rate_percent(), 50);

        let many = ProcessSpec::parse(&payload(json!({
            "process": {
                "java_major": 21, "native_binary": false,
                "command": ["java", "-jar", "server.jar"],
                "port": 25574, "memory_mb": 1024, "cpus": 8.0
            }
        })))
        .expect("valid payload");
        // Job Objects tak är en andel av maskinen, aldrig mer än 100 %.
        assert_eq!(many.cpu_rate_percent(), 100);
    }

    #[test]
    fn unix_seconds_become_rfc3339() {
        assert_eq!(rfc3339_from_unix(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339_from_unix(1_767_225_600), "2026-01-01T00:00:00Z");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn the_process_starts_and_its_console_is_captured() {
        let dir = std::env::temp_dir().join(format!("cp-process-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");

        let spec = ProcessSpec::parse(&payload(json!({
            "server_id": "1f0a9c1e-0000-4000-8000-000000000002",
            "process": {
                "java_major": null, "native_binary": true,
                "command": ["ping.exe", "-n", "30", "127.0.0.1"],
                "port": 25599, "memory_mb": 256, "cpus": 1.0
            }
        })))
        .expect("valid payload");

        let manager = ProcessManager::new(dir.clone(), None, Duration::from_secs(2));
        let program = std::env::var_os("SystemRoot")
            .map(|root| PathBuf::from(root).join("System32").join("ping.exe"))
            .expect("SystemRoot");

        manager
            .start_program(spec, program, dir.clone())
            .await
            .expect("start");
        assert!(
            manager
                .is_running("1f0a9c1e-0000-4000-8000-000000000002")
                .await
        );

        tokio::time::sleep(Duration::from_millis(600)).await;
        let sample = manager
            .sample("1f0a9c1e-0000-4000-8000-000000000002", None)
            .await
            .expect("running sample");
        assert_eq!(sample.status, "ONLINE");
        assert!(!sample.logs.is_empty(), "ping skriver till konsolen");
        assert!(sample.memory_used_mb.is_some());

        // Samma rader syns för den snabba vägen, och cursorn flyttar sig
        // bara över rader som faktiskt skickats.
        let server_id = "1f0a9c1e-0000-4000-8000-000000000002";
        let (lines, cursor) = manager
            .new_lines(server_id, None)
            .await
            .expect("console lines");
        assert_eq!(lines.len(), sample.logs.len());
        assert_eq!(cursor, sample.cursor);
        let (empty, same_cursor) = manager
            .new_lines(server_id, Some(cursor))
            .await
            .expect("console lines");
        assert!(empty.is_empty(), "inget nytt efter cursorn");
        assert_eq!(same_cursor, cursor);

        let stop = manager
            .stop(&json!({"server_id": "1f0a9c1e-0000-4000-8000-000000000002"}))
            .await
            .expect("stop");
        assert!(!stop.already_stopped);
        assert!(
            !manager
                .is_running("1f0a9c1e-0000-4000-8000-000000000002")
                .await
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_second_start_does_not_spawn_a_second_process() {
        let dir = std::env::temp_dir().join(format!("cp-process-twice-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");

        let spec = ProcessSpec::parse(&payload(json!({
            "server_id": "1f0a9c1e-0000-4000-8000-000000000003",
            "process": {
                "java_major": null, "native_binary": true,
                "command": ["ping.exe", "-n", "30", "127.0.0.1"],
                "port": 25598, "memory_mb": 256, "cpus": 1.0
            }
        })))
        .expect("valid payload");

        let manager = ProcessManager::new(dir.clone(), None, Duration::from_secs(1));
        let program = std::env::var_os("SystemRoot")
            .map(|root| PathBuf::from(root).join("System32").join("ping.exe"))
            .expect("SystemRoot");

        let first = manager
            .start_program(spec.clone(), program.clone(), dir.clone())
            .await
            .expect("first start");
        let second = manager
            .start_program(spec, program, dir.clone())
            .await
            .expect("second start");

        assert!(!first.already_running);
        assert!(second.already_running);

        manager.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn line(sequence: u64, text: &str) -> ConsoleLine {
        ConsoleLine {
            sequence,
            ts: rfc3339_from_unix(0),
            text: text.to_string(),
        }
    }

    #[test]
    fn the_console_window_only_returns_lines_after_the_cursor() {
        let buffer: VecDeque<ConsoleLine> = vec![line(1, "a"), line(2, "b"), line(3, "c")].into();

        let (all, cursor) = window_lines(&buffer, None);
        assert_eq!(all.len(), 3);
        assert_eq!(cursor, 3);

        let (new, cursor) = window_lines(&buffer, Some(2));
        assert_eq!(
            new,
            vec![("1970-01-01T00:00:00Z".to_string(), "c".to_string())]
        );
        assert_eq!(cursor, 3);

        // En cursor som redan är skickad ger inget — och flyttar sig inte.
        let (none, cursor) = window_lines(&buffer, Some(3));
        assert!(none.is_empty());
        assert_eq!(cursor, 3);
    }

    #[test]
    fn console_lines_lose_ansi_and_control_characters() {
        assert_eq!(
            clean_line("\u{1b}[32mDone\u{1b}[0m\r").as_deref(),
            Some("Done")
        );
        assert_eq!(clean_line("   "), None);
        assert_eq!(clean_line("keep\ttabs"), Some("keep\ttabs".to_string()));

        let long = "x".repeat(MAX_LOG_LINE_CHARS + 10);
        assert_eq!(
            clean_line(&long).map(|text| text.chars().count()),
            Some(MAX_LOG_LINE_CHARS)
        );
    }
}
