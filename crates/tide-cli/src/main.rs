//! `tide` — the command line face of the daemon.
//!
//! Every subcommand talks to the daemon over IPC; the CLI never downloads
//! anything itself. That is what lets a browser-captured download keep running
//! after the terminal, the browser or the SSH session goes away.
//!
//! `tide` starts the daemon on demand, so `tide add URL` works in a fresh
//! session without any setup.

use std::io::IsTerminal;
use std::time::Duration;

use clap::{Parser, Subcommand};
use serde_json::Value;
use tide_core::{human_bytes, human_eta, human_speed};
use tide_ipc::spawn;
use tide_ipc::{methods, AddParams, ApiError, Client, JobStatus, JobView};

#[derive(Parser, Debug)]
#[command(
    name = "tide",
    version,
    about = "Tide — fast, resumable, multi-connection download manager",
    subcommand_required = true,
    arg_required_else_help = true
)]
struct Cli {
    /// Machine-readable JSON output.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Queue one or more URLs for download.
    #[command(alias = "a")]
    Add {
        #[arg(required = true, value_name = "URL")]
        urls: Vec<String>,
        /// Destination directory (default: settings.download_dir).
        #[arg(short = 'd', long)]
        dir: Option<String>,
        /// Explicit filename (single URL only).
        #[arg(short = 'n', long)]
        name: Option<String>,
        /// Connections for this job (a multiple of 4 from 4 to 32).
        #[arg(short = 'c', long)]
        connections: Option<u32>,
        /// File-type category sub-directory (overrides the auto-detected one).
        #[arg(long)]
        category: Option<String>,
        /// HTTP Referer sent with every request.
        #[arg(long)]
        referer: Option<String>,
        /// Cookie header sent with every request.
        #[arg(long)]
        cookie: Option<String>,
        /// Extra header, `Name: value` (repeatable).
        #[arg(short = 'H', long = "header", value_name = "NAME: VALUE")]
        headers: Vec<String>,
        /// Queue without starting.
        #[arg(long)]
        paused: bool,
    },

    /// List jobs (newest first).
    #[command(alias = "list")]
    Ls {
        /// Only show jobs in this state.
        #[arg(long, value_name = "STATUS")]
        status: Option<String>,
    },

    /// Pause one or more jobs (any in-flight bytes are kept).
    Pause {
        #[arg(required = true)]
        ids: Vec<String>,
    },

    /// Resume one or more paused jobs.
    Resume {
        #[arg(required = true)]
        ids: Vec<String>,
    },

    /// Throw away progress and start again.
    Retry {
        #[arg(required = true)]
        ids: Vec<String>,
    },

    /// Stop a job and mark it cancelled (drops resumable progress).
    #[command(alias = "c")]
    Cancel {
        #[arg(required = true)]
        ids: Vec<String>,
    },

    /// Remove jobs from the queue.
    #[command(alias = "rm")]
    Remove {
        #[arg(required = true)]
        ids: Vec<String>,
        /// Also delete downloaded/partial files from disk.
        #[arg(long)]
        delete: bool,
    },

    /// Live-updating table of every job.
    Watch,

    /// Aggregate speed and job counts.
    Stats,

    /// Read or change settings.
    Settings {
        /// Apply a change, `key=value` (repeatable).
        #[arg(long, value_name = "KEY=VALUE")]
        set: Vec<String>,
    },

    /// Open a finished file's directory.
    Open { id: String },

    /// Check whether the daemon is reachable.
    Ping,

    /// Control the background daemon.
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
}

#[derive(Subcommand, Debug)]
enum DaemonAction {
    /// Start the daemon if it is not running.
    Start,
    /// Ask the daemon to flush state and exit.
    Stop,
    /// Show endpoint, pid and version.
    Status,
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    match run(cli).await {
        Ok(()) => {}
        Err(err) => {
            eprintln!("tide: {err}");
            std::process::exit(1);
        }
    }
}

