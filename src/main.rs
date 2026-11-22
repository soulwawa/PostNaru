use clap::{Parser, Subcommand};
use postnaru::{
    config::{Config, private_write_new},
    engine,
    error::{Error, Result},
    gmail::Backend,
    now, oauth,
    source::{Naver, Source},
    state::{self, State},
};
use std::{path::PathBuf, time::Duration};

#[derive(Parser)]
#[command(version, about = "Conservative Naver IMAP → Gmail bridge")]
struct Cli {
    #[arg(long, global = true, default_value = "/etc/postnaru/config.toml")]
    config: PathBuf,
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    /// Validate local configuration only; never connect or create state.
    CheckConfig,
    /// Authenticate and read mailbox snapshots; no mail, label or state writes.
    Check,
    /// Establish persistent activation boundaries; does not copy mail.
    Activate,
    /// Explicitly establish a boundary for a newly allowlisted folder.
    AddFolder { name: String },
    /// One synchronization cycle (remote writes).
    Once {
        #[arg(long)]
        max_copies: Option<usize>,
    },
    /// Poll until SIGTERM/SIGINT (remote writes).
    Run,
    /// Read local counts, errors, process lock and last success.
    Status,
    /// Check recent successful sync; --liveness checks only the process lock.
    Health {
        #[arg(long)]
        liveness: bool,
    },
    /// With the service stopped, make a consistent DB + identity backup.
    Backup {
        #[arg(long)]
        output: PathBuf,
    },
    /// Interactive Desktop OAuth using a loopback callback, no mail writes.
    Authorize {
        #[arg(long)]
        client_file: PathBuf,
        #[arg(long)]
        output: PathBuf,
        /// Loopback callback port; publish the same port on the Docker host.
        #[arg(long, default_value_t = 8765, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
}

#[tokio::main]
async fn main() {
    if let Err(error) = execute(Cli::parse()).await {
        eprintln!("{{\"error\":\"{}\"}}", error.0);
        std::process::exit(1);
    }
}

async fn execute(cli: Cli) -> Result<()> {
    if let Command::Authorize {
        client_file,
        output,
        port,
    } = &cli.command
    {
        return oauth::authorize(client_file, output, *port).await;
    }
    let config = Config::load(&cli.config)?;
    match cli.command {
        Command::CheckConfig => {
            if config.uses_env_credentials() {
                Naver::new(&config)?;
                Backend::new(&config)?;
            }
            println!("{{\"config\":\"valid\"}}");
            Ok(())
        }
        Command::Check => {
            let mut source = Naver::new(&config)?;
            let mut dest = Backend::new(&config)?;
            engine::check_identity(&mut dest, &config).await?;
            let mut zero_uidvalidity_folders = 0;
            for name in &config.folders {
                if source.snapshot(name).await?.epoch == 0 {
                    zero_uidvalidity_folders += 1;
                }
            }
            println!(
                "{{\"read_only_check\":\"passed\",\"write_permissions_tested\":false,\"zero_uidvalidity_folders\":{zero_uidvalidity_folders}}}"
            );
            Ok(())
        }
        Command::Status | Command::Health { .. } => {
            let state = State::open(&config.state_dir, &config.binding(), true)?;
            let running = state::is_running(&config.state_dir)?;
            if let Command::Health { liveness } = cli.command {
                let last = state
                    .get("last_success")?
                    .and_then(|v| v.parse::<i64>().ok())
                    .unwrap_or(0);
                if !running
                    || (!liveness
                        && (now() - last > (config.poll_seconds * 3 + 60) as i64
                            || state.get("last_error")?.is_some_and(|s| !s.is_empty())))
                {
                    return Err(Error("unhealthy"));
                }
            } else {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&state.status(running)?)
                        .map_err(|_| Error("status-serialize"))?
                );
            }
            Ok(())
        }
        Command::Activate => {
            state::prepare_dir(&config.state_dir)?;
            let _lock = state::lock(&config.state_dir)?;
            let mut dest = Backend::new(&config)?;
            engine::check_identity(&mut dest, &config).await?;
            let mut source = Naver::new(&config)?;
            let state = State::for_activation(&config.state_dir, &config.binding())?;
            engine::activate(&state, &mut source, &config, now()).await?;
            println!("{{\"activation\":\"saved\",\"remote_writes\":0}}");
            Ok(())
        }
        Command::AddFolder { name } => {
            if !config.folders.contains(&name) {
                return Err(Error("folder-not-allowlisted"));
            }
            let _lock = state::lock(&config.state_dir)?;
            let state = State::open(&config.state_dir, &config.binding(), false)?;
            let mut dest = Backend::new(&config)?;
            engine::check_identity(&mut dest, &config).await?;
            engine::add_folder(&state, &mut Naver::new(&config)?, &name, now()).await
        }
        Command::Backup { output } => {
            let _lock = state::lock(&config.state_dir)?;
            let state = State::open(&config.state_dir, &config.binding(), true)?;
            if output.exists() {
                return Err(Error("backup-output-exists"));
            }
            state::prepare_dir(&output)?;
            private_write_new(&output.join("postnaru.db"), &[])?;
            state.db.backup(
                rusqlite::MAIN_DB,
                output.join("postnaru.db"),
                rusqlite::backup::NO_PROGRESS,
            )?;
            private_write_new(
                &output.join("identity"),
                std::fs::read(config.state_dir.join("identity"))?.as_slice(),
            )?;
            std::fs::File::open(output.join("postnaru.db"))?.sync_all()?;
            println!("{{\"backup\":\"saved\"}}");
            Ok(())
        }
        Command::Once { .. } | Command::Run => {
            state::prepare_dir(&config.state_dir)?;
            let _lock = state::lock(&config.state_dir)?;
            let mut state = State::open(&config.state_dir, &config.binding(), false)?;
            let mut source = Naver::new(&config)?;
            let mut dest = Backend::new(&config)?;
            if let Command::Once { max_copies } = cli.command {
                let limit = max_copies.unwrap_or(config.max_copies_per_cycle);
                if limit == 0 || limit > config.max_copies_per_cycle {
                    return Err(Error("invalid-copy-limit"));
                }
                let report =
                    engine::cycle(&mut state, &mut source, &mut dest, &config, now(), limit)
                        .await?;
                println!(
                    "{}",
                    serde_json::to_string(&report).map_err(|_| Error("report-serialize"))?
                );
                if report.problems > 0 {
                    return Err(Error("cycle-has-pending-problems"));
                }
                return Ok(());
            }
            let shutdown = shutdown();
            tokio::pin!(shutdown);
            let mut failures = 0;
            loop {
                let result = tokio::select! {
                    result=engine::cycle(&mut state,&mut source,&mut dest,&config,now(),config.max_copies_per_cycle)=>result,
                    _=&mut shutdown=>break,
                };
                let delay = match result {
                    Ok(report) => {
                        println!(
                            "{}",
                            serde_json::to_string(&report)
                                .map_err(|_| Error("report-serialize"))?
                        );
                        failures = 0;
                        config.poll_seconds
                    }
                    Err(e) => {
                        if e.fatal() {
                            return Err(e);
                        }
                        state.set("last_error", e.0)?;
                        eprintln!("{{\"cycle_error\":\"{}\"}}", e.0);
                        failures += 1;
                        e.delay(failures).max(config.poll_seconds as i64) as u64
                    }
                };
                tokio::select! {_=tokio::time::sleep(Duration::from_secs(delay))=>{}, _=&mut shutdown=>break}
            }
            println!("{{\"process\":\"stopped\"}}");
            Ok(())
        }
        Command::Authorize { .. } => unreachable!(),
    }
}

async fn shutdown() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("signal handler");
    tokio::select! {_=term.recv()=>{}, _=tokio::signal::ctrl_c()=>{}}
}
