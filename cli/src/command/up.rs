use clap::Parser;
use cook::State;
use tracing::debug;

use crate::{
    Cli, Method,
    command::{check_cook_agent, connect_ssh, run_over_ssh},
};

#[derive(Parser)]
pub struct Up {}

impl Up {
    pub async fn run(&self, cli: &Cli, state: State) {
        if cli.host.is_empty() {
            panic!("No host specified");
        }
        match cli.method {
            Method::Agent => {
                for host in &cli.host {
                    let session = connect_ssh(host).await;
                    let Some(_bin) = check_cook_agent(&session).await else {
                        panic!("Agent was not found on host: {}", host);
                    };
                    panic!("agent mode is not implemented yet; use --method ssh or auto")
                }
            }
            Method::Ssh => {
                let mut ok = true;
                for host in &cli.host {
                    let session = connect_ssh(host).await;
                    ok &= run_over_ssh(cli, session, &state, host).await;
                }
                if !ok {
                    std::process::exit(1);
                }
            }
            Method::Auto => {
                let mut ok = true;
                for host in &cli.host {
                    let session = connect_ssh(host).await;
                    // Running through the agent isn't implemented yet, so auto
                    // always applies over ssh, even when the host has the agent.
                    if let Some(bin) = check_cook_agent(&session).await {
                        debug!(host, agent = bin.trim(), "agent found; applying over ssh until agent mode exists");
                    }
                    ok &= run_over_ssh(cli, session, &state, host).await;
                }
                if !ok {
                    std::process::exit(1);
                }
            }
        }
    }
}
