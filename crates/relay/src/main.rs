//! lampodesk-relay: the relay (TURN) server.
//!
//! Two machines that cannot reach each other directly both reach this server, and it passes
//! what one sends on to the other. It sees what it carries only as it is on the wire, which is
//! encrypted between the two machines.
//!
//! The protocol itself is the `turn` crate's server. What this program adds is what a server
//! needs to stand on the internet: a configuration that is checked, accounts, a bound on how
//! many relays are open and on how much each sends, a refusal to relay into the server's own
//! network, a bound on the requests it answers, and a log of what it did.

mod config;
mod guard;
mod limits;
mod policy;
mod server;

use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use lampodesk_enroll::{new_secret, Relay};

use crate::config::{Config, User};

/// How often the counters are written to the log, when they have changed.
const STATS_EVERY: Duration = Duration::from_secs(60);

#[derive(Parser)]
#[command(name = "lampodesk-relay", about = "lampodesk relay (TURN) server", version = lampodesk_buildinfo::VERSION)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    /// The configuration file made by `init`.
    #[arg(long, default_value = "relay.toml")]
    config: PathBuf,
}

#[derive(Subcommand)]
enum Command {
    /// Run the server (the default when no command is given).
    Run,
    /// Make the configuration of a new server, with one account, and print what the
    /// signaling server needs to tell apps about this relay.
    Init {
        /// The address clients and peers reach this server at.
        #[arg(long)]
        public_ip: IpAddr,
        /// The UDP port to listen on.
        #[arg(long, default_value_t = 3478)]
        port: u16,
    },
    /// Print the secret line for the signaling server, including the selected fixed account.
    ConnectionLine {
        #[arg(long, default_value = "lampodesk")]
        account: String,
    },
    /// Read the configuration and say whether it can be used, without starting anything.
    Check,
}

fn main() -> Result<()> {
    lampodesk_buildinfo::mark_executable();
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        // The protocol's server writes a line, some of them as errors, for every datagram it can
        // make nothing of and for every packet that arrives at a relay without leave to, and
        // anybody on the internet can send those as fast as the line carries them. What this
        // server did is counted here instead, and written once a minute.
        .filter_module("turn", log::LevelFilter::Off)
        .init();
    let cli = Cli::parse();
    match cli.command.unwrap_or(Command::Run) {
        Command::Init { public_ip, port } => init(&cli.config, public_ip, port),
        Command::ConnectionLine { account } => {
            println!("{}", relay_line(&Config::load(&cli.config)?, &account)?);
            Ok(())
        }
        Command::Check => {
            let config = Config::load(&cli.config)?;
            describe(&config);
            println!("{} can be used.", cli.config.display());
            Ok(())
        }
        Command::Run => {
            let config = Config::load(&cli.config)?;
            // A relay holds a socket and a little state for each one it has open, and one
            // datagram at a time in between.
            lampodesk_guard::watch("lampodesk-relay", 512);
            tokio::runtime::Builder::new_multi_thread().enable_all().build().context("starting the runtime")?.block_on(run(config))
        }
    }
}

fn relay_line(config: &Config, name: &str) -> Result<String> {
    let account = config.users.iter().find(|user| user.name == name)
        .context("the selected fixed relay account does not exist")?;
    let url = format!("turn:{}:{}?transport=udp", config.public_ip()?, config.listen.port());
    let line = Relay { urls: vec![url], username: account.name.clone(), credential: account.password.clone() }.encode();
    Relay::decode(&line).context("the relay account cannot be used in a connection code")?;
    Ok(line)
}

#[cfg(test)]
mod connection_line_tests {
    use super::*;

    #[test]
    fn emits_the_selected_existing_account_and_configured_port() {
        let account = User { name: "selected".into(), password: new_secret() };
        let mut config = Config {
            public_ip: Some(IpAddr::from([203, 0, 113, 10])),
            users: vec![User { name: "first".into(), password: new_secret() }, account.clone()],
            ..Config::default()
        };
        config.listen.set_port(3480);
        let relay = Relay::decode(&relay_line(&config, &account.name).unwrap()).unwrap();
        assert_eq!(relay.urls, ["turn:203.0.113.10:3480?transport=udp"]);
        assert!(relay.username == account.name && relay.credential == account.password);
        assert!(relay_line(&config, "missing").is_err());
    }
}

