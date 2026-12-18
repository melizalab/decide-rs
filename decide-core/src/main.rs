use anyhow::Context;
use argh::{self, FromArgs};
use decide_core::{run, run::CancellationToken, ssdp, ComponentCollection};
use std::path::{Path, PathBuf};
use time::macros::format_description;
use tokio::signal::unix::{signal, Signal, SignalKind};
use tracing::{error, info, warn};
use tracing_subscriber::filter::EnvFilter;

#[derive(FromArgs)]
/// running decide without argument starts the apparatus. Otherwise:
struct CliArgs {
    /// display compile version and exit
    #[argh(switch, short = 'v')]
    version: bool,
    /// change verbosity of log messages: trace, debug, or info
    #[argh(option)]
    log_level: Option<String>,
    /// advertise the controller on the local network with SSDP
    #[argh(switch)]
    ssdp: bool,
    /// network interface to advertise on (implies --ssdp; default: the first
    /// non-loopback interface)
    #[argh(option)]
    ssdp_interface: Option<String>,
    /// check a components file (the usual one is ~/.config/decide/components.yml)
    /// without touching any hardware, then exit: 0 if it is valid, 1 if not
    #[argh(option)]
    check_config: Option<PathBuf>,
    /// print the JSON Schema for components files, for editors and other tools,
    /// then exit
    #[argh(switch)]
    config_schema: bool,
}

#[tokio::main(flavor = "multi_thread", worker_threads = 10)]
async fn main() -> anyhow::Result<()> {
    let args: CliArgs = argh::from_env();
    if args.version {
        clap_vergen::print!((clap_vergen::Version { json: true }));
        std::process::exit(0)
    };
    if args.config_schema {
        println!(
            "{}",
            serde_json::to_string_pretty(&decide_core::components_schema())?
        );
        std::process::exit(0);
    }
    if let Some(path) = args.check_config {
        std::process::exit(check_config(&path));
    }

    let timer_fmt = format_description!(
        version = 3,
        "[year]-[month padding:zero]-[day padding:zero] [hour]:[minute]:[second]"
    );
    let timer_offset = time::UtcOffset::current_local_offset()
        .unwrap_or_else(|_| time::UtcOffset::from_hms(-5, 0, 0).unwrap());
    let timer = tracing_subscriber::fmt::time::OffsetTime::new(timer_offset, timer_fmt);
    let filter = EnvFilter::try_from_env("DECIDE_LOG")
        .or_else(|_| {
            EnvFilter::try_new(args.log_level.clone().unwrap_or_else(|| "info".to_string()))
        })
        .unwrap();

    tracing_subscriber::fmt()
        .pretty()
        .with_thread_names(true)
        .with_env_filter(filter)
        .with_timer(timer)
        // enable everything
        // sets this to be the default, global collector for this application.
        .init();
    // A component's task that panics has stopped working: log it like any other
    // error (#77).
    decide_core::panics::log_panics();

    let shutdown = CancellationToken::new();
    let sigint = signal(SignalKind::interrupt()).context("could not handle SIGINT")?;
    let sigterm = signal(SignalKind::terminate()).context("could not handle SIGTERM")?;
    tokio::spawn(shut_down_on_signal(sigint, sigterm, shutdown.clone()));
    // Set up SSDP before the components, so a bad SSDP option fails before any
    // hardware is touched: an early return here skips the components' shutdown.
    let advertiser = if args.ssdp || args.ssdp_interface.is_some() {
        let interface = ssdp::Interface::find(args.ssdp_interface.as_deref())
            .context("could not choose an interface for SSDP")?;
        Some(ssdp::Advertiser::start(interface).context("could not start SSDP")?)
    } else {
        None
    };
    let components = ComponentCollection::new().context("could not initialize controller")?;
    let result = run::launch_decide(components, shutdown).await;
    if let Some(advertiser) = advertiser {
        if result.is_ok() {
            advertiser.say_goodbye().await;
        } else {
            // Without ssdp:byebye, monitors see the advertisement expire and can
            // report that the controller failed.
            warn!("not sending ssdp:byebye because the controller failed");
        }
    }
    result
}

/// Prints what's wrong with the components file at `path`, if anything, and
/// returns the exit status.
fn check_config(path: &Path) -> i32 {
    let report = std::fs::File::open(path)
        .with_context(|| format!("could not open {}", path.display()))
        .and_then(decide_core::check_config);
    match report {
        Ok(report) => {
            for warning in &report.warnings {
                println!("{}: warning: {}", path.display(), warning);
            }
            for error in &report.errors {
                println!("{}: {}", path.display(), error);
            }
            if report.errors.is_empty() {
                println!("{}: ok", path.display());
                0
            } else {
                1
            }
        }
        Err(e) => {
            println!("{}: {:#}", path.display(), e);
            1
        }
    }
}

/// Cancels `shutdown` on the first SIGINT or SIGTERM. A second signal exits
/// immediately, in case a component hangs while shutting down.
async fn shut_down_on_signal(mut sigint: Signal, mut sigterm: Signal, shutdown: CancellationToken) {
    let name = tokio::select! {
        _ = sigint.recv() => "SIGINT",
        _ = sigterm.recv() => "SIGTERM",
    };
    info!("received {}, shutting down", name);
    shutdown.cancel();
    let name = tokio::select! {
        _ = sigint.recv() => "SIGINT",
        _ = sigterm.recv() => "SIGTERM",
    };
    error!("received {} during shutdown, exiting immediately", name);
    std::process::exit(1);
}
