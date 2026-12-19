use clap::{Parser, Subcommand};
use postnaru::{
    config::{Config, DEFAULT_GMAIL_LABEL, mailbox_name, private_write_new},
    engine,
    error::{Error, Result},
    gmail::Backend,
    now, oauth, onboarding, progress,
    source::Naver,
    state::{self, State},
};
use std::{io::IsTerminal, path::PathBuf, time::Duration};

#[derive(Parser)]
#[command(version, about = "Conservative Naver IMAP → Gmail bridge")]
struct Cli {
    #[arg(long, global = true, default_value = "/etc/postnaru/config.toml")]
    config: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(clap::Args, Clone, Copy)]
struct Output {
    /// 터미널이 아닌 곳에서도 한국어로 안내합니다.
    #[arg(long, conflicts_with = "json")]
    human: bool,
    /// 터미널에서도 자동화용 JSON을 출력합니다.
    #[arg(long)]
    json: bool,
}
impl Output {
    fn human(self) -> bool {
        self.human || (!self.json && std::io::stdout().is_terminal())
    }
}

#[derive(Subcommand)]
enum Command {
    /// Validate local configuration only; never connect or create state.
    CheckConfig(Output),
    /// Preview unread and first-import counts per mailbox, without writing mail or state.
    Check,
    /// Confirm the first activation in a terminal. Does not copy mail.
    Activate {
        /// Resume an already active, validated volume.
        #[arg(long)]
        if_needed: bool,
        /// Required for first activation. Select mailboxes and confirm the preview.
        #[arg(long)]
        interactive: bool,
    },
    /// Explicitly establish a boundary for a newly allowlisted folder.
    AddFolder { name: String },
    /// Clear saved onboarding choices and reopen the wizard with the installation defaults. Keeps mail history.
    ResetOnboarding,
    /// Show or change the label used for future mail, without connecting to either account.
    Label {
        #[arg(conflicts_with_all = ["off", "default"])]
        name: Option<String>,
        #[arg(long, conflicts_with = "default")]
        off: bool,
        #[arg(long)]
        default: bool,
    },
    /// One synchronization cycle (remote writes).
    Once {
        #[arg(long)]
        max_copies: Option<usize>,
    },
    /// Poll until SIGTERM/SIGINT (remote writes).
    Run {
        /// 터미널 없이 실행할 때도 동기화 로그를 한국어로 표시합니다.
        #[arg(long)]
        human: bool,
    },
    /// 실행 중인 동기화의 진행 화면을 엽니다.
    Monitor,
    /// 연동을 멈춘 뒤 도착을 확인하지 못했거나 형식 문제로 건너뛴 한 통을 복구합니다.
    Recover,
    /// Read local counts, errors, process lock and last success.
    Status(Output),
    /// Check recent success or active sync progress; --liveness checks only the process lock.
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
        /// Loopback callback port. Run authorize on the same host as the browser.
        #[arg(long, default_value_t = 8765, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let human_logs =
        matches!(cli.command, Command::Run { human } if human || std::io::stdout().is_terminal());
    let monitor = matches!(cli.command, Command::Monitor);
    let diagnostic = match &cli.command {
        Command::Recover => Some("메일을 복구할 수 없습니다"),
        Command::CheckConfig(out) if out.human() => Some("설정을 확인해 주세요"),
        Command::Status(out) if out.human() => Some("연동 상태를 확인할 수 없습니다"),
        _ => None,
    };
    let setup_terminal = matches!(cli.command, Command::Activate { .. } | Command::Check)
        && std::io::stdout().is_terminal();
    if let Err(error) = execute(cli, human_logs).await {
        if monitor {
            eprintln!("{}", error.progress_message());
            std::process::exit(if error.0 == "monitor-stopped" { 4 } else { 3 });
        }
        if error.0 == "onboarding-cancelled" {
            eprintln!("시작을 취소했습니다.");
            std::process::exit(130);
        }
        if matches!(
            error.0,
            "onboarding-terminal-required" | "onboarding-confirmation-required"
        ) {
            eprintln!("첫 연동은 터미널에서 ./scripts/start.sh 를 실행해 선택하고 시작하세요.");
        }
        if let Some(title) = diagnostic {
            eprintln!(
                "{title}\n  {}\n  진단 코드 · {}",
                error.progress_message(),
                error.0
            );
        } else if setup_terminal {
            if !matches!(
                error.0,
                "onboarding-terminal-required" | "onboarding-confirmation-required"
            ) {
                eprintln!(
                    "\n  연결 설정을 마치지 못했습니다.\n  {}",
                    error.progress_message()
                );
            }
        } else if human_logs {
            eprintln!("동기화가 중지되었습니다. {}", error.progress_message());
        } else {
            eprintln!("{{\"error\":\"{}\"}}", error.0);
        }
        std::process::exit(1);
    }
}