fn init(path: &std::path::Path, public_ip: IpAddr, port: u16) -> Result<()> {
    let account = User { name: "lampodesk".into(), password: new_secret() };
    let mut config = Config { public_ip: Some(public_ip), users: vec![account], ..Config::default() };
    config.listen.set_port(port);
    config.validate()?;
    let line = relay_line(&config, "lampodesk")?;
    config.create(path)?;
    println!("Configuration: {}", path.display());
    println!("Start the server with: lampodesk-relay --config {}", path.display());
    println!("Open in the firewall: UDP {port}, and UDP {}-{}.", config.relay_ports.0, config.relay_ports.1);
    println!();
    println!("To have apps use this relay, give this line to the signaling server (`lampodesk-signal relay set`):");
    println!("{line}");
    println!();
    println!("Whoever has that line can use this server's bandwidth. Use connection-line to read it again from the configuration.");
    Ok(())
}

/// Says what the server is about to do. No secrets.
fn describe(config: &Config) {
    log::info!(
        "relays are announced under {}, on ports {}-{}; at most {} at once and {} for one address, each carrying at most {} \
         kbit/s each way{}",
        config.public_ip.map(|ip| ip.to_string()).unwrap_or_default(),
        config.relay_ports.0,
        config.relay_ports.1,
        config.max_allocations,
        config.max_allocations_per_ip(),
        config.max_kbps_per_allocation,
        if config.max_total_kbps == 0 { String::new() } else { format!(", all together at most {} kbit/s", config.max_total_kbps) }
    );
    log::info!(
        "{} fixed accounts{}; requests answered: {} a second ({} at once), {} a second from one address ({} at once)",
        config.users.len(),
        if config.shared_secret.is_empty() { "" } else { ", and accounts that expire" },
        config.request_rate.0,
        config.request_rate.1,
        config.request_rate_per_ip.0,
        config.request_rate_per_ip.1
    );
    if config.allow_private_peers {
        log::warn!(
            "allow_private_peers is on: whoever has an account can reach addresses inside this server's own network \
             through it. That is for a server that serves one private network, not for one on the internet"
        );
    }
}

/// Resolves when this process has been asked to stop: Ctrl-C, and on unix SIGTERM and SIGHUP.
async fn stop_requested() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let (Ok(mut terminate), Ok(mut hang_up)) = (signal(SignalKind::terminate()), signal(SignalKind::hangup())) else {
            let _ = tokio::signal::ctrl_c().await;
            return;
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
            _ = hang_up.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn run(config: Config) -> Result<()> {
    describe(&config);
    let mut running = server::start(&config).await?;
    log::info!("listening on {} (UDP)", running.local);

    let mut tick = tokio::time::interval(STATS_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last = running.stats.snapshot().0;
    let stop = stop_requested();
    tokio::pin!(stop);
    // Whether the server stopped without being asked to.
    let mut gave_up = false;
    loop {
        tokio::select! {
            _ = &mut stop => break,
            closed = running.closed.recv() => {
                // The last of what tells of closing relays is gone: the protocol's server is
                // no longer there to tell.
                let Some(closed) = closed else {
                    gave_up = true;
                    break;
                };
                log::info!(
                    "a relay of account {} for {} closed after carrying {:.1} MB",
                    closed.username,
                    closed.five_tuple.src_addr,
                    closed.relayed_bytes as f64 / 1_048_576.0
                );
            }
            _ = tick.tick() => {
                let (numbers, line) = running.stats.snapshot();
                if numbers != last {
                    log::info!("{line}");
                    last = numbers;
                }
            }
        }
    }
    log::info!("stopping; {}", running.stats.snapshot().1);
    running.close().await;
    if gave_up {
        // Not a clean exit: whatever keeps this server running should start it again.
        anyhow::bail!("the relay server stopped by itself");
    }
    Ok(())
}
