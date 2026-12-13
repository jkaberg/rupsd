//! `rupsd daemon`: the real parts, built here and nowhere else. Compiled,
//! never run by tests (they use fakes through `Deps`).

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use rupsd_action_host::{ZbusLogind, ZbusSystemd};
use rupsd_driver_hid::discover::NusbBus;
use rupsd_model::settings::SettingValue;
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

use super::{BootClock, Deps, Paths, StartupError, config, run};
use crate::hostenv::{
    self, Heartbeat, HostEnv, LogFormat, LogSink, RealSys, RuntimeSetting, abort_on_hang,
};

/// The settings, read once, and `runtime` from them: needed before the
/// `HostEnv` exists. The daemon runs on this same read.
fn read_settings(paths: &Paths) -> Result<(RuntimeSetting, config::Picked), StartupError> {
    let picked = config::pick(paths)?;
    let host = picked.host();
    let setting = match host.get("runtime").map(|r| &r.value) {
        Some(SettingValue::Str(s)) => match s.as_str() {
            "systemd" => RuntimeSetting::Systemd,
            "docker" => RuntimeSetting::Docker,
            "plain" => RuntimeSetting::Plain,
            _ => RuntimeSetting::Auto,
        },
        _ => RuntimeSetting::Auto,
    };
    Ok((setting, picked))
}

fn init_logging(format: LogFormat) {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    // Only open the journal socket when the format asks for it.
    let journal = match format {
        LogFormat::Journald => tracing_journald::layer().ok(),
        LogFormat::Json => None,
    };
    let sink = hostenv::choose_sink(format, journal.is_some());
    let fmt = tracing_subscriber::fmt::layer();
    let reg = tracing_subscriber::registry().with(filter);
    let _ = match (sink, journal) {
        (LogSink::Journald, Some(j)) => reg
            .with(j.with_syslog_identifier("rupsd".to_owned()))
            .try_init(),
        (LogSink::Json, _) => reg.with(fmt.json()).try_init(),
        _ => reg.with(fmt.without_time().with_ansi(false)).try_init(),
    };
    if format == LogFormat::Journald && sink == LogSink::StdoutText {
        tracing::warn!("journald is not available, logging to stdout");
    }
}

fn hostname() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok())
}

/// SIGHUP asks for a reload (like `reload` on the control socket) until
/// SIGTERM or SIGINT cancels. Without a handler SIGHUP would kill the daemon.
async fn signals(cancel: CancellationToken, reload: mpsc::UnboundedSender<()>) {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut term), Ok(mut int), Ok(mut hup)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
        signal(SignalKind::hangup()),
    ) else {
        tracing::error!("cannot install the signal handlers");
        return;
    };
    loop {
        tokio::select! {
            _ = term.recv() => { tracing::info!("SIGTERM"); break }
            _ = int.recv() => { tracing::info!("SIGINT"); break }
            _ = hup.recv() => {
                tracing::info!("SIGHUP: reloading");
                let _ = reload.send(());
            }
        }
    }
    cancel.cancel();
}

pub fn main(config_dir: Option<PathBuf>) -> ExitCode {
    let paths = Paths::standard(config_dir);
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("rupsd daemon: cannot start the runtime: {e}");
            return ExitCode::from(1);
        }
    };
    let (setting, picked) = match read_settings(&paths) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("rupsd daemon: {e}");
            return ExitCode::from(e.daemon_exit_code());
        }
    };
    let sys = Arc::new(RealSys);
    let kind = hostenv::detect(setting, &*sys);
    let host: Arc<dyn HostEnv> = Arc::from(hostenv::build(kind, sys));
    init_logging(host.log_format());
    let (events, _) = broadcast::channel(1024);
    let (reload_tx, reload_rx) = mpsc::unbounded_channel();
    let deps = Deps {
        bus: NusbBus,
        logind: ZbusLogind,
        systemd: Arc::new(ZbusSystemd),
        host,
        paths,
        clock: Arc::new(BootClock),
        hostname: hostname(),
        host_summary: crate::host_summary(),
        picked: Some(picked),
        mqtt: Some(Box::new(rupsd_output_mqtt::adapter::rumqtt_transport)),
        events,
        heartbeat: Heartbeat::default(),
        on_hang: Some(Box::new(abort_on_hang)),
        reload: Some(reload_rx),
    };
    let cancel = CancellationToken::new();
    let res = rt.block_on(async {
        tokio::spawn(signals(cancel.clone(), reload_tx));
        run(deps, cancel).await
    });
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("{e}");
            eprintln!("rupsd daemon: {e}");
            ExitCode::from(e.daemon_exit_code())
        }
    }
}
