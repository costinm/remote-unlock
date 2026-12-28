// SPDX-License-Identifier: Apache-2.0
//! Private D-Bus broker (`bt-bus`) wrapping `busd` with group/user policy isolation.

use anyhow::{bail, Context, Result};
use busd::bus::Bus;
use busd::config::Config;
use busd::policy::{Ids, Policy};
use futures_util::future::{select, Either};
use mesh_bus::bus_policy::build_bus_policy_xml;
use mesh_bus::systemd::{notify_ready, take_listen_fds};
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use zruntime::signal::{Signal, Signals};
use zruntime::SharedRuntime;

const DEFAULT_ADDRESS: &str = "unix:path=/run/mesh/bt-bus.sock";

struct Cli {
    address: String,
    allow_users: Vec<String>,
    allow_groups: Vec<String>,
    bluez_users: Vec<String>,
    config: Option<PathBuf>,
    print_address: bool,
}

fn parse_cli() -> Result<Cli> {
    let mut cli = Cli {
        address: DEFAULT_ADDRESS.to_string(),
        allow_users: Vec::new(),
        allow_groups: Vec::new(),
        bluez_users: Vec::new(),
        config: None,
        print_address: false,
    };

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print_help();
                std::process::exit(0);
            }
            "-a" | "--address" => {
                cli.address = args.next().context("missing value for --address")?;
            }
            "--allow-group" => {
                cli.allow_groups
                    .push(args.next().context("missing value for --allow-group")?);
            }
            "--allow-user" => {
                cli.allow_users
                    .push(args.next().context("missing value for --allow-user")?);
            }
            "--bluez-user" => {
                cli.bluez_users
                    .push(args.next().context("missing value for --bluez-user")?);
            }
            "--config" => {
                cli.config = Some(PathBuf::from(
                    args.next().context("missing value for --config")?,
                ));
            }
            "--print-address" => {
                cli.print_address = true;
            }
            other => bail!("unknown argument {other:?}; pass --help for usage"),
        }
    }

    if cli.allow_groups.is_empty() && cli.allow_users.is_empty() && cli.config.is_none() {
        cli.allow_groups.push("audio".to_string());
    }
    Ok(cli)
}

fn print_help() {
    mesh_bus::log_error!(
        "Usage: bt-bus [OPTIONS]\n\
         \n\
         Options:\n\
           -a, --address <ADDR>      Unix bus address (default: {DEFAULT_ADDRESS})\n\
               --allow-group <GRP>   Allow peers in group (repeatable; default: audio)\n\
               --allow-user <USER>   Allow peers of user/UID (repeatable)\n\
               --bluez-user <USER>   Restrict org.bluez ownership to specific user/UID\n\
               --config <PATH>       Use explicit D-Bus XML config instead of generated policy\n\
               --print-address       Print listening D-Bus address on stdout"
    );
}

fn main() -> Result<()> {
    let cli = parse_cli()?;
    let passed_fds = take_listen_fds();
    let uid = unsafe { libc::geteuid() } as u32;

    let config = if let Some(path) = &cli.config {
        Config::read_file(path)
            .with_context(|| format!("read D-Bus policy config {}", path.display()))?
    } else {
        let xml = build_bus_policy_xml(uid, &cli.allow_users, &cli.allow_groups, &cli.bluez_users);
        Config::parse(&xml).context("parse generated bt-bus policy XML")?
    };

    let policy = Arc::new(Policy::new(&config, &Ids::read(), uid));

    zruntime::block_on(async move {
        let mut signals = Signals::new(
            &SharedRuntime::current()?,
            [Signal::Interrupt, Signal::Terminate],
        )?;

        let mut socket_activated = false;
        let mut bus = if let Some((_, fd)) = passed_fds.into_iter().next() {
            socket_activated = true;
            Bus::for_listener(fd)
                .await
                .context("start bt-bus on socket-activated FD")?
        } else {
            let addr = config
                .listen
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_else(|| cli.address.clone());
            Bus::for_address(Some(&addr))
                .await
                .with_context(|| format!("bind bt-bus on {addr}"))?
        };

        bus.set_max_objects_per_user(256);
        bus.set_policy(policy).await;
        notify_ready();
        if cli.print_address {
            println!("{}", bus.address());
        }
        mesh_bus::log_error!("bt-bus: listening on {}", bus.address());

        {
            let signaled = pin!(signals.recv());
            let running = pin!(bus.run());
            match select(signaled, running).await {
                Either::Left((Ok(_sig), _)) => {}
                Either::Left((Err(err), _)) => return Err(err.into()),
                Either::Right((Ok(()), _)) => {}
                Either::Right((Err(err), _)) => return Err(err),
            }
        }

        if !socket_activated {
            let _ = bus.cleanup().await;
        }
        Ok(())
    })
}