async fn run(cli: Cli) -> Result<(), ApiError> {
    let json = cli.json;
    match cli.command {
        Command::Add {
            urls,
            dir,
            name,
            connections,
            category,
            referer,
            cookie,
            headers,
            paused,
        } => {
            if name.is_some() && urls.len() > 1 {
                return Err(ApiError::invalid_params(
                    "--name only makes sense with a single URL",
                ));
            }
            let extra = parse_headers(&headers)?;
            let mut client = connect().await?;
            for url in urls {
                let mut all = extra.clone();
                if let Some(referer) = &referer {
                    all.insert("Referer".to_string(), referer.clone());
                }
                if let Some(cookie) = &cookie {
                    all.insert("Cookie".to_string(), cookie.clone());
                }
                let params = AddParams {
                    url,
                    filename: name.clone(),
                    dir: dir.clone(),
                    category: category.clone(),
                    headers: if all.is_empty() { None } else { Some(all) },
                    connections,
                    start: if paused { Some(false) } else { None },
                };
                let job = client.add(&params).await?;
                if json {
                    println!("{}", serde_json::to_string(&job).unwrap_or_default());
                } else {
                    println!(
                        "added  {}  {}  ->  {}",
                        job.id,
                        job.status,
                        job.dest
                    );
                }
            }
            Ok(())
        }

        Command::Ls { status } => {
            let mut client = connect().await?;
            let mut jobs = client.list().await?;
            if let Some(filter) = status {
                let filter = filter.to_ascii_lowercase();
                jobs.retain(|job| job.status.as_str() == filter);
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&jobs).unwrap_or_default());
            } else {
                print_table(&jobs);
            }
            Ok(())
        }

        Command::Pause { ids } => {
            let mut client = connect().await?;
            for id in ids {
                let job = client.pause(&id).await?;
                println!("paused  {}  {}", job.id, job.filename);
            }
            Ok(())
        }

        Command::Resume { ids } => {
            let mut client = connect().await?;
            for id in ids {
                let job = client.resume(&id).await?;
                println!("resumed {}  {}", job.id, job.filename);
            }
            Ok(())
        }

        Command::Retry { ids } => {
            let mut client = connect().await?;
            for id in ids {
                let job = client.retry(&id).await?;
                println!("retrying {}  {}", job.id, job.filename);
            }
            Ok(())
        }

        Command::Cancel { ids } => {
            let mut client = connect().await?;
            for id in ids {
                let job = client.cancel(&id).await?;
                println!("cancelled {}  {}", job.id, job.filename);
            }
            Ok(())
        }

        Command::Remove { ids, delete } => {
            let mut client = connect().await?;
            for id in ids {
                client.remove(&id, delete).await?;
                println!("removed {id}{}", if delete { " (files deleted)" } else { "" });
            }
            Ok(())
        }

        Command::Watch => watch().await,

        Command::Stats => {
            let mut client = connect().await?;
            let stats = client.stats().await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&stats).unwrap_or_default());
            } else {
                println!(
                    "{}  ·  {} active of {} jobs  ·  {} total",
                    human_speed(stats.speed_bps),
                    stats.active_jobs,
                    stats.total_jobs,
                    human_bytes(stats.downloaded_bytes)
                );
            }
            Ok(())
        }

        Command::Settings { set } => {
            let mut client = connect().await?;
            if set.is_empty() {
                let settings = client.settings().await?;
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&settings).unwrap_or_default()
                    );
                } else {
                    print_settings(&settings);
                }
                return Ok(());
            }
            let mut patch = serde_json::Map::new();
            for assignment in set {
                let (key, value) = assignment.split_once('=').ok_or_else(|| {
                    ApiError::invalid_params(format!("expected key=value, got `{assignment}`"))
                })?;
                patch.insert(key.trim().to_string(), parse_value(value.trim()));
            }
            let settings = client.set_settings(Value::Object(patch)).await?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&settings).unwrap_or_default()
                );
            } else {
                print_settings(&settings);
            }
            Ok(())
        }

        Command::Open { id } => {
            let mut client = connect().await?;
            let job = client.get(&id).await?;
            let path = std::path::PathBuf::from(&job.dest);
            let target = path.parent().unwrap_or(&path).to_path_buf();
            spawn::reveal(&path).map_err(|e| ApiError::new("io", e.to_string()))?;
            println!("opened {}", target.display());
            Ok(())
        }

        Command::Ping => {
            let mut client = connect().await?;
            let info = client.ping().await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&info).unwrap_or_default());
            } else {
                println!(
                    "tide {} · pid {} · protocol {} · up {}s · {}",
                    info.version, info.pid, info.protocol, info.uptime_secs, info.endpoint
                );
            }
            Ok(())
        }

        Command::Daemon { action } => match action {
            DaemonAction::Start => {
                spawn::ensure_daemon(Duration::from_secs(8)).await?;
                let mut client = Client::connect().await?;
                let info = client.ping().await?;
                println!("daemon ready at {}", info.endpoint);
                Ok(())
            }
            DaemonAction::Stop => {
                let mut client = connect().await?;
                client.call(methods::SHUTDOWN, Value::Null).await?;
                println!("daemon stopped");
                Ok(())
            }
            DaemonAction::Status => {
                let mut client = Client::connect().await.map_err(|_| {
                    ApiError::new("not_running", "the daemon is not running")
                })?;
                let info = client.ping().await?;
                println!(
                    "running · pid {} · {} · up {}s",
                    info.pid, info.endpoint, info.uptime_secs
                );
                Ok(())
            }
        },
    }
}

