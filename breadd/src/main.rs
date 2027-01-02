mod adapters;
mod bugstore;
mod core;
mod coredump;
mod ipc;
mod lua;
mod module_host;
mod watchdog;

use std::collections::VecDeque;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use anyhow::Result;
use bread_shared::{BreadEvent, RawEvent};
use tokio::sync::{broadcast, mpsc, watch, RwLock};
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

use crate::core::config::Config;
use crate::core::normalizer::EventNormalizer;
use crate::core::state_engine::{run_state_engine, StateHandle};
use crate::core::types::RuntimeState;

#[derive(Debug, PartialEq, Eq)]
enum Cli {
    Run,
    Version,
    Help,
}

/// Parse daemon arguments before any config load or socket work. A bare
/// `--version` probe must never start a second daemon (BREAD-78).
fn parse_args<I>(args: I) -> std::result::Result<Cli, String>
where
    I: IntoIterator<Item = String>,
{
    let args: Vec<String> = args.into_iter().collect();
    match args.as_slice() {
        [] => Ok(Cli::Run),
        [arg] if arg == "--version" || arg == "-V" => Ok(Cli::Version),
        [arg] if arg == "--help" || arg == "-h" => Ok(Cli::Help),
        [arg] => Err(format!(
            "unknown argument '{arg}'\nUsage: breadd [--version|--help]"
        )),
        _ => Err("too many arguments\nUsage: breadd [--version|--help]".to_string()),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    match parse_args(
        std::env::args_os()
            .skip(1)
            .map(|a| a.to_string_lossy().into_owned()),
    ) {
        Ok(Cli::Version) => {
            println!("breadd {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Ok(Cli::Help) => {
            println!("Usage: breadd [--version|--help]\n\nStarts the Bread daemon. Takes no other arguments.");
            return Ok(());
        }
        Ok(Cli::Run) => {}
        Err(e) => {
            eprintln!("breadd: {e}");
            std::process::exit(2);
        }
    }
    let config = Config::load()?;
    let bug_config = bugstore::load_config();
    let bug_store = bugstore::open(&bug_config);
    if std::env::var_os("BREAD_DEBUG_WATCHDOG").is_some() {
        eprintln!(
            "DBG main xdg_config={:?} freeze_ms={} watchdog={} adapters udev={} hypr={} power={} net={} bt={} podman={} store={}",
            std::env::var("XDG_CONFIG_HOME"),
            bug_config.freeze_after_ms,
            bug_config.watchdog_enabled,
            config.adapters.udev.enabled,
            config.adapters.hyprland.enabled,
            config.adapters.power.enabled,
            config.adapters.network.enabled,
            config.adapters.bluetooth.enabled,
            config.adapters.podman.enabled,
            bug_store.is_some()
        );
    }
    {
        use tracing_subscriber::layer::SubscriberExt;
        use tracing_subscriber::util::SubscriberInitExt;
        tracing_subscriber::registry()
            .with(EnvFilter::new(config.daemon.log_level.clone()))
            .with(tracing_subscriber::fmt::layer())
            .with(bug_store.clone().map(bugstore::BugLayer::new))
            .init();
    }

    info!("starting breadd");

    let state = Arc::new(RwLock::new(RuntimeState::default()));

    let (raw_tx, mut raw_rx) = mpsc::channel::<RawEvent>(2048);
    let (normalized_tx, normalized_rx) = mpsc::unbounded_channel::<BreadEvent>();
    let (state_cmd_tx, state_cmd_rx) = mpsc::unbounded_channel();
    let (event_stream_tx, _) = broadcast::channel(2048);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let subscription_count = Arc::new(AtomicU64::new(0));
    let state_handle = StateHandle::new(state.clone(), state_cmd_tx);
    let module_host_registry = module_host::ModuleHostRegistry::new();

    // Hosts spawned by initial Lua module loading connect only once. Bind
    // first so their connections can queue until the IPC server is polled.
    // The socket lock guard must live until process exit: dropping it
    // releases the singleton flock (BREAD-89).
    let (ipc_listener, _socket_lock) = ipc::Server::bind(&config.socket_path())?;

    let lua_runtime = lua::spawn_runtime(
        config.clone(),
        state_handle.clone(),
        normalized_tx.clone(),
        module_host_registry.clone(),
    )?;
    let lua_tx = lua_runtime.sender();

    tokio::spawn(run_state_engine(
        normalized_rx,
        state_cmd_rx,
        state.clone(),
        lua_tx,
        event_stream_tx.clone(),
        subscription_count.clone(),
        shutdown_rx.clone(),
    ));

    let normalizer = Arc::new(
        EventNormalizer::new(config.events.dedup_window_ms)
            .with_legacy_hyprland_event_names(config.compat.legacy_hyprland_event_names),
    );
    {
        let normalizer = normalizer.clone();
        let normalized_tx = normalized_tx.clone();
        let mut shutdown_rx = shutdown_rx.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    maybe_raw = raw_rx.recv() => {
                        let Some(raw) = maybe_raw else {
                            break;
                        };
                        for event in normalizer.normalize(&raw) {
                            if normalized_tx.send(event).is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        });
    }

    let ipc_raw_tx = raw_tx.clone();
    let adapter_manager = adapters::Manager::new(raw_tx, config.clone(), shutdown_rx.clone());
    adapter_manager.start_all().await?;

    let adapter_status = adapter_manager.status_handle();

    let bug_watchdog = Arc::new(watchdog::Watchdog::with_excluded(
        std::time::Duration::from_millis(bug_config.freeze_after_ms),
        &bug_config.excluded_apps,
    ));
    if let Some(store) = bug_store.clone() {
        bugstore::spawn_journal_recorder(store.clone(), shutdown_rx.clone());
        coredump::spawn(store.clone(), normalized_tx.clone(), shutdown_rx.clone());
        bugstore::spawn_pending_drain(store.clone(), normalized_tx.clone(), shutdown_rx.clone());
        bugstore::spawn_event_recorder(store, event_stream_tx.subscribe());
    }
    if bug_config.watchdog_enabled {
        // The watchdog and its grace window do not need the store.
        bugstore::spawn_grace_listener(bug_watchdog.clone(), event_stream_tx.subscribe());
        bugstore::spawn_watchdog(
            bug_store.clone(),
            bug_watchdog.clone(),
            normalized_tx.clone(),
            shutdown_rx.clone(),
        );
    }

    let event_buffer = Arc::new(std::sync::Mutex::new(VecDeque::with_capacity(1000)));
    {
        let mut rx = event_stream_tx.subscribe();
        let event_buffer = event_buffer.clone();
        tokio::spawn(async move {
            loop {
                let evt = match rx.recv().await {
                    Ok(evt) => evt,
                    Err(_) => break,
                };
                if let Ok(mut buf) = event_buffer.lock() {
                    if buf.len() >= 1000 {
                        buf.pop_front();
                    }
                    buf.push_back(evt);
                }
            }
        });
    }

    let ipc_server = ipc::Server::new(
        config.socket_path(),
        state_handle,
        event_stream_tx,
        lua_runtime.clone(),
        normalized_tx,
        ipc_raw_tx,
        adapter_status,
        subscription_count,
        event_buffer,
        module_host_registry.clone(),
        bug_store,
        bug_watchdog,
    );

    info!("breadd fully started");
    tokio::select! {
        result = ipc_server.serve(ipc_listener, shutdown_rx.clone()) => {
            if let Err(err) = result {
                error!(error = %err, "ipc server failed");
            }
        }
        _ = wait_for_shutdown() => {
            info!("shutdown signal received");
        }
    }

    let _ = shutdown_tx.send(true);

    lua_runtime.shutdown().await;
    module_host_registry.shutdown_all();
    Ok(())
}

async fn wait_for_shutdown() {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm =
            signal(SignalKind::terminate()).expect("failed to install SIGTERM handler");
        tokio::select! {
            _ = ctrl_c => {},
            _ = sigterm.recv() => {},
        }
    }
    #[cfg(not(unix))]
    {
        let _ = ctrl_c.await;
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_args, Cli};

    fn parse(args: &[&str]) -> Result<Cli, String> {
        parse_args(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn no_args_runs_the_daemon() {
        assert_eq!(parse(&[]), Ok(Cli::Run));
    }

    #[test]
    fn version_flags_short_circuit() {
        assert_eq!(parse(&["--version"]), Ok(Cli::Version));
        assert_eq!(parse(&["-V"]), Ok(Cli::Version));
    }

    #[test]
    fn help_flags_short_circuit() {
        assert_eq!(parse(&["--help"]), Ok(Cli::Help));
        assert_eq!(parse(&["-h"]), Ok(Cli::Help));
    }

    #[test]
    fn unknown_and_extra_args_are_rejected() {
        assert!(parse(&["--bogus"]).is_err());
        assert!(parse(&["--version", "extra"]).is_err());
    }
}
