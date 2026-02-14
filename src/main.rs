use std::path::PathBuf;

use clap::Parser;

#[derive(Debug, Parser)]
#[command(name = "watchman-fanotify")]
#[command(about = "Watchman-compatible daemon backed by watcher/fanotify")]
struct Cli {
    #[arg(long, default_value = "/tmp/watchman-fanotify.sock")]
    socket: PathBuf,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    println!("watchman-fanotify listening on {}", cli.socket.display());
    watchman_fanotify::server::serve(&cli.socket).await
}