async fn execute(cli: Cli, human_logs: bool) -> Result<()> {
    if let Command::Authorize {
        client_file,
        output,
        port,
    } = &cli.command
    {
        return oauth::authorize(client_file, output, *port).await;
    }
    let mut config = Config::load(&cli.config)?;
    match cli.command {
        Command::Recover => {
            if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
                return Err(Error("recovery-terminal-required"));
            }
            let _lock = state::lock(&config.state_dir)?;
            let state = State::open(&config.state_dir, &config, false)?;
            let mut source = Naver::new(&config)?;
            postnaru::recovery::choose(
                &state,
                &config,
                &mut source,
                &mut std::io::stdin().lock(),
                &mut std::io::stdout(),
            )
            .await
        }
        Command::Monitor => {
            let can_stop =
                std::env::var("POSTNARU_MONITOR_CONTROL").as_deref() == Ok("docker-stop");
            if let progress::MonitorExit::StopRequested =
                progress::monitor(&config, can_stop).await?
            {
                // The launcher owns the Docker connection and the ID of the displayed container.
                std::process::exit(20);
            }
            Ok(())
        }
        Command::CheckConfig(out) => {
            if config.uses_env_credentials() {
                Naver::new(&config)?;
                Backend::new(&config)?;
            }
            if out.human() {
                println!("설정 형식을 확인했습니다. 메일 서버 로그인은 check로 확인하세요.");
            } else {
                println!("{{\"config\":\"valid\"}}");
            }
            Ok(())
        }
        Command::Check => {
            // A fresh or empty volume is valid. A populated one must belong to this account pair.
            State::already_active(&config.state_dir, &config)?;
            let mut source = Naver::new(&config)?;
            let mut dest = Backend::new(&config)?;
            engine::check_identity(&mut dest, &config).await?;
            let rows = engine::preview(&mut source, &config, now()).await?;
            let unread: usize = rows.iter().map(|row| row.unread).sum();
            let initial: usize = rows.iter().map(|row| row.selected).sum();
            if std::io::stdout().is_terminal() {
                let mode = config.initial_import.description()?;
                println!("두 계정 연결 확인 · 새 설치 미리보기 ({mode})");
                for row in &rows {
                    println!(
                        "{}  ·  안 읽음 {}통, 처음 가져올 메일 {}통",
                        config.display_folder(&row.name),
                        row.unread,
                        row.selected
                    );
                }
                println!("합계  ·  안 읽음 {unread}통, 처음 가져올 메일 {initial}통");
                println!("이미 활성화한 설치는 저장된 이력에서 이어갑니다.");
                println!("첫 연동은 ./scripts/start.sh 에서 메일함과 범위를 고른 뒤 시작하세요.");
            } else {
                let folders: Vec<_> = rows.iter().map(|row| serde_json::json!({
                    "name": config.display_folder(&row.name), "unread":row.unread, "initial":row.selected,
                })).collect();
                println!(
                    "{}",
                    serde_json::json!({
                        "read_only_check":"passed", "write_permissions_tested":false,
                        "zero_uidvalidity_folders":rows.iter().filter(|row| row.snapshot.epoch==0).count(),
                        "preview_basis":"fresh_activation", "folders":folders, "unread_total":unread, "initial_total":initial,
                    })
                );
            }
            Ok(())
        }
        Command::Status(_) | Command::Health { .. } => {
            let state = State::open(&config.state_dir, &config, true)?;
            let running = state::is_running(&config.state_dir)?;
            if let Command::Health { liveness } = cli.command {
                if !running {
                    return Err(Error("unhealthy"));
                }
                if !liveness {
                    let recent_success = state
                        .get("last_success")?
                        .and_then(|value| value.parse::<i64>().ok())
                        .is_some_and(|last| {
                            (0..=(config.poll_seconds * 3 + 60) as i64)
                                .contains(&now().saturating_sub(last))
                        });
                    if state.get("last_error")?.is_some_and(|e| !e.is_empty())
                        || !progress::sync_is_healthy(&config.state_dir, recent_success).await
                    {
                        return Err(Error("unhealthy"));
                    }
                }
            } else if matches!(cli.command, Command::Status(out) if out.human()) {
                let status = state.status(running)?;
                let folders = match state.confirmed_folders()? {
                    Some(selected) => selected,
                    None => engine::known_folders(&state, &config)?,
                };
                let (counts, reasons) = state.queue_progress_with_reasons(&folders)?;
                let phase = if status.onboarding_required {
                    "설정 대기"
                } else if running {
                    "실행 중"
                } else {
                    "중지됨"
                };
                let summary = state::QueueProgress {
                    naver: counts.naver.outside_exclusions(&reasons),
                    ..counts
                };
                println!(
                    "PostNaru  ·  {phase}  ·  {}\n\n  {summary:#}",
                    counts.total_label()
                );
                if status.blocked_folders > 0 {
                    println!(
                        "  연동이 멈춘 메일함 {}개 · 진행 화면에서 이유를 확인하세요.",
                        status.blocked_folders
                    );
                }
                for (reason, n) in counts.exclusion_reasons(&reasons) {
                    println!("  {n}통 · {reason}");
                }
                if let Some(code) = status.last_error.as_deref().filter(|code| !code.is_empty()) {
                    println!(
                        "\n{}",
                        Error::explain(code).unwrap_or(
                            "마지막 동기화를 마치지 못했습니다. 진행 화면을 확인하세요."
                        )
                    );
                }
                if config.gmail_transport == postnaru::config::GmailTransport::Imap
                    && counts.unconfirmed + counts.recoverable_files > 0
                {
                    println!(
                        "\n한 통씩 복구하려면 연동을 멈춘 뒤 다음 명령을 실행하세요.\n  docker compose run --rm bridge recover"
                    );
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
        Command::Activate {
            if_needed,
            interactive,
        } => {
            if !interactive {
                if if_needed && State::already_active(&config.state_dir, &config)? {
                    println!("{{\"activation\":\"already-active\",\"remote_writes\":0}}");
                    return Ok(());
                }
                return Err(Error("onboarding-confirmation-required"));
            }
            state::prepare_dir(&config.state_dir)?;
            let guard = match state::lock(&config.state_dir) {
                Ok(lock) => Some(lock),
                Err(Error("instance-locked")) if if_needed => None,
                Err(error) => return Err(error),
            };
            let terminal = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
            let mut edit = None;
            if if_needed && State::already_active(&config.state_dir, &config)? {
                if guard.is_none() {
                    return Err(Error("instance-locked"));
                }
                if !terminal {
                    println!("저장된 메일함과 동기화 이력에서 이어갑니다.");
                    return Ok(());
                }
                let saved = State::open(&config.state_dir, &config, true)?;
                let term = console::Term::stdout();
                if !onboarding::choose_reconfigure(
                    &saved,
                    &config,
                    &mut || term.read_key_raw(),
                    &mut std::io::stdout().lock(),
                )? {
                    println!("저장된 메일함과 동기화 이력에서 이어갑니다.");
                    return Ok(());
                }
                edit = Some(saved);
            }
            let _lock = guard.ok_or(Error("instance-locked"))?;
            if !terminal {
                return Err(Error("onboarding-terminal-required"));
            }
            console::Term::stdout().write_line("  계정 연결 확인 중…")?;
            let mut dest = Backend::new(&config)?;
            engine::check_identity(&mut dest, &config).await?;
            let mut source = Naver::new(&config)?;
            let term = console::Term::stdout();
            term.clear_last_lines(1)?;
            let mut out = std::io::stdout().lock();
            let mut read = || term.read_key_raw();
            let wizard = async {
                match &edit {
                    Some(saved) => {
                        onboarding::configure(
                            &mut source,
                            &mut dest,
                            &config,
                            Some(saved),
                            &mut read,
                            &mut out,
                        )
                        .await
                    }
                    None => {
                        onboarding::first_start(
                            &mut source,
                            &mut dest,
                            &config,
                            &mut read,
                            &mut out,
                        )
                        .await
                    }
                }
            };
            tokio::select! {
                biased;
                signal = tokio::signal::ctrl_c() => {
                    signal?;
                    return Err(Error("onboarding-cancelled"));
                }
                result = wizard => result?,
            };
            println!("선택한 메일함, 시작점, Gmail 라벨과 휴지통 설정을 저장했습니다.");
            Ok(())
        }
        Command::ResetOnboarding => {
            state::prepare_dir(&config.state_dir)?;
            let _lock = state::lock(&config.state_dir)?;
            State::reset_onboarding(&config.state_dir, &config)?;
            println!(
                "온보딩 설정을 초기화했습니다. 다음 시작 시 기본값으로 열립니다. 메일별 연동 이력은 보존했습니다."
            );
            Ok(())
        }
        Command::Label { name, off, default } => {
            let choice = name.as_deref().or(if off {
                Some("")
            } else if default {
                Some(DEFAULT_GMAIL_LABEL)
            } else {
                None
            });
            let label = if let Some(label) = choice {
                let _lock = state::lock(&config.state_dir)?;
                let state = State::open(&config.state_dir, &config, false)?;
                state.set_copy_label(&config, label)?;
                label.to_owned()
            } else {
                let state = State::open(&config.state_dir, &config, true)?;
                state.copy_label(&config)?
            };
            println!(
                "Gmail 라벨  {}",
                if label.is_empty() { "끄기" } else { &label }
            );
            Ok(())
        }
        Command::AddFolder { name } => {
            let mut source = Naver::new(&config)?;
            let folders = engine::selected_folders(&mut source, &config).await?;
            let name = if folders.contains(&name) {
                name
            } else {
                mailbox_name(&name)
            };
            if !folders.contains(&name) {
                return Err(Error("folder-not-allowlisted"));
            }
            let _lock = state::lock(&config.state_dir)?;
            let state = State::open(&config.state_dir, &config, false)?;
            let mut dest = Backend::new(&config)?;
            engine::check_identity(&mut dest, &config).await?;
            engine::add_folder(&state, &mut source, &name, now()).await
        }
        Command::Backup { output } => {
            let _lock = state::lock(&config.state_dir)?;
            let state = State::open(&config.state_dir, &config, true)?;
            if output.exists() {
                return Err(Error("backup-output-exists"));
            }
            state::prepare_dir(&output)?;
            private_write_new(&output.join("instance.lock"), &[])?;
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
        Command::Once { .. } | Command::Run { .. } => {
            state::prepare_dir(&config.state_dir)?;
            let _lock = state::lock(&config.state_dir)?;
            let mut state = State::open(&config.state_dir, &config, false)?;
            state.migrate_copy_label(&config)?;
            config.gmail_label_override = Some(state.copy_label(&config)?);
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
            let mut last_progress = None;
            let mut last_issue = None;
            let feed = progress::Feed::open(&config.state_dir).ok();
            let mut frame = progress::Frame::default();
            let mut selected = Vec::new();
            let mut review_requested = false;
            'daemon: loop {
                frame.begin_cycle();
                let show_progress = |state: &State, update: engine::CycleUpdate<'_>| {
                    let (folders, issue) = match update {
                        engine::CycleUpdate::ReviewRequest(request) => {
                            if let Some(feed) = &feed {
                                feed.accept_actions(
                                    state,
                                    &selected,
                                    &mut frame,
                                    &mut review_requested,
                                )?;
                                *request = std::mem::take(&mut review_requested);
                            }
                            return Ok(());
                        }
                        engine::CycleUpdate::ReviewFinished(n, error) => {
                            frame.review_finished(n, error);
                            if let Some(feed) = &feed {
                                feed.publish(&frame);
                            }
                            return Ok(());
                        }
                        engine::CycleUpdate::Working(step) => {
                            if let Some(feed) = &feed {
                                frame.working(step, now());
                                feed.accept_actions(
                                    state,
                                    &selected,
                                    &mut frame,
                                    &mut review_requested,
                                )?;
                                feed.publish(&frame);
                            }
                            return Ok(());
                        }
                        engine::CycleUpdate::Queue(folders, issue) => (folders, issue),
                    };
                    let (counts, reasons) = state.queue_progress_with_reasons(folders)?;
                    if selected != folders {
                        selected = folders.to_vec();
                    }
                    if human_logs {
                        if last_progress != Some(counts) {
                            let summary = state::QueueProgress {
                                naver: counts.naver.outside_exclusions(&reasons),
                                ..counts
                            };
                            println!("{} · {summary}", counts.total_label());
                        }
                        if last_progress.is_none() && counts.held > 0 {
                            println!("건너뛴 메일 {}통의 사유", counts.held);
                            for (reason, n) in counts.exclusion_reasons(&reasons) {
                                println!("  {n}통 · {reason}");
                            }
                        }
                        if let Some(e) = issue.filter(|e| Some(*e) != last_issue) {
                            println!("  {}", e.progress_message());
                        }
                        last_issue = issue;
                    } else if let Some(e) = issue {
                        println!("{} · {}", counts, e.progress_message());
                    } else if last_progress != Some(counts) {
                        println!("{counts}");
                    }
                    if let Some(feed) = &feed {
                        frame.observe(counts, reasons, issue);
                        frame.refresh_notices(state, folders)?;
                        feed.accept_actions(state, folders, &mut frame, &mut review_requested)?;
                        feed.publish(&frame);
                    }
                    last_progress = Some(counts);
                    Ok(())
                };
                let cycle = engine::cycle_with_updates(
                    &mut state,
                    &mut source,
                    &mut dest,
                    &config,
                    now(),
                    config.max_copies_per_cycle,
                    show_progress,
                );
                let result = tokio::select! {
                    result = cycle => result,
                    _ = &mut shutdown => break,
                };
                let result = result.and_then(|report| {
                    frame.finish(&report);
                    if human_logs {
                        println!("{report}");
                    } else {
                        println!(
                            "{}",
                            serde_json::to_string(&report)
                                .map_err(|_| Error("report-serialize"))?
                        );
                    }
                    match report.account_error {
                        Some(code) => Err(Error(code)),
                        None => Ok(()),
                    }
                });
                let issue = result.err();
                let delay = match issue {
                    None => {
                        failures = 0;
                        if human_logs {
                            println!("{}초 뒤에 다음 메일을 확인합니다.", config.poll_seconds);
                        }
                        config.poll_seconds
                    }
                    Some(e) => {
                        if e.fatal() {
                            return Err(e);
                        }
                        state.set("last_error", e.0)?;
                        failures += 1;
                        let delay = e.delay(failures).max(config.poll_seconds as i64) as u64;
                        if human_logs {
                            eprintln!("이번 확인을 마치지 못했습니다. {}", e.progress_message());
                            eprintln!("{delay}초 뒤에 다시 시도합니다.");
                        } else {
                            eprintln!("이번 동기화 주기를 중단했습니다 · {}", e.progress_message());
                            eprintln!("{{\"cycle_error\":\"{}\"}}", e.0);
                        }
                        delay
                    }
                };
                let next_check = now().saturating_add(delay as i64);
                let deadline = tokio::time::Instant::now() + Duration::from_secs(delay);
                if let Some(feed) = &feed {
                    frame.wait_until(next_check, issue);
                    feed.publish(&frame);
                }
                loop {
                    if let Some(feed) = &feed {
                        feed.accept_actions(&state, &selected, &mut frame, &mut review_requested)?;
                        if frame.take_retry() {
                            break;
                        }
                        if std::mem::take(&mut review_requested) {
                            let review = postnaru::trash::recheck_moves(
                                &state,
                                &mut source,
                                &selected,
                                now(),
                                true,
                                || {
                                    frame.working(engine::Work::CheckTrash, now());
                                    feed.publish(&frame);
                                    Ok(())
                                },
                            );
                            let result = tokio::select! {
                                result = review => result,
                                _ = &mut shutdown => break 'daemon,
                            };
                            let (n, error) = match result {
                                Ok(review) => (review.confirmed, review.issue),
                                Err(e) if e.fatal() => return Err(e),
                                Err(e) => (0, Some(e)),
                            };
                            let (counts, reasons) = state.queue_progress_with_reasons(&selected)?;
                            frame.observe(counts, reasons, error);
                            frame.refresh_notices(&state, &selected)?;
                            frame.review_finished(n, error);
                            frame.wait_until(next_check, issue);
                            feed.publish(&frame);
                        }
                    }
                    tokio::select! {
                        _ = tokio::time::sleep_until(deadline) => break,
                        _ = &mut shutdown => break 'daemon,
                        ready = progress::Feed::actions_ready(feed.as_ref()) => ready?,
                    }
                }
            }
            if human_logs {
                println!("동기화를 중지했습니다.");
            } else {
                println!("{{\"process\":\"stopped\"}}");
            }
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