async fn connect() -> Result<Client, ApiError> {
    spawn::ensure_daemon(Duration::from_secs(6)).await?;
    Client::connect().await
}

fn parse_headers(input: &[String]) -> Result<std::collections::BTreeMap<String, String>, ApiError> {
    let mut map = std::collections::BTreeMap::new();
    for header in input {
        let (name, value) = header.split_once(':').ok_or_else(|| {
            ApiError::invalid_params(format!("expected `Name: value`, got `{header}`"))
        })?;
        map.insert(name.trim().to_string(), value.trim().to_string());
    }
    Ok(map)
}

fn parse_value(raw: &str) -> Value {
    if let Ok(value) = serde_json::from_str::<Value>(raw) {
        return value;
    }
    Value::String(raw.to_string())
}

fn print_table(jobs: &[JobView]) {
    if jobs.is_empty() {
        println!("no jobs. Add one with `tide add <url>`.");
        return;
    }
    let tty = std::io::stdout().is_terminal();
    println!(
        "{:<9} {:<12} {:>7} {:>11} {:>11} {:>8}  {}",
        "ID", "STATUS", "%", "SIZE", "SPEED", "LEFT", "NAME"
    );
    for job in jobs {
        let pct = if job.total_bytes > 0 {
            format!("{:.1}", job.progress() * 100.0)
        } else {
            "--".to_string()
        };
        let size = human_bytes(if job.total_bytes > 0 {
            job.total_bytes
        } else {
            job.downloaded_bytes
        });
        let speed = if job.status == JobStatus::Downloading {
            human_speed(job.speed_bps)
        } else {
            "-".to_string()
        };
        let left = if job.status == JobStatus::Downloading {
            human_eta(job.eta_secs)
        } else {
            "-".to_string()
        };
        let name = if job.filename.chars().count() > 48 {
            let mut truncated: String = job.filename.chars().take(45).collect();
            truncated.push_str("...");
            truncated
        } else {
            job.filename.clone()
        };
        println!(
            "{:<9} {:<12} {:>7} {:>11} {:>11} {:>8}  {}",
            job.id,
            paint(status_text(job.status), status_color(job.status), tty),
            pct,
            size,
            speed,
            left,
            name
        );
        if let Some(error) = &job.error {
            println!("          └─ {error}");
        }
    }
}

async fn watch() -> Result<(), ApiError> {
    let mut client = connect().await?;
    let tty = std::io::stdout().is_terminal();
    loop {
        let jobs = client.list().await?;
        if tty {
            print!("\x1b[2J\x1b[H");
        }
        let stats = client.stats().await?;
        println!(
            "Tide · {} · {} active / {} jobs · {}",
            human_speed(stats.speed_bps),
            stats.active_jobs,
            stats.total_jobs,
            if tty { "Ctrl-C to detach (downloads continue)" } else { "" }
        );
        println!();
        print_table(&jobs);
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
        }
    }
    Ok(())
}

fn print_settings(settings: &tide_ipc::Settings) {
    println!("download_dir        {}", settings.download_dir);
    println!("max_connections     {}", settings.max_connections);
    println!("max_concurrent_jobs {}", settings.max_concurrent_jobs);
    println!("speed_limit_bps     {}", settings.speed_limit_bps);
    println!("min_segment_bytes   {}", settings.min_segment_bytes);
    println!("auto_resume         {}", settings.auto_resume);
    println!("notify_on_complete  {}", settings.notify_on_complete);
    println!("user_agent          {}", settings.user_agent);
}

fn status_text(status: JobStatus) -> &'static str {
    match status {
        JobStatus::Queued => "queued",
        JobStatus::Connecting => "connecting",
        JobStatus::Downloading => "downloading",
        JobStatus::Paused => "paused",
        JobStatus::Completed => "done",
        JobStatus::Failed => "failed",
        JobStatus::Cancelled => "cancelled",
    }
}

fn status_color(status: JobStatus) -> &'static str {
    match status {
        JobStatus::Downloading => "32",
        JobStatus::Completed => "36",
        JobStatus::Failed => "31",
        JobStatus::Paused => "33",
        JobStatus::Cancelled => "90",
        _ => "90",
    }
}

fn paint(text: &str, color: &str, tty: bool) -> String {
    if tty {
        format!("\x1b[{color}m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

#[allow(dead_code)]
fn json_lines(value: &impl serde::Serialize) -> String {
    serde_json::to_string(value).unwrap_or_default()
}
