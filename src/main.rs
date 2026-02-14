use std::fs::OpenOptions;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use clap::Parser;

#[derive(Debug, Parser)]
#[command(name = "watchman-fanotify")]
#[command(about = "Watchman-compatible daemon and json client backed by watcher/fanotify")]
struct Cli {
    #[arg(long, default_value = "/tmp/watchman-fanotify.sock")]
    socket: PathBuf,

    #[arg(long)]
    serve: bool,

    #[arg(short = 'j', long = "json-command")]
    json_command: bool,

    #[arg(long, default_value_t = false)]
    no_spawn: bool,

    #[arg(long, default_value_t = 5000)]
    startup_timeout_ms: u64,

    #[arg(long)]
    pid_file: Option<PathBuf>,
}

fn default_pid_file(sock: &Path) -> PathBuf {
    let name = sock
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("watchman-fanotify.sock");
    sock.with_file_name(format!("{name}.pid"))
}

fn default_lock_file(sock: &Path) -> PathBuf {
    let name = sock
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("watchman-fanotify.sock");
    sock.with_file_name(format!("{name}.startup.lock"))
}

fn run_json_client(cli: &Cli) -> anyhow::Result<()> {
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .map_err(|e| anyhow::anyhow!("read stdin json command: {e}"))?;
    let input = input.trim();
    if input.is_empty() {
        return Err(anyhow::anyhow!(
            "expected json command on stdin for -j mode"
        ));
    }

    if let Ok(response) = send_json_command(&cli.socket, input) {
        println!("{response}");
        return Ok(());
    }

    if cli.no_spawn {
        return Err(anyhow::anyhow!(
            "failed to connect to daemon at {}; spawn disabled by --no-spawn",
            cli.socket.display()
        ));
    }

    ensure_server_running(cli)?;
    let response = send_json_command(&cli.socket, input)?;
    println!("{response}");
    Ok(())
}

fn send_json_command(sock: &Path, input: &str) -> anyhow::Result<String> {
    let mut stream = UnixStream::connect(sock)
        .map_err(|e| anyhow::anyhow!("connect {}: {e}", sock.display()))?;
    stream
        .write_all(input.as_bytes())
        .map_err(|e| anyhow::anyhow!("write json command: {e}"))?;
    stream
        .write_all(b"\n")
        .map_err(|e| anyhow::anyhow!("write newline: {e}"))?;
    stream.flush().map_err(|e| anyhow::anyhow!("flush: {e}"))?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|e| anyhow::anyhow!("read response: {e}"))?;
    if line.trim().is_empty() {
        return Err(anyhow::anyhow!("empty response from daemon"));
    }
    Ok(line.trim().to_string())
}

fn ensure_server_running(cli: &Cli) -> anyhow::Result<()> {
    if cli.socket.exists() {
        return Ok(());
    }

    let timeout = Duration::from_millis(cli.startup_timeout_ms);
    let deadline = Instant::now() + timeout;
    let lock_file = default_lock_file(&cli.socket);
    let mut lock_acquired = false;
    let lock_handle = loop {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_file)
        {
            Ok(file) => {
                lock_acquired = true;
                break Some(file);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                if cli.socket.exists() {
                    break None;
                }
                if Instant::now() >= deadline {
                    return Err(anyhow::anyhow!(
                        "timed out waiting for startup lock {}",
                        lock_file.display()
                    ));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(err) => {
                return Err(anyhow::anyhow!(
                    "failed to create startup lock {}: {err}",
                    lock_file.display()
                ));
            }
        }
    };

    if lock_acquired {
        spawn_server_process(cli)?;
        wait_for_socket(&cli.socket, timeout)?;
    } else {
        wait_for_socket(&cli.socket, timeout)?;
    }

    drop(lock_handle);
    let _ = std::fs::remove_file(&lock_file);
    Ok(())
}

fn spawn_server_process(cli: &Cli) -> anyhow::Result<()> {
    let exe = std::env::current_exe().map_err(|e| anyhow::anyhow!("current_exe: {e}"))?;
    let pid_file = cli
        .pid_file
        .clone()
        .unwrap_or_else(|| default_pid_file(&cli.socket));

    Command::new(exe)
        .arg("--serve")
        .arg("--socket")
        .arg(&cli.socket)
        .arg("--pid-file")
        .arg(&pid_file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| anyhow::anyhow!("spawn daemon: {e}"))?;
    Ok(())
}

fn wait_for_socket(sock: &Path, timeout: Duration) -> anyhow::Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        if sock.exists() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(anyhow::anyhow!(
                "timed out waiting for daemon socket {}",
                sock.display()
            ));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    if cli.json_command {
        return run_json_client(&cli);
    }
    let _serve_mode = cli.serve;

    let pid_file = cli
        .pid_file
        .clone()
        .unwrap_or_else(|| default_pid_file(&cli.socket));
    std::fs::write(&pid_file, std::process::id().to_string())
        .map_err(|e| anyhow::anyhow!("write pid file {}: {e}", pid_file.display()))?;

    println!("watchman-fanotify listening on {}", cli.socket.display());
    watchman_fanotify::server::serve(&cli.socket).await
}
