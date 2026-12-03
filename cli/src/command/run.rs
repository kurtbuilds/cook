use clap::Parser;
use colored::Colorize;
use cook::State;
use cook::ssh::Session;
use futures::{FutureExt, StreamExt, future::LocalBoxFuture, stream::FuturesUnordered};
use serde::Serialize;
use std::collections::{BTreeSet, VecDeque};
use std::fmt::Display;
use std::ops::Range;
use std::sync::Arc;
use tracing::debug;

use crate::{Cli, Context, Format, Method, kdl::parse_kdl};

#[derive(Parser)]
pub struct Run {
    command: Vec<String>,
}

pub async fn connect_ssh(host: &str) -> Session {
    Session::connect(host).await.expect("Failed to connect to host")
}

pub async fn check_cook_agent(session: &Session) -> Option<String> {
    let output = session
        .command("sh")
        .arg("-c")
        .arg("PATH=/usr/local/bin:/usr/bin:/opt/cook:$HOME/.cargo/bin: which cook")
        .output()
        .await
        .expect("failed to check for cook")
        .stdout;
    (!output.is_empty()).then(|| String::from_utf8(output).expect("invalid utf8"))
}

impl Run {
    pub async fn run(&self, cli: &Cli) {
        if cli.host.is_empty() {
            panic!("No host specified");
        }
        if self.command.is_empty() {
            panic!("No command to run");
        }
        let command = self.command.join(" ");
        let mut context = Context::new(&cli.root);
        cook::add_kdl_deserializers_to_context(&mut context);
        let state = parse_kdl(&command, context);

        match cli.method {
            Method::Agent => panic!("agent mode is not implemented yet; use --method ssh or auto"),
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

#[derive(Serialize)]
pub struct HostComplete {
    host: String,
    completed: bool,
    modifications: usize,
}

impl Display for HostComplete {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let success = "[success]".green();
        let host = &self.host;
        match self.modifications {
            0 => write!(f, "{success} {host}: No modifications to run"),
            1 => write!(f, "{success} {host}: 1 modification applied"),
            n => write!(f, "{success} {host}: {n} modifications applied"),
        }
    }
}

/// Print the end-of-host summary: a status line for humans, one JSON line otherwise.
pub fn print_host_complete(format: Format, data: &HostComplete) {
    match format {
        Format::Human => println!("{data}"),
        Format::Json => println!("{}", serialize_json(data)),
    }
}

/// Render one applied modification for output: its human-readable description,
/// or its JSON encoding.
pub fn render_modification(format: Format, modification: &dyn cook::Modification) -> String {
    match format {
        Format::Human => cook::HumanReadable(modification).to_string(),
        Format::Json => serialize_json(modification),
    }
}

/// Serialize `data` to a single line of JSON.
pub fn serialize_json<T: erased_serde::Serialize + ?Sized>(data: &T) -> String {
    let mut buf = Vec::new();
    let mut serializer = serde_json::Serializer::new(&mut buf);
    erased_serde::serialize(data, &mut serializer).expect("Failed to serialize data");
    String::from_utf8(buf).expect("serialized output was not valid utf8")
}

/// The result of running one unit.
#[derive(Clone, Debug)]
enum UnitOutcome {
    /// Completed; carries the rendered modification outputs.
    Done(Arc<Vec<String>>),
    /// Not run because a `requires` dependency failed or was skipped.
    Skipped,
    /// A rule in the unit errored.
    Failed(Arc<str>),
}

type UnitTask<'a> = LocalBoxFuture<'a, Vec<(usize, UnitOutcome)>>;

/// Apply the config to one host, honoring sequencing directives.
///
/// Units run as soon as their ordering dependencies have completed. Independent
/// units can run concurrently over the shared SSH session. A `requires`
/// dependency that fails causes its dependents to be skipped rather than
/// aborting the whole run.
///
/// Returns `true` if no unit failed.
pub async fn run_over_ssh(cli: &Cli, session: Session, state: &State, host: &str) -> bool {
    let session = Arc::new(session);
    let units = state.units();
    let schedule = state
        .build_schedule()
        .unwrap_or_else(|e| panic!("invalid sequencing in config: {e}"));

    let package_units: Vec<Option<Vec<String>>> = units
        .iter()
        .map(|unit| package_names_in_unit(state, unit.rules.clone()))
        .collect();

    let outcomes = run_scheduled_units(&schedule, |ready| {
        let mut package_batch = Vec::new();
        let mut tasks: Vec<UnitTask<'_>> = Vec::new();

        for (u, restart_on_changed) in ready {
            if let Some(packages) = &package_units[u] {
                package_batch.push(PackageUnit {
                    index: u,
                    qualified: units[u].qualified(),
                    packages: packages.clone(),
                });
                continue;
            }

            let session = session.clone();
            let range = units[u].rules.clone();
            let qualified = units[u].qualified();
            tasks.push(
                async move {
                    debug!(rule = %qualified, "Checking rule");
                    let outcome = match run_unit_rules(cli, state, session, range, restart_on_changed).await {
                        Ok(outputs) => UnitOutcome::Done(Arc::new(outputs)),
                        Err(e) => UnitOutcome::Failed(Arc::from(format!("rule '{qualified}': {e}"))),
                    };
                    vec![(u, outcome)]
                }
                .boxed_local(),
            );
        }

        if !package_batch.is_empty() {
            let session = session.clone();
            tasks.push(async move { run_package_units(cli, session, package_batch).await }.boxed_local());
        }

        tasks
    })
    .await;

    let mut count = 0;
    let mut ok = true;
    for (u, outcome) in outcomes.into_iter().enumerate() {
        match outcome {
            UnitOutcome::Done(outputs) => {
                if outputs.is_empty() {
                    continue;
                }
                count += outputs.len();
                match cli.format {
                    Format::Human => print!("{}", format_change_group(host, &units[u].qualified(), &outputs)),
                    Format::Json => {
                        for output in outputs.iter() {
                            println!("{output}");
                        }
                    }
                }
            }
            UnitOutcome::Skipped => {
                let skipped = "[skipped]".yellow();
                eprintln!(
                    "{skipped} {host}: rule '{}' (a required rule did not complete)",
                    units[u].qualified()
                );
            }
            UnitOutcome::Failed(msg) => {
                ok = false;
                let error = "[error]".red();
                eprintln!("{error} {host}: {msg}");
            }
        }
    }

    if ok {
        let output = HostComplete {
            host: host.to_string(),
            completed: true,
            modifications: count,
        };
        print_host_complete(cli.format, &output);
    }
    ok
}

/// One rule's applied changes for human output: a `[changed]` header naming
/// the rule, then each change indented beneath it.
fn format_change_group(host: &str, rule: &str, changes: &[String]) -> String {
    let mut out = format!("{} {host}: {}\n", "[changed]".cyan(), rule.bold());
    for change in changes {
        out.push_str("    ");
        out.push_str(change);
        out.push('\n');
    }
    out
}

/// Run units as a dependency graph. Independent units are polled together; a
/// dependent becomes runnable once every `after` dependency has completed.
///
/// Each ready unit is offered with a flag: whether any of its `restart_on`
/// units applied a change in this run.
async fn run_scheduled_units<'a, F>(schedule: &cook::Schedule, mut run_ready_units: F) -> Vec<UnitOutcome>
where
    F: FnMut(Vec<(usize, bool)>) -> Vec<UnitTask<'a>>,
{
    let n = schedule.deps.len();
    let mut remaining_after: Vec<usize> = schedule.deps.iter().map(|deps| deps.after.len()).collect();
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (u, deps) in schedule.deps.iter().enumerate() {
        for &dep in &deps.after {
            dependents[dep].push(u);
        }
    }

    let mut ready: VecDeque<usize> = schedule
        .topo_order
        .iter()
        .copied()
        .filter(|&u| remaining_after[u] == 0)
        .collect();
    let mut running = FuturesUnordered::new();
    let mut outcomes: Vec<Option<UnitOutcome>> = vec![None; n];
    let mut finished = 0;

    while finished < n {
        let mut runnable = Vec::new();
        while let Some(u) = ready.pop_front() {
            let skip = schedule.deps[u].requires.iter().any(|&dep| {
                !matches!(
                    outcomes[dep].as_ref().expect("ready unit has completed dependencies"),
                    UnitOutcome::Done(_)
                )
            });

            if skip {
                outcomes[u] = Some(UnitOutcome::Skipped);
                finished += 1;
                for &dependent in &dependents[u] {
                    remaining_after[dependent] -= 1;
                    if remaining_after[dependent] == 0 {
                        ready.push_back(dependent);
                    }
                }
                continue;
            }

            let restart_on_changed = schedule.deps[u]
                .restart_on
                .iter()
                .any(|&dep| matches!(&outcomes[dep], Some(UnitOutcome::Done(outputs)) if !outputs.is_empty()));
            runnable.push((u, restart_on_changed));
        }

        if !runnable.is_empty() {
            for task in run_ready_units(runnable) {
                running.push(task);
            }
        }

        if finished == n {
            break;
        }

        let Some(completed) = running.next().await else {
            panic!("scheduler stalled with unfinished units");
        };
        for (u, outcome) in completed {
            outcomes[u] = Some(outcome);
            finished += 1;
            for &dependent in &dependents[u] {
                remaining_after[dependent] -= 1;
                if remaining_after[dependent] == 0 {
                    ready.push_back(dependent);
                }
            }
        }
    }

    outcomes
        .into_iter()
        .map(|outcome| outcome.expect("all units built"))
        .collect()
}

#[derive(Debug)]
struct PackageUnit {
    index: usize,
    qualified: String,
    packages: Vec<String>,
}

#[derive(Serialize)]
enum PackageOutput {
    AddPackage(PackageOutputSpec),
}

#[derive(Serialize)]
struct PackageOutputSpec {
    name: String,
}

fn package_names_in_unit(state: &State, range: Range<usize>) -> Option<Vec<String>> {
    let mut packages = Vec::new();
    for i in range {
        let rule = &state.rules()[i];
        if rule.kind() != "package" {
            return None;
        }
        packages.push(rule.identifier().to_string());
    }
    (!packages.is_empty()).then_some(packages)
}

async fn run_package_units(cli: &Cli, session: Arc<Session>, units: Vec<PackageUnit>) -> Vec<(usize, UnitOutcome)> {
    let mut all_packages = BTreeSet::new();
    for unit in &units {
        for package in &unit.packages {
            all_packages.insert(package.clone());
        }
    }
    let all_packages: Vec<String> = all_packages.into_iter().collect();
    debug!(packages = ?all_packages, "Checking package batch");

    let missing = match missing_packages_ssh(&session, &all_packages).await {
        Ok(missing) => missing,
        Err(e) => return package_batch_failed(units, format!("package batch check failed: {e}")),
    };

    if !missing.is_empty()
        && let Err(e) = install_packages_ssh(session, &missing).await
    {
        return package_batch_failed(units, format!("package batch install failed: {e}"));
    }

    units
        .into_iter()
        .map(|unit| {
            let outputs = unit
                .packages
                .into_iter()
                .filter(|package| missing.contains(package))
                .map(|name| match cli.format {
                    Format::Human => format!("install {name}"),
                    Format::Json => serialize_json(&PackageOutput::AddPackage(PackageOutputSpec { name })),
                })
                .collect();
            (unit.index, UnitOutcome::Done(Arc::new(outputs)))
        })
        .collect()
}

fn package_batch_failed(units: Vec<PackageUnit>, message: String) -> Vec<(usize, UnitOutcome)> {
    units
        .into_iter()
        .map(|unit| {
            (
                unit.index,
                UnitOutcome::Failed(Arc::from(format!("rule '{}': {message}", unit.qualified))),
            )
        })
        .collect()
}

async fn missing_packages_ssh(session: &Session, packages: &[String]) -> Result<BTreeSet<String>, cook::Error> {
    if packages.is_empty() {
        return Ok(BTreeSet::new());
    }

    let mut command = session.command("dpkg-query");
    command
        .arg("-W")
        .arg("-f=${binary:Package}\\n")
        .arg("--")
        .args(packages);
    let output = command.output().await?;
    let stdout = String::from_utf8(output.stdout)?;
    let installed: BTreeSet<&str> = stdout.lines().collect();

    Ok(packages
        .iter()
        .filter(|package| !installed.contains(package.as_str()))
        .cloned()
        .collect())
}

async fn install_packages_ssh(session: Arc<Session>, packages: &BTreeSet<String>) -> Result<(), cook::Error> {
    let mut command = session.command("apt");
    command.arg("install").arg("-y").args(packages);
    let status = command.output().await?.status;
    if !status.success() {
        return Err(format!(
            "apt install failed for {}",
            packages.iter().cloned().collect::<Vec<_>>().join(", ")
        )
        .into());
    }
    Ok(())
}

/// Run all rules in a unit in order. Each rule checks itself, then applies its
/// modifications in order. `restart_on_changed` is passed to each check. Returns the rendered outputs of every modification
/// applied, or the first error encountered.
async fn run_unit_rules(
    cli: &Cli,
    state: &State,
    session: Arc<Session>,
    range: Range<usize>,
    restart_on_changed: bool,
) -> Result<Vec<String>, cook::Error> {
    let rules = state.rules();
    let mut outputs = Vec::new();
    for i in range {
        let rule = &rules[i];
        let rule = rule
            .downcast_ssh()
            .ok_or_else(|| cook::Error::from("rule cannot run over ssh"))?;
        let modifications = rule.check_ssh_with(&session, restart_on_changed).await?;

        for modification in modifications {
            let m = modification
                .downcast_ssh()
                .ok_or_else(|| cook::Error::from("modification cannot be applied over ssh"))?;
            m.apply_ssh(session.clone()).await?;
            outputs.push(render_modification(cli.format, modification.as_ref()));
        }
    }
    Ok(outputs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cook::{Schedule, UnitDeps};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    fn empty_deps() -> UnitDeps {
        UnitDeps {
            after: Vec::new(),
            requires: Vec::new(),
            restart_on: Vec::new(),
        }
    }

    #[tokio::test]
    async fn independent_units_are_scheduled_concurrently() {
        let schedule = Schedule {
            topo_order: vec![0, 1, 2],
            deps: vec![empty_deps(), empty_deps(), empty_deps()],
        };
        let running = Arc::new(AtomicUsize::new(0));
        let max_running = Arc::new(AtomicUsize::new(0));

        let outcomes = run_scheduled_units(&schedule, |ready| {
            ready
                .into_iter()
                .map(|(u, _)| {
                    let running = running.clone();
                    let max_running = max_running.clone();
                    async move {
                        let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                        max_running.fetch_max(now, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        running.fetch_sub(1, Ordering::SeqCst);
                        vec![(u, UnitOutcome::Done(Arc::new(vec![u.to_string()])))]
                    }
                    .boxed_local()
                })
                .collect()
        })
        .await;

        assert!(
            max_running.load(Ordering::SeqCst) > 1,
            "independent units did not overlap"
        );
        assert!(outcomes.iter().all(|outcome| matches!(outcome, UnitOutcome::Done(_))));
    }

    #[tokio::test]
    async fn requires_dependency_failure_skips_dependent_unit() {
        let schedule = Schedule {
            topo_order: vec![0, 1],
            deps: vec![
                empty_deps(),
                UnitDeps {
                    after: vec![0],
                    requires: vec![0],
                    restart_on: Vec::new(),
                },
            ],
        };
        let started = Arc::new(AtomicUsize::new(0));

        let outcomes = run_scheduled_units(&schedule, |ready| {
            ready
                .into_iter()
                .map(|(u, _)| {
                    let started = started.clone();
                    async move {
                        started.fetch_add(1, Ordering::SeqCst);
                        let outcome = if u == 0 {
                            UnitOutcome::Failed(Arc::from("failed"))
                        } else {
                            UnitOutcome::Done(Arc::new(Vec::new()))
                        };
                        vec![(u, outcome)]
                    }
                    .boxed_local()
                })
                .collect()
        })
        .await;

        assert_eq!(started.load(Ordering::SeqCst), 1, "skipped unit should not run");
        assert!(matches!(outcomes[0], UnitOutcome::Failed(_)));
        assert!(matches!(outcomes[1], UnitOutcome::Skipped));
    }

    #[tokio::test]
    async fn scheduler_offers_ready_units_together_for_batching() {
        let schedule = Schedule {
            topo_order: vec![0, 1, 2],
            deps: vec![empty_deps(), empty_deps(), empty_deps()],
        };
        let batch_count = Arc::new(AtomicUsize::new(0));

        let outcomes = run_scheduled_units(&schedule, |ready| {
            let batch_count = batch_count.clone();
            vec![
                async move {
                    batch_count.fetch_add(1, Ordering::SeqCst);
                    ready
                        .into_iter()
                        .map(|(u, _)| (u, UnitOutcome::Done(Arc::new(Vec::new()))))
                        .collect()
                }
                .boxed_local(),
            ]
        })
        .await;

        assert_eq!(batch_count.load(Ordering::SeqCst), 1);
        assert!(outcomes.iter().all(|outcome| matches!(outcome, UnitOutcome::Done(_))));
    }

    #[test]
    fn change_group_has_rule_header_and_indented_changes() {
        colored::control::set_override(false);
        let changes = vec!["install".to_string(), "restart".to_string()];
        assert_eq!(
            format_change_group("root@algo", "service:admin", &changes),
            "[changed] root@algo: service:admin\n    install\n    restart\n"
        );
    }

    #[test]
    fn host_complete_summary_counts_modifications() {
        colored::control::set_override(false);
        let summary = |modifications| {
            HostComplete {
                host: "root@algo".into(),
                completed: true,
                modifications,
            }
            .to_string()
        };
        assert_eq!(summary(0), "[success] root@algo: No modifications to run");
        assert_eq!(summary(1), "[success] root@algo: 1 modification applied");
        assert_eq!(summary(5), "[success] root@algo: 5 modifications applied");
    }
}
