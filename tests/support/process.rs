use std::env;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use monitor_hub_sdk::{MAGIC_COOKIE_KEY, MAGIC_COOKIE_VALUE};
use serde_json::Value;

pub const COOKIE: (&str, &str) = (MAGIC_COOKIE_KEY, MAGIC_COOKIE_VALUE);

const HANDSHAKE_LIMIT: Duration = Duration::from_secs(30);
const PIPE_LIMIT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(10);

pub struct RunningMonitor {
    pub child: Child,
    pub socket: PathBuf,
    output: Output,
}

pub struct Exited {
    pub status: ExitStatus,
    pub stdout: String,
    pub stderr: String,
}

pub struct RawExited {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub elapsed: Duration,
}

struct Output {
    first_line: Receiver<String>,
    stdout: Receiver<String>,
    stderr: Receiver<String>,
}

pub fn spawn_monitor(env: &[(&str, &str)]) -> RunningMonitor {
    let mut with_cookie = vec![COOKIE];
    with_cookie.extend_from_slice(env);
    let mut spawned = start(&["monitor"], &with_cookie);
    let Ok(line) = spawned.output.first_line.recv_timeout(HANDSHAKE_LIMIT) else {
        spawned.fail("the monitor printed no handshake line within 30 seconds");
    };
    let Some(socket) = handshake_socket(&line) else {
        spawned.fail(&format!(
            "the first stdout line is not a handshake: {line:?}"
        ));
    };
    spawned.socket = socket;
    spawned
}

pub fn run_monitor(args: &[&str], env: &[(&str, &str)], limit: Duration) -> Exited {
    start(args, env).exit_within(limit)
}

pub fn run_limited(mut command: Command, limit: Duration) -> RawExited {
    let started = Instant::now();
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start the program");
    let stdout = read_bytes(child.stdout.take().expect("piped stdout"));
    let stderr = read_bytes(child.stderr.take().expect("piped stderr"));
    let deadline = started + limit;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return RawExited {
                status,
                elapsed: started.elapsed(),
                stdout: collected_bytes(&stdout),
                stderr: collected_bytes(&stderr),
            };
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let stderr = collected_bytes(&stderr);
            panic!(
                "the program did not exit within {limit:?}\nstderr:\n{}",
                String::from_utf8_lossy(&stderr)
            );
        }
        thread::sleep(POLL);
    }
}

pub fn run_exact(
    args: &[&str],
    env: &[(OsString, OsString)],
    workdir: &Path,
    limit: Duration,
) -> RawExited {
    let mut command = Command::new(env!("CARGO_BIN_EXE_diario-alerr"));
    command
        .args(args)
        .env_clear()
        .envs(env.iter().cloned())
        .current_dir(workdir);
    run_limited(command, limit)
}

pub fn terminate(child: &mut Child) {
    let status = send_term(child).expect("run kill");
    assert!(status.success(), "kill -TERM failed: {status}");
}

fn send_term(child: &Child) -> std::io::Result<ExitStatus> {
    Command::new("sh")
        .args(["-c", "kill -TERM \"$1\"", "sh", &child.id().to_string()])
        .status()
}

pub fn require_sh() -> bool {
    let installed = Command::new("sh")
        .args(["-c", "command -v kill"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if installed {
        return true;
    }
    if env::var_os("CI").is_some_and(|value| !value.is_empty()) {
        panic!("sh with kill is required when CI is set");
    }
    eprintln!("skipping: sh with kill is not available");
    false
}

pub fn error_lines(stderr: &str) -> Vec<Value> {
    stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|entry| entry["@level"] == "error")
        .collect()
}

impl RunningMonitor {
    pub fn exit_within(&mut self, limit: Duration) -> Exited {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(status) = self.child.try_wait().expect("poll the monitor") {
                return Exited {
                    status,
                    stdout: collected(&self.output.stdout),
                    stderr: collected(&self.output.stderr),
                };
            }
            if Instant::now() >= deadline {
                self.fail(&format!("the monitor did not exit within {limit:?}"));
            }
            thread::sleep(POLL);
        }
    }

    fn fail(&mut self, problem: &str) -> ! {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let stderr = collected(&self.output.stderr);
        panic!("{problem}\nmonitor stderr:\n{stderr}");
    }
}

impl Drop for RunningMonitor {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start(args: &[&str], env: &[(&str, &str)]) -> RunningMonitor {
    spawn(
        Command::new(env!("CARGO_BIN_EXE_diario-alerr")).args(args),
        env,
    )
}

fn spawn(command: &mut Command, env: &[(&str, &str)]) -> RunningMonitor {
    let mut child = command
        .env_clear()
        .env("PATH", env::var_os("PATH").unwrap_or_default())
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start the program");
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let (first_line, stdout) = read_stdout(stdout);
    RunningMonitor {
        child,
        socket: PathBuf::new(),
        output: Output {
            first_line,
            stdout,
            stderr: read_all(stderr),
        },
    }
}

fn read_stdout(stdout: impl Read + Send + 'static) -> (Receiver<String>, Receiver<String>) {
    let (first_sender, first_line) = mpsc::channel();
    let (all_sender, all) = mpsc::channel();
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut text = String::new();
        let _ = reader.read_line(&mut text);
        let _ = first_sender.send(text.clone());
        let _ = reader.read_to_string(&mut text);
        let _ = all_sender.send(text);
    });
    (first_line, all)
}

fn read_all(pipe: impl Read + Send + 'static) -> Receiver<String> {
    let (sender, text) = mpsc::channel();
    thread::spawn(move || {
        let mut all = String::new();
        let _ = BufReader::new(pipe).read_to_string(&mut all);
        let _ = sender.send(all);
    });
    text
}

fn read_bytes(pipe: impl Read + Send + 'static) -> Receiver<Vec<u8>> {
    let (sender, bytes) = mpsc::channel();
    thread::spawn(move || {
        let mut all = Vec::new();
        let _ = BufReader::new(pipe).read_to_end(&mut all);
        let _ = sender.send(all);
    });
    bytes
}

fn collected_bytes(bytes: &Receiver<Vec<u8>>) -> Vec<u8> {
    bytes
        .recv_timeout(PIPE_LIMIT)
        .unwrap_or_else(|_| b"<the pipe stayed open>".to_vec())
}

fn collected(text: &Receiver<String>) -> String {
    text.recv_timeout(PIPE_LIMIT)
        .unwrap_or_else(|_| "<the pipe stayed open>".to_owned())
}

fn handshake_socket(line: &str) -> Option<PathBuf> {
    let fields: Vec<&str> = line.trim().split('|').collect();
    let ["1", "1", "unix", socket, "grpc"] = fields[..] else {
        return None;
    };
    Some(PathBuf::from(socket))
}
