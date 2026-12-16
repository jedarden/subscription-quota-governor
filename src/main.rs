use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Utc};
use clap::{Parser, Subcommand};
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use subscription_governor::config::{
    AccountConfig, ActuatorConfig, Config, FederationConfig, ResourceSourceConfig, SourceConfig,
};
use subscription_governor::controller::{
    apply_backpressure, evaluate_pool, CreditDeadlineAdvisory, Decision,
};
use subscription_governor::federation::{
    self, FederationHost, PeerFreshness, PeerMoment, PeerQuotaSample, PeerRecord, PeerTable,
};
use subscription_governor::fleet;
use subscription_governor::model::{DemandSummary, QuotaSnapshot, ResourceSnapshot};
use subscription_governor::ownership::{self, OwnershipCycle};
use subscription_governor::placement::{self, HostPlacement};
use subscription_governor::source;
use subscription_governor::state::{State, StateLock};

#[derive(Debug, Parser)]
#[command(name = "subgov", version, about)]
struct Cli {
    #[arg(short, long, default_value = "governor.yaml")]
    config: PathBuf,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Parse and validate the configuration.
    Check,
    /// Fetch and print one account's normalized quota snapshot.
    Snapshot {
        account: String,
        /// Fetch the configured resource snapshot for one fleet host.
        #[arg(long)]
        host: Option<String>,
    },
    /// Evaluate accounts, optionally actuating fleet targets.
    Run {
        /// Perform one cycle and exit.
        #[arg(long)]
        once: bool,
        /// Print decisions and persist observations without changing targets.
        #[arg(long)]
        observe_only: bool,
    },
    /// Print each account's readiness classification from the last
    /// completed cycle, without inspecting credentials or live sources.
    Status,
    /// Watch cached quota and controller metrics without contacting providers.
    #[command(alias = "tui")]
    Dashboard {
        /// One or more governor configurations to display together.
        #[arg(long, required = true, num_args = 1..)]
        configs: Vec<PathBuf>,
        #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u64).range(1..=86400))]
        interval_seconds: u64,
        /// Print one frame and exit (also the default with redirected output).
        #[arg(long)]
        once: bool,
        /// Print a machine-readable cached frame and exit.
        #[arg(long)]
        json: bool,
    },
    /// Check that every configured NEEDLE adapter is ready to actuate.
    Doctor,
    /// Print this instance's read-only federation peer record (plan.md
    /// §28.4/§28.13). Polls no source, observes no worker, actuates
    /// nothing; the §28.3 pull transport runs this over SSH.
    PeerState {
        /// Print the machine-readable peer record (the only format).
        #[arg(long, required = true)]
        json: bool,
    },
    /// Pull configured peers and report freshness, workers and ownership overlap.
    Peers {
        /// Print the report as one JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Read a no-secret inventory and reject overlapping controller ownership.
    Preflight {
        /// JSON inventory assembled from the read-only host inspection procedure.
        #[arg(short, long)]
        inventory: PathBuf,
    },
}

/// Stable exit-code categories (plan.md §12). Each carries the underlying
/// error so the top-level handler can print it once, uniformly.
enum GovernorError {
    /// 2: CLI or configuration error.
    CliOrConfig(anyhow::Error),
    /// 3: state ownership or persistence failure.
    State(anyhow::Error),
    /// 4: one or more source/observer failures.
    Source(anyhow::Error),
    /// 5: actuation failure.
    Actuation(anyhow::Error),
    /// 6: a configured actuator failed a doctor readiness check.
    Doctor(anyhow::Error),
}

impl GovernorError {
    fn exit_code(&self) -> u8 {
        match self {
            Self::CliOrConfig(_) => 2,
            Self::State(_) => 3,
            Self::Source(_) => 4,
            Self::Actuation(_) => 5,
            Self::Doctor(_) => 6,
        }
    }

    fn error(&self) -> &anyhow::Error {
        match self {
            Self::CliOrConfig(error)
            | Self::State(error)
            | Self::Source(error)
            | Self::Actuation(error)
            | Self::Doctor(error) => error,
        }
    }
}

fn main() -> ExitCode {
    match run_cli() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!(
                "{}",
                json!({
                    "event": "fatal_error",
                    "time": Utc::now(),
                    "exit_code": error.exit_code(),
                    "error": format!("{:#}", error.error()),
                })
            );
            ExitCode::from(error.exit_code())
        }
    }
}

fn run_cli() -> Result<(), GovernorError> {
    let cli = Cli::parse();
    if let Commands::Preflight { inventory } = &cli.command {
        return subscription_governor::preflight::run(inventory)
            .map_err(GovernorError::CliOrConfig);
    }
    if let Commands::Dashboard {
        configs,
        interval_seconds,
        once,
        json,
    } = &cli.command
    {
        return subscription_governor::dashboard::run(configs, *interval_seconds, *once, *json)
            .map_err(GovernorError::State);
    }
    let config = Config::load(&cli.config).map_err(GovernorError::CliOrConfig)?;
    match cli.command {
        Commands::Check => {
            println!(
                "configuration is valid ({} accounts)",
                config.accounts.len()
            );
            Ok(())
        }
        Commands::Snapshot { account, host } => snapshot(&config, &account, host.as_deref()),
        Commands::Run { once, observe_only } => run(config, once, observe_only),
        Commands::Status => status(&config),
        Commands::PeerState { json: true } => peer_state(&config),
        Commands::PeerState { json: false } => unreachable!("clap requires --json"),
        Commands::Peers { json } => peers(&config, json),
        Commands::Doctor => doctor(&config),
        Commands::Preflight { .. } => unreachable!("preflight handled before config loading"),
        Commands::Dashboard { .. } => unreachable!("dashboard handled before config loading"),
    }
}

fn doctor(config: &Config) -> Result<(), GovernorError> {
    let mut targets = Vec::new();
    for (account_name, account) in &config.accounts {
        if let Some(hosts) = &account.fleet.hosts {
            for (host_id, host) in hosts {
                if let ActuatorConfig::NeedleRun { adapter, .. } = &host.actuator {
                    targets.push((account_name.clone(), Some(host_id.clone()), adapter.clone()));
                }
            }
        } else if let ActuatorConfig::NeedleRun { adapter, .. } = &account.fleet.actuator {
            targets.push((account_name.clone(), None, adapter.clone()));
        }
    }

    if targets.is_empty() {
        println!(
            "{}",
            json!({
                "event": "doctor_check",
                "check": "needle_adapter_parity",
                "status": "skipped",
                "message": "no needle_run actuators are configured",
            })
        );
        return Ok(());
    }

    let mut failures = 0;
    for (account, host, adapter) in targets {
        let result = fleet::check_needle_adapter(&adapter);
        let (status, message) = match result {
            Ok(()) => (
                "pass",
                format!("NEEDLE adapter {adapter} is ready; probe exited 0"),
            ),
            Err(error) => {
                failures += 1;
                ("fail", format!("{error:#}"))
            }
        };
        println!(
            "{}",
            json!({
                "event": "doctor_check",
                "check": "needle_adapter_parity",
                "account": account,
                "host": host,
                "adapter": adapter,
                "status": status,
                "message": message,
                "time": Utc::now(),
            })
        );
    }

    if failures > 0 {
        Err(GovernorError::Doctor(anyhow!(
            "{failures} configured NEEDLE adapter(s) failed readiness checks"
        )))
    } else {
        Ok(())
    }
}

fn snapshot(config: &Config, account: &str, host_id: Option<&str>) -> Result<(), GovernorError> {
    let account_config = config
        .accounts
        .get(account)
        .with_context(|| format!("unknown account {account}"))
        .map_err(GovernorError::CliOrConfig)?;

    if let Some(host_id) = host_id {
        let resource_source = configured_host_resource_source(account_config, account, host_id)
            .map_err(GovernorError::CliOrConfig)?;
        let snapshot =
            collect_host_resource(host_id, resource_source).map_err(GovernorError::Source)?;
        println!(
            "{}",
            serde_json::to_string_pretty(&snapshot)
                .map_err(|e| { GovernorError::Source(e.into()) })?
        );
        return Ok(());
    }

    (|| -> Result<()> {
        let snapshot = source::collect(&account_config.source)?;
        println!("{}", serde_json::to_string_pretty(&snapshot)?);
        Ok(())
    })()
    .map_err(GovernorError::Source)
}

fn configured_host_resource_source<'a>(
    account_config: &'a subscription_governor::config::AccountConfig,
    account: &str,
    host_id: &str,
) -> Result<&'a ResourceSourceConfig> {
    let hosts = account_config
        .fleet
        .hosts
        .as_ref()
        .filter(|hosts| !hosts.is_empty())
        .with_context(|| format!("account {account} does not configure fleet.hosts"))?;
    let host = hosts
        .get(host_id)
        .with_context(|| format!("account {account} has no configured host {host_id}"))?;
    host.resource_source.as_ref().with_context(|| {
        format!("account {account} host {host_id} has no resource_source configured")
    })
}

/// Prints one JSONL line per configured account classifying it as
/// `healthy_learning`, `intentional_hold`, `provider_failure`,
/// `stale_drain`, or `actuation_failure` (plan.md §16 WP6), read from the
/// sidecar status file the run loop writes after every cycle. This never
/// contacts a source, observer, or actuator, so it never needs credentials
/// and never blocks on a live provider.
/// Prints one read-only peer record (plan.md §28.4/§28.13). The only state
/// this writes is the instance's own identity: the persisted random
/// instance id and the monotonic record sequence the next record carries.
/// Fleet observation, sources and actuators are never touched, so a peer
/// pull can never perturb the host it reads (§28.3).
fn peer_state(config: &Config) -> Result<(), GovernorError> {
    let record = subscription_governor::federation::build_local_record(config, Utc::now())
        .map_err(GovernorError::State)?;
    println!("{}", record.to_json().map_err(GovernorError::State)?);
    Ok(())
}

/// A live, one-shot peer probe. Its freshness is measured from this command's
/// receipt, as in the controller's PeerTable. The peer's wall-clock timestamp
/// is displayed only as a diagnostic; it never decides freshness (§28.7).
#[derive(Debug, Serialize)]
struct PeerReport {
    host_id: String,
    generated_at: DateTime<Utc>,
    peer_stale_after_seconds: u64,
    peer_expiry_seconds: u64,
    peers: Vec<PeerStatus>,
    workers_per_host: BTreeMap<String, BTreeMap<String, Option<u32>>>,
    overlap_complete: bool,
    workspace_overlaps: Vec<WorkspaceOverlap>,
    prefix_overlaps: Vec<PrefixOverlap>,
}

#[derive(Debug, Serialize)]
struct PeerStatus {
    host_id: String,
    staleness: &'static str,
    /// Age of the peer's claimed publication time, for diagnosis only.
    record_age_seconds: Option<i64>,
    observed_at: Option<DateTime<Utc>>,
    error: Option<&'static str>,
}

#[derive(Debug, Default, Deserialize)]
struct LocalWorkerDigest {
    #[serde(default)]
    current_workers: Option<u32>,
}

#[derive(Debug, Serialize)]
struct WorkspaceOverlap {
    origin: String,
    paths_by_host: BTreeMap<String, Vec<String>>,
    owner: String,
    excluded_hosts: Vec<String>,
}

#[derive(Debug, Serialize)]
struct PrefixOverlap {
    prefix: String,
    hosts: Vec<String>,
}

fn peers(config: &Config, as_json: bool) -> Result<(), GovernorError> {
    use subscription_governor::federation::{
        self, PeerFreshness, PeerMoment, PeerPullError, PeerRecord, PeerRejection, PeerTable,
    };

    let federation = config.federation.as_ref().ok_or_else(|| {
        GovernorError::CliOrConfig(anyhow!(
            "peers requires a federation: block (federation.host_id)"
        ))
    })?;
    let local_origins = federation::local_workspace_origins(config);
    let mut workers_per_host = BTreeMap::new();
    let local_status: BTreeMap<String, LocalWorkerDigest> = fs::read(config.status_path())
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    workers_per_host.insert(
        federation.host_id.clone(),
        config
            .accounts
            .keys()
            .map(|account| {
                (
                    account.clone(),
                    local_status
                        .get(account)
                        .and_then(|status| status.current_workers),
                )
            })
            .collect(),
    );

    let mut table = PeerTable::new(federation, Instant::now());
    let mut records: Vec<PeerRecord> = Vec::new();
    let mut statuses = Vec::new();
    for peer in &federation.peers {
        let fetched = federation::pull_peer_record(peer);
        let pulled_record = fetched.as_ref().ok().cloned();
        let now = PeerMoment::now();
        let accepted = table.ingest(peer, fetched, &now);
        // Ingest owns its result, while the report needs the accepted record.
        // A failed or rejected pull contributes no workers or overlap claims.
        let status = match accepted {
            Ok(()) => {
                let record = pulled_record.expect("accepted pull has a record");
                let mut account_workers: BTreeMap<String, Option<u32>> = config
                    .accounts
                    .keys()
                    .map(|account| (account.clone(), Some(0)))
                    .collect();
                for (account, details) in &record.accounts {
                    account_workers.insert(
                        account.clone(),
                        Some(details.pools.values().fold(0u32, |total, pool| {
                            total.saturating_add(pool.governed_workers)
                        })),
                    );
                }
                workers_per_host.insert(peer.host_id.clone(), account_workers);
                let freshness = table.freshness(&peer.host_id, &now);
                let status = PeerStatus {
                    host_id: peer.host_id.clone(),
                    staleness: match freshness {
                        Some(PeerFreshness::Fresh) => "fresh",
                        Some(PeerFreshness::Stale) => "stale",
                        Some(PeerFreshness::Expired) => "expired",
                        None => "unknown",
                    },
                    record_age_seconds: Some((now.wall - record.observed_at).num_seconds()),
                    observed_at: Some(record.observed_at),
                    error: None,
                };
                records.push(record);
                status
            }
            Err(error) => {
                workers_per_host.insert(
                    peer.host_id.clone(),
                    config
                        .accounts
                        .keys()
                        .map(|account| (account.clone(), None))
                        .collect(),
                );
                let reason = match error {
                    PeerRejection::FetchFailed {
                        source: PeerPullError::Transport { .. },
                    } => "transport_failed",
                    PeerRejection::FetchFailed {
                        source: PeerPullError::Record { .. },
                    } => "invalid_record",
                    PeerRejection::ClockSkew { .. } => "clock_skew",
                    PeerRejection::HostMismatch { .. } => "host_mismatch",
                    PeerRejection::Unconfigured { .. } => "unconfigured_peer",
                };
                PeerStatus {
                    host_id: peer.host_id.clone(),
                    staleness: "stale",
                    record_age_seconds: None,
                    observed_at: None,
                    error: Some(reason),
                }
            }
        };
        statuses.push(status);
    }

    let (workspace_overlaps, prefix_overlaps) = peer_overlaps(
        &federation.host_id,
        &local_origins,
        &federation::local_worker_prefixes(config),
        &records,
        &federation.repo_owners,
    );
    let report = PeerReport {
        host_id: federation.host_id.clone(),
        generated_at: Utc::now(),
        peer_stale_after_seconds: federation.peer_stale_after_seconds,
        peer_expiry_seconds: federation.peer_expiry_seconds,
        peers: statuses,
        workers_per_host,
        overlap_complete: records.len() == federation.peers.len(),
        workspace_overlaps,
        prefix_overlaps,
    };
    if as_json {
        println!(
            "{}",
            serde_json::to_string(&report).map_err(|error| GovernorError::State(error.into()))?
        );
    } else {
        print_peer_report(&report);
    }
    Ok(())
}

fn peer_overlaps(
    local_host: &str,
    local_origins: &BTreeMap<String, String>,
    local_prefixes: &BTreeMap<String, String>,
    records: &[subscription_governor::federation::PeerRecord],
    repo_owners: &BTreeMap<String, String>,
) -> (Vec<WorkspaceOverlap>, Vec<PrefixOverlap>) {
    let mut origins: BTreeMap<String, BTreeMap<String, Vec<String>>> = BTreeMap::new();
    let mut prefixes: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (path, origin) in local_origins {
        origins
            .entry(report_origin(origin))
            .or_default()
            .entry(local_host.to_owned())
            .or_default()
            .push(path.clone());
    }
    for prefix in local_prefixes.values() {
        prefixes
            .entry(prefix.clone())
            .or_default()
            .insert(local_host.to_owned());
    }
    for record in records {
        for (path, origin) in &record.workspace_origins {
            origins
                .entry(report_origin(origin))
                .or_default()
                .entry(record.host_id.clone())
                .or_default()
                .push(path.clone());
        }
        for prefix in ownership::claimed_prefixes(record) {
            prefixes
                .entry(prefix)
                .or_default()
                .insert(record.host_id.clone());
        }
    }
    let workspace_overlaps = origins
        .into_iter()
        .filter_map(|(origin, paths_by_host)| {
            if paths_by_host.len() < 2 {
                return None;
            }
            let owner = ownership::workspace_owner(
                &origin,
                repo_owners,
                paths_by_host.keys().map(String::as_str),
            );
            let excluded_hosts = paths_by_host
                .keys()
                .filter(|host| **host != owner)
                .cloned()
                .collect();
            Some(WorkspaceOverlap {
                origin,
                paths_by_host,
                owner,
                excluded_hosts,
            })
        })
        .collect();
    let prefix_overlaps = prefixes
        .into_iter()
        .filter_map(|(prefix, hosts)| {
            (hosts.len() > 1).then_some(PrefixOverlap {
                prefix,
                hosts: hosts.into_iter().collect(),
            })
        })
        .collect();
    (workspace_overlaps, prefix_overlaps)
}

/// Peer records normally contain sanitized git origins. Normalize again at
/// this output boundary because a remote record can still carry userinfo.
/// Query and fragment components are omitted because they can carry tokens.
fn report_origin(origin: &str) -> String {
    let base = origin.split(['?', '#']).next().unwrap_or(origin);
    let (scheme, rest) = match base.split_once("://") {
        Some((scheme, rest)) => (format!("{scheme}://"), rest),
        None => (String::new(), base),
    };
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = rest.split_at(authority_end);
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    format!("{scheme}{host}{path}")
}

fn print_peer_report(report: &PeerReport) {
    println!("host: {}", report.host_id);
    for peer in &report.peers {
        match (peer.record_age_seconds, peer.error) {
            (Some(age), _) => println!(
                "peer {}: {} (record age {}s; receiver age starts at this pull)",
                peer.host_id, peer.staleness, age
            ),
            (_, Some(error)) => println!("peer {}: {} ({error})", peer.host_id, peer.staleness),
            _ => println!("peer {}: {}", peer.host_id, peer.staleness),
        }
    }
    println!("workers per host:");
    for (host, accounts) in &report.workers_per_host {
        for (account, count) in accounts {
            let count = count.map_or_else(|| "unknown".to_owned(), |count| count.to_string());
            println!("  {host} {account}: {count}");
        }
    }
    if !report.overlap_complete {
        println!("overlap: incomplete (one or more peers did not return a usable record)");
    }
    for overlap in &report.workspace_overlaps {
        let hosts: Vec<_> = overlap.paths_by_host.keys().map(String::as_str).collect();
        println!(
            "workspace overlap {}: hosts {}, owner {}",
            overlap.origin,
            hosts.join(", "),
            overlap.owner
        );
    }
    for overlap in &report.prefix_overlaps {
        println!(
            "worker prefix overlap {}: hosts {}",
            overlap.prefix,
            overlap.hosts.join(", ")
        );
    }
}

#[cfg(test)]
mod peer_report_tests {
    use super::*;
    use subscription_governor::federation::{
        PeerAccount, PeerPool, PeerReadyDemand, PeerRecord, PEER_RECORD_SCHEMA_VERSION,
    };

    fn record(host: &str, origin: &str, prefix: &str) -> PeerRecord {
        PeerRecord {
            schema_version: PEER_RECORD_SCHEMA_VERSION,
            instance_id: format!("instance-{host}"),
            host_id: host.to_owned(),
            record_seq: 1,
            observed_at: Utc::now(),
            accounts: BTreeMap::from([(
                "acct".to_owned(),
                PeerAccount {
                    account_id: "acct".to_owned(),
                    account_fingerprint: subscription_governor::federation::account_fingerprint(
                        "acct",
                    ),
                    pools: BTreeMap::from([(
                        prefix.to_owned(),
                        PeerPool {
                            governed_workers: 2,
                            pending_launches: 0,
                            desired: 2,
                            quota_sample: None,
                            ready_demand: PeerReadyDemand::default(),
                        },
                    )]),
                },
            )]),
            host_ceiling: None,
            host_reservations: BTreeMap::new(),
            resource_reserve: None,
            workspace_origins: BTreeMap::from([(format!("/work/{host}"), origin.to_owned())]),
        }
    }

    #[test]
    fn reports_workspace_and_worker_prefix_overlap_with_explicit_owner() {
        let local_origins = BTreeMap::from([(
            "/work/local".to_owned(),
            "https://example.test/repo.git".to_owned(),
        )]);
        let local_prefixes = BTreeMap::from([("acct".to_owned(), "sg-acct-".to_owned())]);
        let records = vec![record(
            "remote",
            "https://example.test/repo.git",
            "sg-acct-",
        )];
        let owners = BTreeMap::from([(
            "https://example.test/repo.git".to_owned(),
            "remote".to_owned(),
        )]);

        let (workspaces, prefixes) =
            peer_overlaps("local", &local_origins, &local_prefixes, &records, &owners);

        assert_eq!(workspaces.len(), 1);
        assert_eq!(workspaces[0].owner, "remote");
        assert_eq!(workspaces[0].excluded_hosts, vec!["local"]);
        assert_eq!(workspaces[0].paths_by_host["local"], vec!["/work/local"]);
        assert_eq!(workspaces[0].paths_by_host["remote"], vec!["/work/remote"]);
        assert_eq!(prefixes.len(), 1);
        assert_eq!(prefixes[0].prefix, "sg-acct-");
        assert_eq!(prefixes[0].hosts, vec!["local", "remote"]);
    }

    #[test]
    fn reports_peer_to_peer_overlap_without_local_claim() {
        let records = vec![
            record("zeta", "https://example.test/shared.git", "sg-zeta-"),
            record("alpha", "https://example.test/shared.git", "sg-alpha-"),
        ];
        let (workspaces, prefixes) = peer_overlaps(
            "local",
            &BTreeMap::new(),
            &BTreeMap::new(),
            &records,
            &BTreeMap::new(),
        );
        assert_eq!(workspaces.len(), 1);
        assert_eq!(workspaces[0].owner, "alpha");
        assert_eq!(workspaces[0].excluded_hosts, vec!["zeta"]);
        assert!(prefixes.is_empty());
    }

    #[test]
    fn redacts_peer_origin_userinfo_before_overlap_reporting() {
        let local_origins = BTreeMap::from([(
            "/work/local".to_owned(),
            "https://example.test/repo.git".to_owned(),
        )]);
        let records = vec![record(
            "remote",
            "https://user:secret-token@example.test/repo.git?access_key=private",
            "sg-remote-",
        )];
        let (workspaces, _) = peer_overlaps(
            "local",
            &local_origins,
            &BTreeMap::new(),
            &records,
            &BTreeMap::new(),
        );
        assert_eq!(workspaces.len(), 1);
        assert_eq!(workspaces[0].origin, "https://example.test/repo.git");
        let output = serde_json::to_string(&workspaces).unwrap();
        assert!(!output.contains("secret-token"));
        assert!(!output.contains("access_key"));
        assert_eq!(
            report_origin("git:secret-token@example.test:repo.git"),
            "example.test:repo.git"
        );
    }
}

fn status(config: &Config) -> Result<(), GovernorError> {
    let path = config.status_path();
    let recorded: BTreeMap<String, AccountReadiness> = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("failed to parse status file {}", path.display()))
            .map_err(GovernorError::State)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
        Err(error) => {
            return Err(GovernorError::State(
                anyhow::Error::new(error)
                    .context(format!("failed to read status file {}", path.display())),
            ))
        }
    };
    for name in config.accounts.keys() {
        let line = match recorded.get(name) {
            Some(readiness) => json!({
                "event": "status",
                "account": name,
                "time": Utc::now(),
                "status": readiness,
            }),
            None => json!({
                "event": "status",
                "account": name,
                "time": Utc::now(),
                "status": {"state": "unknown", "reason": "no cycle has completed yet"},
            }),
        };
        println!(
            "{}",
            serde_json::to_string(&line).map_err(|error| GovernorError::State(error.into()))?
        );
    }
    Ok(())
}

fn run(config: Config, once: bool, observe_only: bool) -> Result<(), GovernorError> {
    let state_path = config.state_path();
    let _lock = StateLock::acquire(&state_path).map_err(GovernorError::State)?;
    if config
        .federation
        .as_ref()
        .is_some_and(|f| !f.peers.is_empty())
    {
        let initial =
            ownership::refresh_ownership(&config, Utc::now()).map_err(GovernorError::State)?;
        for event in initial.events {
            println!("{event}");
        }
    }
    let (mut state, quarantined) = State::load(&state_path).map_err(GovernorError::State)?;
    if let Some(quarantined) = quarantined {
        eprintln!(
            "{}",
            json!({
                "event": "state_quarantined",
                "time": Utc::now(),
                "state_path": state_path.display().to_string(),
                "quarantined_path": quarantined.quarantined_path.display().to_string(),
                "error": quarantined.error,
            })
        );
    }
    let shutdown = install_shutdown_flag().map_err(GovernorError::State)?;
    let mut federation_runtime = config
        .federation
        .as_ref()
        .filter(|f| !f.peers.is_empty())
        .map(FederationRuntime::new);
    let interval = Duration::from_secs(config.poll_interval_seconds);
    let mut anchor = Instant::now();
    let mut scheduled_at: Option<Instant> = None;
    let status_path = config.status_path();
    loop {
        let cycle_started_at = Instant::now();
        let (late, skipped_cycles) = schedule_drift(scheduled_at, cycle_started_at, interval);
        let outcome = run_cycle(
            &config,
            &mut state,
            observe_only,
            &shutdown,
            federation_runtime.as_mut(),
        );
        println!(
            "{}",
            serde_json::to_string(&json!({
                "event": "cycle_metrics",
                "time": Utc::now(),
                "duration_ms": cycle_started_at.elapsed().as_millis() as u64,
                "late": late,
                "skipped_cycles": skipped_cycles,
                "accounts_total": config.accounts.len(),
                "observation_failures": outcome.observation_failures,
                "actuation_failures": outcome.actuation_failures,
            }))
            .expect("cycle_metrics always serializes")
        );
        state.save(&state_path).map_err(GovernorError::State)?;
        let status_result = merge_status_report(&status_path, &outcome.statuses);
        if let Err(error) = &status_result {
            eprintln!(
                "{}",
                json!({"event": "status_write_error", "time": Utc::now(), "error": format!("{error:#}")})
            );
        }
        if status_result.is_ok() {
            if let Some(federation) = &config.federation {
                for pool in &outcome.observed_pending {
                    ownership::clear_pending_launches_pool(
                        &federation.pending_launches_path(&config),
                        pool,
                    )
                    .map_err(GovernorError::State)?;
                }
            }
        }
        if once {
            if outcome.actuation_failures > 0 {
                return Err(GovernorError::Actuation(anyhow!(
                    "{} account(s) failed actuation",
                    outcome.actuation_failures
                )));
            }
            if outcome.observation_failures > 0 {
                return Err(GovernorError::Source(anyhow!(
                    "{} account(s) failed",
                    outcome.observation_failures
                )));
            }
            return Ok(());
        }
        if shutdown.load(Ordering::SeqCst) {
            shutdown_complete();
            return Ok(());
        }
        let (next_anchor, sleep_for) = advance_schedule(anchor, interval, Instant::now());
        anchor = next_anchor;
        scheduled_at = Some(next_anchor);
        interruptible_sleep(sleep_for + bounded_jitter(interval), &shutdown);
        if shutdown.load(Ordering::SeqCst) {
            shutdown_complete();
            return Ok(());
        }
    }
}

/// An account's readiness classification (plan.md §16 WP6 definition of
/// done): distinguishes healthy learning, an intentional hold at the
/// configured target, a provider/observer failure, a stale-data drain, and
/// an actuation failure -- all without exposing credentials or raw
/// provider errors.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ReadinessState {
    HealthyLearning,
    IntentionalHold,
    ProviderFailure,
    StaleDrain,
    ActuationFailure,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct AccountReadiness {
    state: ReadinessState,
    reason: String,
    updated_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    observed_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    current_workers: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    desired_workers: Option<u32>,
    /// The demand publisher's lane-starvation verdict, surfaced verbatim from
    /// the quota snapshot (subgov-6db97205): counted ready demand exists while
    /// every lane worker stayed exhausted across more than 2 consecutive
    /// refreshes. It is an alarm surface only -- actuation never reads it.
    #[serde(skip_serializing_if = "Option::is_none")]
    lane_starved: Option<bool>,
    /// The publisher's compact ready/blocked demand summary, retained as a
    /// daily operator line even when the quota sample itself is stale.
    #[serde(skip_serializing_if = "Option::is_none")]
    demand_summary: Option<DemandSummary>,
}

fn readiness_for_decision(decision: &Decision) -> AccountReadiness {
    let base = AccountReadiness {
        state: ReadinessState::HealthyLearning,
        reason: String::new(),
        updated_at: Utc::now(),
        observed_at: Some(decision.observed_at),
        current_workers: Some(decision.current_workers),
        desired_workers: Some(decision.desired_workers),
        lane_starved: None,
        demand_summary: None,
    };
    if decision.stale {
        return AccountReadiness {
            state: ReadinessState::StaleDrain,
            reason: "stale_data_holding".to_owned(),
            ..base
        };
    }
    let intentional_hold = decision
        .windows
        .iter()
        .any(|window| window.reason == "target_reached")
        || decision
            .banked_resets
            .as_ref()
            .is_some_and(|banked| banked.manual_redemption_recommended);
    if intentional_hold {
        return AccountReadiness {
            state: ReadinessState::IntentionalHold,
            reason: "target_reached".to_owned(),
            ..base
        };
    }
    let binding = decision
        .binding_window
        .as_ref()
        .and_then(|id| decision.windows.iter().find(|window| &window.id == id))
        .or_else(|| {
            decision
                .windows
                .iter()
                .find(|window| window.desired_workers == decision.desired_workers)
        });
    let reason = binding
        .map(|window| window.reason.clone())
        .unwrap_or_else(|| "healthy".to_owned());
    AccountReadiness { reason, ..base }
}

fn readiness_for_failure(failure: &AccountFailure) -> AccountReadiness {
    let (state, reason) = match failure {
        AccountFailure::Observation(_) => {
            (ReadinessState::ProviderFailure, "source_or_observer_error")
        }
        AccountFailure::Actuation(_) => (ReadinessState::ActuationFailure, "actuator_error"),
    };
    AccountReadiness {
        state,
        reason: reason.to_owned(),
        updated_at: Utc::now(),
        observed_at: None,
        current_workers: None,
        desired_workers: None,
        lane_starved: None,
        demand_summary: None,
    }
}

/// Reads the existing status file (tolerating a missing or corrupt file by
/// starting empty, since this is a derived, best-effort surface rather than
/// durable state), applies `updates` on top, and atomically rewrites it.
fn merge_status_report(path: &Path, updates: &BTreeMap<String, AccountReadiness>) -> Result<()> {
    let mut recorded: BTreeMap<String, AccountReadiness> = fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    for (name, readiness) in updates {
        recorded.insert(name.clone(), readiness.clone());
    }
    write_status_report(path, &recorded)
}

fn write_status_report(path: &Path, statuses: &BTreeMap<String, AccountReadiness>) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create status directory {}", parent.display()))?;
    let temporary = temporary_status_path(path);
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)
            .with_context(|| format!("failed to create {}", temporary.display()))?;
        serde_json::to_writer_pretty(&mut file, statuses)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&temporary, path)
            .with_context(|| format!("failed to install status {}", path.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn temporary_status_path(path: &Path) -> PathBuf {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("status.json");
    path.with_file_name(format!(".{file_name}.{}.tmp", std::process::id()))
}

/// Installs a SIGTERM/SIGINT handler that flips a shared flag rather than
/// terminating the process immediately, so the run loop can finish or
/// abandon the in-flight cycle and persist valid state before exiting.
fn install_shutdown_flag() -> Result<Arc<AtomicBool>> {
    let shutdown = Arc::new(AtomicBool::new(false));
    let handler_flag = Arc::clone(&shutdown);
    ctrlc::set_handler(move || {
        handler_flag.store(true, Ordering::SeqCst);
    })
    .context("failed to install SIGINT/SIGTERM handler")?;
    Ok(shutdown)
}

fn shutdown_complete() {
    eprintln!(
        "{}",
        json!({"event": "shutdown", "time": Utc::now(), "reason": "signal"})
    );
}

/// Sleeps for `duration`, but returns promptly (within one `STEP`) once
/// `shutdown` is set instead of blocking for the full duration.
fn interruptible_sleep(duration: Duration, shutdown: &AtomicBool) {
    const STEP: Duration = Duration::from_millis(200);
    let mut remaining = duration;
    while remaining > Duration::ZERO {
        if shutdown.load(Ordering::SeqCst) {
            return;
        }
        let slice = remaining.min(STEP);
        thread::sleep(slice);
        remaining -= slice;
    }
}

/// Advances a monotonic-clock schedule by one interval from `anchor`.
///
/// Anchoring to the prior anchor plus the interval (rather than to `now`
/// after each cycle finishes) keeps the long-run cadence at exactly
/// `interval` regardless of how long each cycle took, so per-cycle work
/// never accumulates as schedule drift. If a cycle overran the interval,
/// the anchor resyncs to `now` so a slow cycle doesn't trigger a burst of
/// back-to-back catch-up cycles trying to make up for lost time.
fn advance_schedule(anchor: Instant, interval: Duration, now: Instant) -> (Instant, Duration) {
    let next_anchor = anchor + interval;
    if next_anchor > now {
        (next_anchor, next_anchor - now)
    } else {
        (now, Duration::ZERO)
    }
}

/// The maximum delay `bounded_jitter` can add for `interval` -- 10%, capped
/// at 30s. Factored out so `schedule_drift`'s late threshold matches
/// `bounded_jitter`'s actual ceiling exactly, without depending on which
/// random value a given call produced.
fn max_bounded_jitter(interval: Duration) -> Duration {
    interval.mul_f64(0.1).min(Duration::from_secs(30))
}

/// A random delay up to 10% of `interval` (capped at 30s) so that many
/// accounts/instances on the same interval don't all poll their upstream
/// providers at the same moment. The exact range is a deliberately
/// conservative placeholder pending observation-mode evidence (plan.md §21).
fn bounded_jitter(interval: Duration) -> Duration {
    let max_jitter = max_bounded_jitter(interval);
    if max_jitter.is_zero() {
        return Duration::ZERO;
    }
    let millis = rand::thread_rng().gen_range(0..=max_jitter.as_millis() as u64);
    Duration::from_millis(millis)
}

/// How far a cycle's actual start lagged the schedule, for the §13 "loop
/// duration and skipped/late cycles" metric. `scheduled_at` is `None` for
/// the very first cycle, which has no schedule to be late against, and
/// whenever `interval` is zero (nothing to be late relative to). A cycle
/// counts as "late" only once the drift exceeds the maximum jitter
/// `bounded_jitter` could have added for this `interval` -- an ordinary
/// jittered wake is not a late cycle, only a cycle delayed by something else
/// (typically the previous cycle overrunning its interval). `skipped_cycles`
/// counts whole additional intervals that elapsed on top of that before this
/// cycle started (0 in the ordinary case).
fn schedule_drift(
    scheduled_at: Option<Instant>,
    started_at: Instant,
    interval: Duration,
) -> (bool, u64) {
    if interval.is_zero() {
        return (false, 0);
    }
    let Some(scheduled_at) = scheduled_at else {
        return (false, 0);
    };
    let drift = started_at.saturating_duration_since(scheduled_at);
    let late = drift > max_bounded_jitter(interval);
    let skipped_cycles = (drift.as_secs_f64() / interval.as_secs_f64()).floor() as u64;
    (late, skipped_cycles)
}

/// Per-cycle failure counts, split by the exit-code category (plan.md §12)
/// they map to: source/observer failures (exit 4) vs. actuation failures
/// (exit 5); and each processed account's readiness classification for the
/// status surface (plan.md §16 WP6).
#[derive(Debug, Default)]
struct CycleOutcome {
    observation_failures: usize,
    actuation_failures: usize,
    statuses: BTreeMap<String, AccountReadiness>,
    observed_pending: std::collections::BTreeSet<String>,
}

/// Why one account's cycle failed, carrying enough to both count it under
/// the right exit-code category and report it accurately.
enum AccountFailure {
    /// Quota source, worker observer, or controller evaluation failed.
    Observation(anyhow::Error),
    /// The fleet actuator failed to apply the desired worker count.
    Actuation(anyhow::Error),
}

impl AccountFailure {
    fn category(&self) -> &'static str {
        match self {
            Self::Observation(_) => "observation",
            Self::Actuation(_) => "actuation",
        }
    }

    fn error(&self) -> &anyhow::Error {
        match self {
            Self::Observation(error) | Self::Actuation(error) => error,
        }
    }
}

/// One account's §13 "planned metrics" line, emitted exactly once per
/// account per cycle regardless of success or failure -- unlike the
/// "decision" event (emitted only on success) and "account_error" event
/// (emitted only on failure), so a metrics consumer never has to correlate
/// two different event shapes just to count source/actuation success and
/// failure. Fields populated only as far as the cycle actually got are left
/// absent rather than defaulted, so e.g. a source failure never reports a
/// misleading `current_workers`.
#[derive(Debug, Serialize)]
struct AccountMetrics {
    event: &'static str,
    time: DateTime<Utc>,
    account: String,
    source_success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    sample_age_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    current_workers: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    desired_workers: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    decision_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    binding_window: Option<String>,
    windows: Vec<WindowMetrics>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hosts: Option<Vec<HostMetrics>>,
    actuation_attempted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    actuation_succeeded: Option<bool>,
}

#[derive(Debug, Serialize)]
struct WindowMetrics {
    id: String,
    used_fraction: f64,
    target_utilization: f64,
    seconds_until_reset: u64,
}

#[derive(Debug, Serialize)]
struct HostMetrics {
    host_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    resource_utilization: Option<HostResourceUtilization>,
    placed_workers: u32,
}

#[derive(Debug, Serialize)]
struct HostResourceUtilization {
    cpu_used_fraction: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory_used_fraction: Option<f64>,
}

#[derive(Clone, Debug, Serialize)]
struct HostDecisionRecord {
    host_id: String,
    resource_snapshot: Option<ResourceSnapshot>,
    current_workers: u32,
    headroom: f64,
    fresh: bool,
    eligible: bool,
    target_workers: u32,
}

impl AccountMetrics {
    fn new(account: String, time: DateTime<Utc>) -> Self {
        Self {
            event: "metrics",
            time,
            account,
            source_success: false,
            sample_age_seconds: None,
            current_workers: None,
            desired_workers: None,
            decision_reason: None,
            binding_window: None,
            windows: Vec::new(),
            hosts: None,
            actuation_attempted: false,
            actuation_succeeded: None,
        }
    }

    /// Fills in every field a successfully computed `decision` makes
    /// available: desired workers, the account-level decision reason (the
    /// same derivation `readiness_for_decision` uses, for consistency with
    /// the status surface), the binding window, and one `WindowMetrics` per
    /// observed window with `seconds_until_reset` computed relative to
    /// `now` and clamped to zero the same way `evaluate`'s own
    /// `sample_age_seconds` is (a reset already in the past, per §9.3
    /// `reset_due`, is reported as zero seconds away, never negative).
    fn apply_decision(&mut self, decision: &Decision, decision_reason: String, now: DateTime<Utc>) {
        self.desired_workers = Some(decision.desired_workers);
        self.decision_reason = Some(decision_reason);
        self.binding_window = decision.binding_window.clone();
        self.windows = decision
            .windows
            .iter()
            .map(|window| WindowMetrics {
                id: window.id.clone(),
                used_fraction: window.used_fraction,
                target_utilization: window.target_utilization,
                seconds_until_reset: window
                    .resets_at
                    .signed_duration_since(now)
                    .num_seconds()
                    .max(0) as u64,
            })
            .collect();
    }

    fn apply_host_placements(&mut self, hosts: &[HostDecisionRecord]) {
        self.hosts = Some(
            hosts
                .iter()
                .map(|host| HostMetrics {
                    host_id: host.host_id.clone(),
                    resource_utilization: host.resource_snapshot.as_ref().map(|snapshot| {
                        HostResourceUtilization {
                            cpu_used_fraction: 1.0 - snapshot.cpu_available_fraction,
                            memory_used_fraction: (snapshot.mem_total_mb > 0).then(|| {
                                1.0 - snapshot.mem_available_mb as f64
                                    / snapshot.mem_total_mb as f64
                            }),
                        }
                    }),
                    placed_workers: host.target_workers,
                })
                .collect(),
        );
    }
}

fn resource_source_as_source(source: &ResourceSourceConfig) -> SourceConfig {
    match source {
        ResourceSourceConfig::NormalizedFile { path } => {
            SourceConfig::NormalizedFile { path: path.clone() }
        }
        ResourceSourceConfig::NormalizedHttp {
            url,
            timeout_seconds,
        } => SourceConfig::NormalizedHttp {
            url: url.clone(),
            timeout_seconds: *timeout_seconds,
        },
        ResourceSourceConfig::Command { argv } => SourceConfig::Command { argv: argv.clone() },
    }
}

fn collect_host_resource(
    host_id: &str,
    resource_source: &ResourceSourceConfig,
) -> Result<ResourceSnapshot> {
    let snapshot = source::collect_resource(&resource_source_as_source(resource_source))?;
    if snapshot.host_id != host_id {
        return Err(anyhow!(
            "resource snapshot host_id {} does not match configured host {host_id}",
            snapshot.host_id
        ));
    }
    Ok(snapshot)
}

fn collect_host_resources(
    account: &str,
    account_config: &subscription_governor::config::AccountConfig,
) -> BTreeMap<String, ResourceSnapshot> {
    let mut resources = BTreeMap::new();
    if let Some(hosts) = &account_config.fleet.hosts {
        for (host_id, host) in hosts {
            let Some(resource_source) = &host.resource_source else {
                continue;
            };
            let result = collect_host_resource(host_id, resource_source);
            match result {
                Ok(snapshot) => {
                    resources.insert(host_id.clone(), snapshot);
                }
                Err(_) => {
                    eprintln!(
                        "{}",
                        json!({
                            "event": "host_resource_error",
                            "account": account,
                            "host_id": host_id,
                            "time": Utc::now(),
                            "category": "resource_observation",
                        })
                    );
                }
            }
        }
    }
    resources
}

fn host_decision_records(
    placements: &[HostPlacement],
    resources: &BTreeMap<String, ResourceSnapshot>,
) -> Vec<HostDecisionRecord> {
    placements
        .iter()
        .map(|placement| HostDecisionRecord {
            host_id: placement.host_id.clone(),
            resource_snapshot: resources.get(&placement.host_id).cloned(),
            current_workers: placement.current,
            headroom: placement.headroom,
            fresh: placement.fresh,
            eligible: placement.eligible,
            target_workers: placement.target,
        })
        .collect()
}

fn banked_reset_advisory_event(
    account: &str,
    time: DateTime<Utc>,
    advisory: &CreditDeadlineAdvisory,
) -> serde_json::Value {
    json!({
        "event": "banked_reset_advisory",
        "time": time,
        "account": account,
        "advisory": advisory,
    })
}

fn federated(config: &Config) -> bool {
    config
        .federation
        .as_ref()
        .is_some_and(|f| !f.peers.is_empty())
}

/// Accepted records survive a failed pull so §28.7 can count the last
/// published workers until expiry. PeerTable owns the monotonic freshness
/// clock; the parallel record map supplies identity and ceiling metadata.
struct FederationRuntime {
    table: PeerTable,
    records: BTreeMap<String, PeerRecord>,
}

impl FederationRuntime {
    fn new(config: &FederationConfig) -> Self {
        Self {
            table: PeerTable::new(config, Instant::now()),
            records: BTreeMap::new(),
        }
    }

    fn ingest_cycle(&mut self, config: &FederationConfig, ownership: &OwnershipCycle) {
        for record in &ownership.records {
            if let Some(peer) = config
                .peers
                .iter()
                .find(|peer| peer.host_id == record.host_id)
            {
                match self
                    .table
                    .ingest(peer, Ok(record.clone()), &PeerMoment::now())
                {
                    Ok(()) => {
                        self.records.insert(record.host_id.clone(), record.clone());
                    }
                    Err(error) => eprintln!(
                        "{}",
                        json!({"event":"peer_rejected","time":Utc::now(),"peer_host_id":peer.host_id,"error":error.to_string()})
                    ),
                }
            }
        }
        for event in self.table.drain_events() {
            println!("{event}");
        }
    }

    fn expired_hosts(&mut self, config: &FederationConfig) -> BTreeSet<String> {
        let moment = PeerMoment::now();
        config
            .peers
            .iter()
            .filter(|peer| {
                self.table.freshness(&peer.host_id, &moment) == Some(PeerFreshness::Expired)
            })
            .map(|peer| peer.host_id.clone())
            .collect()
    }

    #[allow(clippy::too_many_arguments)] // §28.6 needs the current local observation plus the configured peer view.
    fn shared_decision(
        &mut self,
        federation: &FederationConfig,
        local_record: &PeerRecord,
        name: &str,
        account: &AccountConfig,
        snapshot: &QuotaSnapshot,
        prior: &subscription_governor::state::AccountState,
        local_workers: u32,
        now: DateTime<Utc>,
    ) -> Result<(federation::SharedAccountDecision, bool)> {
        let local_account = local_record
            .accounts
            .get(name)
            .with_context(|| format!("local peer record has no account {name}"))?;
        let local_demand = local_account
            .pools
            .values()
            .map(|pool| pool.ready_demand.worker_bound())
            .fold(0u32, u32::saturating_add);
        let local_limit = account
            .fleet
            .hosts
            .as_ref()
            .and_then(|hosts| hosts.get(&federation.host_id))
            .and_then(|host| host.max_workers)
            .unwrap_or(account.fleet.max_workers);
        let mut hosts = vec![FederationHost {
            host_id: federation.host_id.clone(),
            workers: local_workers,
            ceiling: local_record
                .host_ceiling
                .as_ref()
                .map_or(local_limit, |ceiling| ceiling.workers)
                .min(local_limit),
            ready_demand: local_demand,
        }];
        let mut samples = Vec::<PeerQuotaSample>::new();
        if snapshot.fresh
            && now
                .signed_duration_since(snapshot.observed_at)
                .num_seconds()
                <= account.utilization.stale_after_seconds as i64
        {
            if let Some(window) = snapshot.windows.first() {
                samples.push(PeerQuotaSample {
                    window: window.id.clone(),
                    used_fraction: window.used_fraction,
                    resets_at: window.resets_at,
                    observed_at: snapshot.observed_at,
                });
            }
        }
        let moment = PeerMoment::now();
        for peer in &federation.peers {
            let Some(record) = self.records.get(&peer.host_id) else {
                continue;
            };
            let Some(peer_account) = record.accounts.get(name) else {
                continue;
            };
            if !federation::classify_account(local_account, peer_account).shares_account_total() {
                if federation::classify_account(local_account, peer_account).is_error() {
                    println!(
                        "{}",
                        federation::fingerprint_mismatch_event(
                            local_account,
                            peer_account,
                            &peer.host_id,
                            now,
                        )
                    );
                }
                continue;
            }
            let view = self
                .table
                .peer_account_snapshot(&peer.host_id, name, &moment)
                .expect("configured peer has a snapshot");
            hosts.push(FederationHost {
                host_id: peer.host_id.clone(),
                workers: view.workers,
                ceiling: record
                    .host_ceiling
                    .as_ref()
                    .map_or(account.fleet.max_workers, |ceiling| ceiling.workers)
                    .min(
                        account
                            .fleet
                            .hosts
                            .as_ref()
                            .and_then(|hosts| hosts.get(&peer.host_id))
                            .and_then(|host| host.max_workers)
                            .unwrap_or(account.fleet.max_workers),
                    ),
                ready_demand: view.ready_demand,
            });
            if let Some(sample) = view.quota_sample.filter(|sample| {
                now.signed_duration_since(sample.observed_at).num_seconds()
                    <= account.utilization.stale_after_seconds as i64
            }) {
                samples.push(sample);
            }
        }
        let stale_peer = self.table.any_peer_stale(&moment);
        for event in self.table.drain_events() {
            println!("{event}");
        }
        let decision =
            federation::shared_account_total(name, account, prior, &hosts, &samples, now)?;
        Ok((decision, stale_peer))
    }
}

fn ownership_for_cycle(config: &Config) -> OwnershipCycle {
    if !federated(config) {
        return OwnershipCycle::default();
    }
    match ownership::refresh_ownership(config, Utc::now()) {
        Ok(cycle) => {
            for event in &cycle.events {
                println!("{event}");
            }
            cycle
        }
        Err(error) => {
            eprintln!(
                "{}",
                json!({"event":"ownership_error","time":Utc::now(),"error":format!("{error:#}")})
            );
            let federation = config.federation.as_ref().expect("federated config");
            OwnershipCycle {
                fresh: false,
                excluded: ownership::read_workspace_exclusions(
                    &federation.workspace_exclusions_path(config),
                ),
                events: Vec::new(),
                records: Vec::new(),
            }
        }
    }
}

#[allow(clippy::too_many_arguments)] // Re-pull gate needs the account target and expiry classification.
fn gate_federated_launch(
    config: &Config,
    account: &str,
    current: u32,
    desired: u32,
    controller_total: u32,
    actuator: &ActuatorConfig,
    expired_hosts: &BTreeSet<String>,
    now: DateTime<Utc>,
) -> Result<u32> {
    if desired <= current {
        return Ok(desired);
    }
    let federation = config.federation.as_ref().context("federation missing")?;
    let initial_excluded =
        ownership::read_workspace_exclusions(&federation.workspace_exclusions_path(config));
    let seed_capacity = fleet::launch_capacity(actuator, &initial_excluded)?;
    let desired = desired.min(current.saturating_add(seed_capacity));
    if desired <= current {
        return Ok(current);
    }
    let step_limit = ownership::local_step_limit(config, account);
    let proposed = (desired - current).min(step_limit);
    let prefix = subscription_governor::federation::local_worker_prefixes(config)
        .remove(account)
        .unwrap_or_else(|| account.to_owned());
    let path = federation.pending_launches_path(config);
    let pending = ownership::read_pending_launches(&path, &prefix);
    let identity = federation
        .account_identities
        .get(account)
        .map(String::as_str)
        .unwrap_or(account);
    let fingerprint = subscription_governor::federation::account_fingerprint(identity);
    let gated = ownership::gate_launch(
        desired - current,
        step_limit,
        current,
        pending,
        &fingerprint,
        &prefix,
        &path,
        controller_total,
        ownership::step_up_bound(config, account),
        now,
        || {
            let cycle = ownership::refresh_ownership(config, Utc::now())?;
            let received_at = Utc::now();
            if cycle.records.iter().any(|record| {
                (record.observed_at - received_at).num_seconds()
                    > federation::PEER_CLOCK_SKEW_TOLERANCE_SECONDS
            }) {
                anyhow::bail!("a peer re-pull record exceeded clock skew tolerance");
            }
            if federation.peers.iter().any(|peer| {
                !expired_hosts.contains(&peer.host_id)
                    && !cycle
                        .records
                        .iter()
                        .any(|record| record.host_id == peer.host_id)
            }) {
                anyhow::bail!("a non-expired peer did not answer the launch re-pull");
            }
            if fleet::launch_capacity(actuator, &cycle.excluded)? < proposed {
                anyhow::bail!("workspace ownership changed before launch");
            }
            for event in cycle.events {
                println!("{event}");
            }
            Ok(cycle.records)
        },
    )?;
    for event in gated.events {
        println!("{event}");
    }
    Ok(current.saturating_add(gated.permitted))
}

fn run_cycle(
    config: &Config,
    state: &mut State,
    observe_only: bool,
    shutdown: &AtomicBool,
    mut federation_runtime: Option<&mut FederationRuntime>,
) -> CycleOutcome {
    let mut outcome = CycleOutcome::default();
    let ownership = ownership_for_cycle(config);
    if let (Some(runtime), Some(federation)) = (
        federation_runtime.as_deref_mut(),
        config.federation.as_ref(),
    ) {
        runtime.ingest_cycle(federation, &ownership);
    }
    let local_record =
        federated(config).then(|| federation::build_local_record(config, Utc::now()));
    for (name, account_config) in &config.accounts {
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
        let now = Utc::now();
        let mut metrics = AccountMetrics::new(name.clone(), now);
        let mut host_current: Option<BTreeMap<String, u32>> = None;
        let mut host_placements: Option<Vec<HostPlacement>> = None;
        let mut host_records: Option<Vec<HostDecisionRecord>> = None;
        let mut observed_after_actuation = None;
        let mut host_actuation: Option<BTreeMap<String, fleet::ActuationOutcome>> = None;
        let result: Result<(), AccountFailure> = (|| {
            let snapshot =
                source::collect(&account_config.source).map_err(AccountFailure::Observation)?;
            metrics.source_success = true;
            let workers = if account_config
                .fleet
                .hosts
                .as_ref()
                .is_some_and(|hosts| !hosts.is_empty())
            {
                let current = fleet::current_host_workers(account_config)
                    .map_err(AccountFailure::Observation)?;
                let total = fleet::total_host_workers(&account_config.fleet, &current)
                    .map_err(AccountFailure::Observation)?;
                host_current = Some(current);
                total
            } else {
                fleet::current_workers(&account_config.fleet)
                    .map_err(AccountFailure::Observation)?
            };
            metrics.current_workers = Some(workers);
            let (pending, pending_observed_pool) = if federated(config) {
                let federation = config.federation.as_ref().expect("federated config");
                let pool = subscription_governor::federation::local_worker_prefixes(config)
                    .remove(name)
                    .unwrap_or_else(|| name.clone());
                let local_workers = host_current
                    .as_ref()
                    .and_then(|hosts| hosts.get(&federation.host_id).copied())
                    .unwrap_or(workers);
                let path = federation.pending_launches_path(config);
                let observed_pool = ownership::pending_observed(&path, &pool, local_workers)
                    .then_some(pool.clone());
                (
                    ownership::read_pending_launches(&path, &pool),
                    observed_pool,
                )
            } else {
                (0, None)
            };
            let prior = state.accounts.get(name).cloned().unwrap_or_default();
            // Plan §23.4: unowned (roster) workers spend the same quota, so the
            // controller sizes the whole pool. Its fleet range is shifted by the
            // unowned count so `max_workers`/`min_workers` bound the elastic
            // tier only, and the result is converted back to elastic terms.
            let unowned = if host_current.is_some() {
                0
            } else {
                fleet::unowned_workers(&account_config.fleet)
                    .map_err(AccountFailure::Observation)?
            };
            // Commands and worker observations may take seconds. Evaluate
            // freshness against the time after observation, so a collector's
            // genuine execution-time timestamp is not treated as future data.
            let now = Utc::now();
            metrics.sample_age_seconds = Some(
                now.signed_duration_since(snapshot.observed_at)
                    .num_seconds()
                    .max(0) as u64,
            );
            let mut decision = evaluate_pool(
                name,
                account_config,
                &snapshot,
                &prior,
                workers,
                unowned,
                now,
            )
            .map_err(AccountFailure::Observation)?;
            let mut shared_total = None;
            let mut local_share = None;
            let mut stale_peer = false;
            let mut expired_hosts = BTreeSet::new();
            let mut peer_capacity_unknown = false;
            if let Some(runtime) = federation_runtime.as_deref_mut() {
                let federation = config.federation.as_ref().expect("federated config");
                let local_record = local_record
                    .as_ref()
                    .expect("federated cycle has local record")
                    .as_ref()
                    .map_err(|error| AccountFailure::Observation(anyhow!("{error:#}")))?;
                let (shared, stale) = runtime
                    .shared_decision(
                        federation,
                        local_record,
                        name,
                        account_config,
                        &snapshot,
                        &prior,
                        host_current
                            .as_ref()
                            .and_then(|hosts| hosts.get(&federation.host_id).copied())
                            .unwrap_or(workers),
                        now,
                    )
                    .map_err(AccountFailure::Observation)?;
                shared_total = Some(shared.total);
                local_share = Some(shared.shares.get(&federation.host_id).copied().unwrap_or(0));
                stale_peer = stale;
                expired_hosts = runtime.expired_hosts(federation);
                peer_capacity_unknown = federation.peers.iter().any(|peer| {
                    !expired_hosts.contains(&peer.host_id)
                        && runtime.records.get(&peer.host_id).is_some_and(|record| {
                            record.host_ceiling.is_none()
                                && account_config
                                    .fleet
                                    .hosts
                                    .as_ref()
                                    .and_then(|hosts| hosts.get(&peer.host_id))
                                    .and_then(|host| host.max_workers)
                                    .is_none()
                        })
                });
            }
            if account_config.utilization.zai_saturation.is_some() {
                let next = subscription_governor::saturation::apply_zai_saturation(
                    &mut decision,
                    account_config,
                    &snapshot,
                    &prior,
                    now,
                );
                state
                    .accounts
                    .entry(name.clone())
                    .or_default()
                    .zai_saturation = Some(next);
            }
            if let Some(policy) = &account_config.utilization.backpressure {
                let next_backpressure = apply_backpressure(
                    &mut decision,
                    policy,
                    &prior.backpressure,
                    &snapshot,
                    account_config.fleet.min_workers,
                    now,
                );
                state.accounts.entry(name.clone()).or_default().backpressure = next_backpressure;
            }
            // The current §28.6 pure helper carries one quota window and no
            // banked-credit or pressure inputs. Keep live workers untouched
            // for policies it cannot faithfully evaluate yet.
            let federation_safety_hold = federated(config)
                && (account_config.banked_resets.enabled
                    || account_config.utilization.zai_saturation.is_some()
                    || account_config.utilization.backpressure.is_some()
                    || snapshot.windows.len() != 1
                    || unowned > 0
                    || peer_capacity_unknown);
            if let Some(share) = local_share {
                // Local pressure brakes may further reduce this host's share.
                // Otherwise the shared §28.6 split is the actuation target.
                let local_brake = decision
                    .backpressure
                    .as_ref()
                    .is_some_and(|b| b.brake_changed)
                    || decision.saturation.is_some();
                decision.desired_workers = if local_brake {
                    share.min(decision.desired_workers)
                } else {
                    share
                };
                if stale_peer {
                    decision.desired_workers = decision.desired_workers.min(workers);
                }
                if federation_safety_hold {
                    decision.desired_workers = workers;
                }
            }
            if federated(config)
                && !observe_only
                && host_current.is_none()
                && decision.desired_workers > workers
            {
                decision.desired_workers = if !stale_peer && pending == 0 {
                    gate_federated_launch(
                        config,
                        name,
                        workers,
                        decision.desired_workers,
                        shared_total.unwrap_or(decision.desired_workers),
                        &account_config.fleet.actuator,
                        &expired_hosts,
                        now,
                    )
                    .map_err(AccountFailure::Actuation)?
                } else {
                    workers
                };
            }
            // The lane-starvation verdict is a source observation, so it is
            // surfaced into the readiness report verbatim (subgov-6db97205).
            // The scaling decision deliberately never reads it.
            let readiness = AccountReadiness {
                lane_starved: snapshot.lane_starved,
                demand_summary: snapshot.demand_summary.clone(),
                ..readiness_for_decision(&decision)
            };
            metrics.apply_decision(&decision, readiness.reason.clone(), now);
            if let Some(banked) = &decision.banked_resets {
                for advisory in &banked.advisories {
                    let advisory_event = banked_reset_advisory_event(name, now, advisory);
                    println!(
                        "{}",
                        serde_json::to_string(&advisory_event)
                            .map_err(|error| AccountFailure::Observation(error.into()))?
                    );
                }
                if !banked.advisories.is_empty() {
                    std::io::stdout()
                        .flush()
                        .map_err(|error| AccountFailure::Observation(error.into()))?;
                }
            }

            if let Some(current) = &host_current {
                let resources = collect_host_resources(name, account_config);
                let mut placements = placement::place(
                    name,
                    decision.desired_workers,
                    account_config,
                    current,
                    &resources,
                    now,
                )
                .map_err(AccountFailure::Observation)?;
                if let Some(share) = local_share {
                    let local_host = &config
                        .federation
                        .as_ref()
                        .expect("federated config")
                        .host_id;
                    for placement in &mut placements {
                        placement.target = if &placement.host_id == local_host {
                            // The local §22.7 placement already applies the
                            // measured resource reserve. Federation may
                            // further cap it, never bypass it.
                            let target = share.min(decision.desired_workers).min(placement.target);
                            if federation_safety_hold {
                                placement.current
                            } else if stale_peer {
                                target.min(placement.current)
                            } else {
                                target
                            }
                        } else {
                            placement.current
                        };
                    }
                }
                if federated(config) && !observe_only {
                    let local_host = &config
                        .federation
                        .as_ref()
                        .expect("federated config")
                        .host_id;
                    if let Some(local) = placements.iter_mut().find(|p| &p.host_id == local_host) {
                        if local.target > local.current {
                            local.target = if !stale_peer && pending == 0 {
                                gate_federated_launch(
                                    config,
                                    name,
                                    local.current,
                                    local.target,
                                    shared_total.unwrap_or(decision.desired_workers),
                                    &account_config.fleet.hosts.as_ref().expect("host fleet")
                                        [local_host]
                                        .actuator,
                                    &expired_hosts,
                                    now,
                                )
                                .map_err(AccountFailure::Actuation)?
                            } else {
                                local.current
                            };
                        }
                    }
                }
                let records = host_decision_records(&placements, &resources);
                metrics.apply_host_placements(&records);
                host_records = Some(records);
                host_placements = Some(placements);
            }

            metrics.actuation_attempted = !observe_only && !federation_safety_hold;
            let actuated = if observe_only || federation_safety_hold {
                false
            } else if let Some(placements) = &host_placements {
                let outcomes = if federated(config) {
                    let federation = config.federation.as_ref().expect("federated config");
                    let excluded = ownership::read_workspace_exclusions(
                        &federation.workspace_exclusions_path(config),
                    );
                    fleet::actuate_host_targets_local(
                        account_config,
                        placements,
                        &federation.host_id,
                        &excluded,
                    )
                } else {
                    fleet::actuate_host_targets(account_config, placements)
                }
                .map_err(AccountFailure::Actuation)?;
                metrics.actuation_succeeded = Some(true);
                let any_actuated = outcomes.values().any(|outcome| outcome.actuated);
                if outcomes
                    .values()
                    .any(|outcome| outcome.observed_workers.is_some())
                {
                    observed_after_actuation = Some(
                        placements
                            .iter()
                            .try_fold(0u32, |total, placement| {
                                let outcome = &outcomes[&placement.host_id];
                                let actual =
                                    outcome.observed_workers.unwrap_or(if outcome.actuated {
                                        placement.target
                                    } else {
                                        placement.current
                                    });
                                total
                                    .checked_add(actual)
                                    .context("post-actuation worker total exceeds u32")
                            })
                            .map_err(AccountFailure::Observation)?,
                    );
                }
                host_actuation = Some(outcomes);
                any_actuated
            } else {
                let excluded = config
                    .federation
                    .as_ref()
                    .filter(|f| !f.peers.is_empty())
                    .map(|f| {
                        ownership::read_workspace_exclusions(&f.workspace_exclusions_path(config))
                    })
                    .unwrap_or_else(|| ownership.excluded.clone());
                let actuation = fleet::actuate_with_exclusions(
                    &account_config.fleet,
                    workers,
                    decision.desired_workers,
                    &excluded,
                )
                .map_err(AccountFailure::Actuation)?;
                metrics.actuation_succeeded = Some(true);
                observed_after_actuation = actuation.observed_workers;
                actuation.actuated
            };
            let mut event = json!({
                "event": "decision",
                "observe_only": observe_only,
                "actuated": actuated,
                "decision": decision,
            });
            if let Some(total) = shared_total {
                event["federation"] = json!({
                    "shared_total": total,
                    "local_share": local_share,
                    "stale_peer": stale_peer,
                    "expired_hosts": expired_hosts,
                });
            }
            if federation_safety_hold {
                event["federation_safety_hold"] = json!(true);
            }
            if let Some(actual) = observed_after_actuation {
                event["actual_workers"] = json!(actual);
            }
            if let Some(hosts) = &host_records {
                event["hosts"] = serde_json::to_value(hosts)
                    .map_err(|error| AccountFailure::Observation(error.into()))?;
            }
            println!(
                "{}",
                serde_json::to_string(&event)
                    .map_err(|error| AccountFailure::Observation(error.into()))?
            );
            let account_state = state.accounts.entry(name.clone()).or_default();
            if decision.stale {
                account_state.last_target = Some(decision.desired_workers + unowned);
            } else {
                // Burn is attributed to the whole pool (§23.4), so samples and
                // the recorded target carry the unowned floor as well.
                let sample_workers = observed_after_actuation.unwrap_or(if actuated {
                    decision.desired_workers
                } else {
                    workers
                }) + unowned;
                account_state.record(
                    &snapshot,
                    sample_workers,
                    decision.desired_workers + unowned,
                );
                if let Some(banked) = &decision.banked_resets {
                    let reset_generation = decision
                        .windows
                        .iter()
                        .find(|window| window.id == banked.governing_window)
                        .map(|window| window.resets_at)
                        .unwrap_or(snapshot.observed_at);
                    account_state.record_credit_alerts(
                        reset_generation,
                        banked.credit_deadlines.iter().map(|deadline| {
                            (
                                deadline.credit_id.clone(),
                                deadline.severity.map_or(0, |severity| severity.rank()),
                            )
                        }),
                    );
                } else {
                    account_state.credit_alerts.clear();
                }
                if let (Some(current), Some(placements)) = (&host_current, &host_placements) {
                    for placement in placements {
                        let actual = host_actuation
                            .as_ref()
                            .and_then(|outcomes| outcomes.get(&placement.host_id));
                        let sample_workers = actual
                            .and_then(|outcome| outcome.observed_workers)
                            .unwrap_or_else(|| {
                                if actual.is_some_and(|outcome| outcome.actuated) {
                                    placement.target
                                } else {
                                    current[&placement.host_id]
                                }
                            });
                        state.record_host(name, &placement.host_id, &snapshot, sample_workers);
                    }
                }
            }
            if let Some(placements) = &host_placements {
                for placement in placements {
                    state.record_host_placement(name, &placement.host_id, now, placement.target);
                }
            }
            if let Some(pool) = pending_observed_pool {
                outcome.observed_pending.insert(pool);
            }
            outcome.statuses.insert(name.clone(), readiness);
            Ok(())
        })();
        if let Err(failure) = result {
            match failure.category() {
                "actuation" => {
                    outcome.actuation_failures += 1;
                    metrics.actuation_succeeded = Some(false);
                }
                _ => outcome.observation_failures += 1,
            }
            outcome
                .statuses
                .insert(name.clone(), readiness_for_failure(&failure));
            eprintln!(
                "{}",
                json!({
                    "event": "account_error",
                    "account": name,
                    "category": failure.category(),
                    "time": Utc::now(),
                    "error": format!("{:#}", failure.error()),
                })
            );
        }
        println!(
            "{}",
            serde_json::to_string(&metrics).expect("AccountMetrics always serializes")
        );
    }
    outcome
}

#[cfg(test)]
mod scheduling_tests {
    use super::*;

    #[test]
    fn schedule_does_not_drift_when_a_cycle_is_fast() {
        let interval = Duration::from_secs(10);
        let anchor = Instant::now();
        let now = anchor + Duration::from_millis(50);
        let (next_anchor, sleep_for) = advance_schedule(anchor, interval, now);
        assert_eq!(next_anchor, anchor + interval);
        assert_eq!(sleep_for, interval - Duration::from_millis(50));
    }

    #[test]
    fn schedule_resyncs_after_a_slow_cycle_without_bursting() {
        let interval = Duration::from_secs(10);
        let anchor = Instant::now();
        let now = anchor + Duration::from_secs(25);
        let (next_anchor, sleep_for) = advance_schedule(anchor, interval, now);
        assert_eq!(next_anchor, now);
        assert_eq!(sleep_for, Duration::ZERO);
    }

    #[test]
    fn jitter_never_exceeds_ten_percent_of_interval_or_the_cap() {
        let interval = Duration::from_secs(300);
        for _ in 0..1000 {
            let jitter = bounded_jitter(interval);
            assert!(jitter <= Duration::from_secs(30));
        }
    }

    #[test]
    fn jitter_is_bounded_for_a_short_interval() {
        let interval = Duration::from_secs(1);
        for _ in 0..1000 {
            let jitter = bounded_jitter(interval);
            assert!(jitter <= Duration::from_millis(100));
        }
    }

    #[test]
    fn jitter_is_zero_for_a_zero_interval() {
        assert_eq!(bounded_jitter(Duration::ZERO), Duration::ZERO);
    }

    #[test]
    fn schedule_drift_is_never_late_for_the_first_cycle() {
        let interval = Duration::from_secs(10);
        let started_at = Instant::now();
        assert_eq!(schedule_drift(None, started_at, interval), (false, 0));
    }

    #[test]
    fn schedule_drift_is_never_late_for_a_zero_interval() {
        let scheduled_at = Instant::now();
        let started_at = scheduled_at + Duration::from_secs(999);
        assert_eq!(
            schedule_drift(Some(scheduled_at), started_at, Duration::ZERO),
            (false, 0)
        );
    }

    #[test]
    fn schedule_drift_is_not_late_within_the_jitter_window() {
        let interval = Duration::from_secs(10);
        let scheduled_at = Instant::now();
        // max_bounded_jitter(10s) == 1s; landing exactly at that ceiling is
        // still an ordinary jittered wake, not lateness.
        let started_at = scheduled_at + max_bounded_jitter(interval);
        assert_eq!(
            schedule_drift(Some(scheduled_at), started_at, interval),
            (false, 0)
        );
    }

    #[test]
    fn schedule_drift_flags_late_beyond_the_jitter_window_without_skipping_a_whole_interval() {
        let interval = Duration::from_secs(10);
        let scheduled_at = Instant::now();
        let started_at = scheduled_at + max_bounded_jitter(interval) + Duration::from_millis(1);
        let (late, skipped_cycles) = schedule_drift(Some(scheduled_at), started_at, interval);
        assert!(late);
        assert_eq!(skipped_cycles, 0);
    }

    #[test]
    fn schedule_drift_counts_whole_skipped_intervals() {
        let interval = Duration::from_secs(10);
        let scheduled_at = Instant::now();
        let started_at = scheduled_at + Duration::from_secs(25);
        let (late, skipped_cycles) = schedule_drift(Some(scheduled_at), started_at, interval);
        assert!(late);
        assert_eq!(skipped_cycles, 2);
    }
}

#[cfg(test)]
mod shutdown_tests {
    use super::*;
    use std::collections::BTreeMap;
    use subscription_governor::config::{
        AccountConfig, ActuatorConfig, BankedResetConfig, FleetConfig, ObserverReconciliation,
        SourceConfig, StaleBehavior, Strategy, UtilizationConfig, WorkerObserverConfig,
    };

    fn account_config(path: PathBuf) -> AccountConfig {
        AccountConfig {
            source: SourceConfig::NormalizedFile { path },
            fleet: FleetConfig {
                min_workers: 0,
                max_workers: 4,
                bootstrap_workers: 1,
                max_scale_up_per_cycle: 1,
                max_scale_down_per_cycle: 1,
                observer: Some(WorkerObserverConfig::Static { workers: 1 }),
                actuator: ActuatorConfig::None,
                observer_reconciliation: ObserverReconciliation::default(),
                hosts: None,
                takeover: Vec::new(),
                takeover_helper: None,
            },
            utilization: UtilizationConfig {
                target_utilization: Some(0.9),
                reserve_fraction: None,
                strategy: Strategy::CeilingOnly,
                stale_after_seconds: 900,
                stale_behavior: StaleBehavior::Hold,
                minimum_sample_seconds: 60,
                backpressure: None,
                zai_saturation: None,
                windows: BTreeMap::new(),
            },
            banked_resets: BankedResetConfig::default(),
        }
    }

    // Every account source points at a file that does not exist, so an
    // account that is actually attempted always fails collection. This lets
    // the tests below distinguish "abandoned" (never attempted, no failure)
    // from "attempted" (failure recorded) without needing a working fixture.
    fn config_with_unreachable_sources() -> Config {
        let mut accounts = BTreeMap::new();
        accounts.insert(
            "a".to_string(),
            account_config(PathBuf::from("/nonexistent/subgov-test-a.json")),
        );
        accounts.insert(
            "b".to_string(),
            account_config(PathBuf::from("/nonexistent/subgov-test-b.json")),
        );
        Config {
            version: 1,
            poll_interval_seconds: 300,
            state_path: None,
            accounts,
            federation: None,
        }
    }

    #[test]
    fn runtime_shared_decision_counts_matching_peers_and_caps_the_local_host() {
        let now = Utc::now();
        let mut config = config_with_unreachable_sources();
        config.accounts.remove("b");
        let account = config.accounts.get_mut("a").unwrap();
        account.fleet.max_workers = 6;
        account.fleet.hosts = Some(BTreeMap::from([(
            "local".to_owned(),
            serde_json::from_value(json!({
                "max_workers": 2,
                "observer": {"type": "static", "workers": 1}
            }))
            .unwrap(),
        )]));
        let federation: FederationConfig = serde_json::from_value(json!({
            "host_id": "local",
            "peers": [{"host_id": "remote"}]
        }))
        .unwrap();
        let make_record = |host: &str, workers: u32, fingerprint: String, demand: u32| {
            serde_json::from_value::<PeerRecord>(json!({
                "schema_version": 1,
                "instance_id": "0123456789abcdef0123456789abcdef",
                "host_id": host,
                "record_seq": 1,
                "observed_at": now,
                "accounts": {"a": {
                    "account_id": "a",
                    "account_fingerprint": fingerprint,
                    "pools": {"a": {
                        "governed_workers": workers,
                        "pending_launches": 0,
                        "desired": workers,
                        "ready_demand": {"ready_beads": demand}
                    }}
                }}
            }))
            .unwrap()
        };
        let fingerprint = federation::account_fingerprint("a");
        let local = make_record("local", 1, fingerprint.clone(), 6);
        let peer = make_record("remote", 2, fingerprint.clone(), 6);
        let snapshot: QuotaSnapshot = serde_json::from_value(json!({
            "observed_at": now,
            "fresh": true,
            "windows": [{
                "id": "five_hour",
                "used_fraction": 0.1,
                "resets_at": now + chrono::Duration::hours(4)
            }]
        }))
        .unwrap();
        let mut runtime = FederationRuntime::new(&federation);
        runtime.ingest_cycle(
            &federation,
            &OwnershipCycle {
                fresh: true,
                excluded: BTreeSet::new(),
                events: Vec::new(),
                records: vec![peer],
            },
        );
        let (decision, stale) = runtime
            .shared_decision(
                &federation,
                &local,
                "a",
                account,
                &snapshot,
                &Default::default(),
                1,
                now,
            )
            .unwrap();
        assert!(!stale);
        assert_eq!(decision.denominator, 3);
        assert!(decision.shares["local"] <= 2);
        assert!(decision.shares.values().sum::<u32>() <= decision.total);

        let mismatched = make_record(
            "remote",
            2,
            federation::account_fingerprint("other-account"),
            6,
        );
        runtime.ingest_cycle(
            &federation,
            &OwnershipCycle {
                fresh: true,
                excluded: BTreeSet::new(),
                events: Vec::new(),
                records: vec![mismatched],
            },
        );
        let (decision, _) = runtime
            .shared_decision(
                &federation,
                &local,
                "a",
                account,
                &snapshot,
                &Default::default(),
                1,
                now,
            )
            .unwrap();
        assert_eq!(decision.denominator, 1);

        let peer = make_record("remote", 2, fingerprint, 6);
        let mut stale_runtime = FederationRuntime::new(&federation);
        stale_runtime
            .table
            .ingest(
                &federation.peers[0],
                Ok(peer.clone()),
                &PeerMoment {
                    monotonic: Instant::now() - Duration::from_secs(130),
                    wall: now,
                },
            )
            .unwrap();
        stale_runtime.records.insert("remote".to_owned(), peer);
        let (decision, stale) = stale_runtime
            .shared_decision(
                &federation,
                &local,
                "a",
                account,
                &snapshot,
                &Default::default(),
                1,
                now,
            )
            .unwrap();
        assert!(stale);
        assert_eq!(decision.denominator, 3, "stale peer workers stay counted");

        let peer = make_record("remote", 2, federation::account_fingerprint("a"), 6);
        let mut expired_runtime = FederationRuntime::new(&federation);
        expired_runtime
            .table
            .ingest(
                &federation.peers[0],
                Ok(peer.clone()),
                &PeerMoment {
                    monotonic: Instant::now() - Duration::from_secs(1_900),
                    wall: now,
                },
            )
            .unwrap();
        expired_runtime.records.insert("remote".to_owned(), peer);
        let (decision, stale) = expired_runtime
            .shared_decision(
                &federation,
                &local,
                "a",
                account,
                &snapshot,
                &Default::default(),
                1,
                now,
            )
            .unwrap();
        assert!(!stale);
        assert_eq!(decision.denominator, 1, "expired peer workers leave total");
        assert_eq!(
            expired_runtime.expired_hosts(&federation),
            BTreeSet::from(["remote".to_owned()])
        );
    }

    #[test]
    fn run_cycle_holds_banked_federated_pool_without_calling_its_actuator() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let source_path = dir.path().join("quota.json");
        fs::write(
            &source_path,
            serde_json::to_vec(&json!({
                "observed_at": now,
                "fresh": true,
                "windows": [{
                    "id": "five_hour",
                    "used_fraction": 0.1,
                    "resets_at": now + chrono::Duration::hours(4)
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        let peer_path = dir.path().join("peer.json");
        fs::write(
            &peer_path,
            serde_json::to_vec(&json!({
                "schema_version": 1,
                "instance_id": "0123456789abcdef0123456789abcdef",
                "host_id": "remote",
                "record_seq": 1,
                "observed_at": now,
                "accounts": {"a": {
                    "account_id": "a",
                    "account_fingerprint": federation::account_fingerprint("a"),
                    "pools": {"remote": {
                        "governed_workers": 2,
                        "pending_launches": 0,
                        "desired": 2,
                        "ready_demand": {"ready_beads": 2}
                    }}
                }}
            }))
            .unwrap(),
        )
        .unwrap();
        let marker_path = dir.path().join("actuated");
        let mut config = config_with_unreachable_sources();
        config.accounts.remove("b");
        config.state_path = Some(dir.path().join("state.json"));
        let account = config.accounts.get_mut("a").unwrap();
        account.source = SourceConfig::NormalizedFile { path: source_path };
        account.fleet.actuator = ActuatorConfig::Command {
            argv: vec!["touch".to_owned(), marker_path.display().to_string()],
            reconcile_unchanged: true,
        };
        account.banked_resets.enabled = true;
        config.federation = Some(
            serde_json::from_value(json!({
                "host_id": "local",
                "peers": [{
                    "host_id": "remote",
                    "argv": ["cat", peer_path.display().to_string()]
                }]
            }))
            .unwrap(),
        );
        let mut runtime = FederationRuntime::new(config.federation.as_ref().unwrap());
        let mut state = State::default();
        let outcome = run_cycle(
            &config,
            &mut state,
            false,
            &AtomicBool::new(false),
            Some(&mut runtime),
        );
        assert_eq!(outcome.observation_failures, 0);
        assert_eq!(outcome.actuation_failures, 0);
        assert!(
            !marker_path.exists(),
            "unsupported policy must skip actuation"
        );
        assert_eq!(state.accounts["a"].last_target, Some(1));
    }

    #[test]
    fn run_cycle_abandons_every_account_when_shutdown_is_already_requested() {
        let config = config_with_unreachable_sources();
        let mut state = State::default();
        let shutdown = AtomicBool::new(true);
        let outcome = run_cycle(&config, &mut state, true, &shutdown, None);
        assert_eq!(
            outcome.observation_failures, 0,
            "no account should have been attempted"
        );
        assert_eq!(outcome.actuation_failures, 0);
    }

    #[test]
    fn run_cycle_attempts_every_account_when_not_shutting_down() {
        let config = config_with_unreachable_sources();
        let mut state = State::default();
        let shutdown = AtomicBool::new(false);
        let outcome = run_cycle(&config, &mut state, true, &shutdown, None);
        assert_eq!(outcome.observation_failures, 2);
        assert_eq!(outcome.actuation_failures, 0);
    }

    #[test]
    fn interruptible_sleep_returns_promptly_when_already_shutting_down() {
        let shutdown = AtomicBool::new(true);
        let start = Instant::now();
        interruptible_sleep(Duration::from_secs(5), &shutdown);
        assert!(start.elapsed() < Duration::from_millis(50));
    }

    #[test]
    fn interruptible_sleep_stops_within_one_step_of_a_late_signal() {
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&shutdown);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            flag.store(true, Ordering::SeqCst);
        });
        let start = Instant::now();
        interruptible_sleep(Duration::from_secs(5), &shutdown);
        assert!(start.elapsed() < Duration::from_millis(400));
    }
}

#[cfg(test)]
mod exit_code_tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::fs;
    use subscription_governor::config::{
        AccountConfig, ActuatorConfig, BankedResetConfig, FleetConfig, ObserverReconciliation,
        SourceConfig, StaleBehavior, Strategy, UtilizationConfig, WorkerObserverConfig,
    };

    #[test]
    fn exit_codes_match_the_plan_md_section_12_table() {
        assert_eq!(GovernorError::CliOrConfig(anyhow!("x")).exit_code(), 2);
        assert_eq!(GovernorError::State(anyhow!("x")).exit_code(), 3);
        assert_eq!(GovernorError::Source(anyhow!("x")).exit_code(), 4);
        assert_eq!(GovernorError::Actuation(anyhow!("x")).exit_code(), 5);
    }

    // A valid snapshot with used_fraction below the ceiling-only target, an
    // observer reporting 0 current workers, and an actuator pointed at a
    // binary that does not exist: the controller decides to scale up from 0
    // (a real, non-`none` actuator is invoked), and that invocation fails,
    // isolating an actuation failure from an observation failure.
    fn account_config_with_failing_actuator(path: PathBuf) -> AccountConfig {
        AccountConfig {
            source: SourceConfig::NormalizedFile { path },
            fleet: FleetConfig {
                min_workers: 0,
                max_workers: 3,
                bootstrap_workers: 1,
                max_scale_up_per_cycle: 10,
                max_scale_down_per_cycle: 10,
                observer: Some(WorkerObserverConfig::Static { workers: 0 }),
                actuator: ActuatorConfig::Command {
                    reconcile_unchanged: false,
                    argv: vec!["/nonexistent/subgov-test-actuator".to_string()],
                },
                observer_reconciliation: ObserverReconciliation::default(),
                hosts: None,
                takeover: Vec::new(),
                takeover_helper: None,
            },
            utilization: UtilizationConfig {
                target_utilization: Some(0.9),
                reserve_fraction: None,
                strategy: Strategy::CeilingOnly,
                stale_after_seconds: 900,
                stale_behavior: StaleBehavior::Hold,
                minimum_sample_seconds: 60,
                backpressure: None,
                zai_saturation: None,
                windows: BTreeMap::new(),
            },
            banked_resets: BankedResetConfig::default(),
        }
    }

    #[test]
    fn run_cycle_counts_an_actuation_failure_separately_from_an_observation_failure() {
        let dir = tempfile::tempdir().unwrap();
        let snapshot_path = dir.path().join("snapshot.json");
        let snapshot = json!({
            "observed_at": Utc::now(),
            "fresh": true,
            "windows": [
                {"id": "five_hour", "used_fraction": 0.1, "resets_at": Utc::now() + chrono::Duration::hours(2)},
            ],
        });
        fs::write(&snapshot_path, snapshot.to_string()).unwrap();

        let mut accounts = BTreeMap::new();
        accounts.insert(
            "a".to_string(),
            account_config_with_failing_actuator(snapshot_path),
        );
        let config = Config {
            version: 1,
            poll_interval_seconds: 300,
            state_path: None,
            accounts,
            federation: None,
        };
        let mut state = State::default();
        let shutdown = AtomicBool::new(false);
        let outcome = run_cycle(&config, &mut state, false, &shutdown, None);
        assert_eq!(outcome.actuation_failures, 1);
        assert_eq!(outcome.observation_failures, 0);
    }

    // plan.md §11.2: "retain the prior state on actuation failure so the
    // next cycle reconciles." A failed actuation must not let this cycle's
    // (unactuated) observation overwrite the account's recorded state,
    // since the next cycle needs the old state to know what actually
    // happened last time, not what this cycle merely intended.
    #[test]
    fn run_cycle_retains_prior_account_state_on_actuation_failure() {
        let dir = tempfile::tempdir().unwrap();
        let snapshot_path = dir.path().join("snapshot.json");
        let snapshot = json!({
            "observed_at": Utc::now(),
            "fresh": true,
            "windows": [
                {"id": "five_hour", "used_fraction": 0.1, "resets_at": Utc::now() + chrono::Duration::hours(2)},
            ],
        });
        fs::write(&snapshot_path, snapshot.to_string()).unwrap();

        let mut accounts = BTreeMap::new();
        accounts.insert(
            "a".to_string(),
            account_config_with_failing_actuator(snapshot_path),
        );
        let config = Config {
            version: 1,
            poll_interval_seconds: 300,
            state_path: None,
            accounts,
            federation: None,
        };
        let mut state = State::default();
        let prior = subscription_governor::state::AccountState::default();
        state.accounts.insert("a".to_string(), prior.clone());
        let shutdown = AtomicBool::new(false);
        let outcome = run_cycle(&config, &mut state, false, &shutdown, None);
        assert_eq!(outcome.actuation_failures, 1);
        assert_eq!(state.accounts.get("a"), Some(&prior));
    }

    // The test above uses AccountState::default() as the "prior" it expects
    // back, which can't distinguish "genuinely left untouched" from "reset to
    // something that happens to look like default" -- a real regression
    // (e.g. record() running before the actuate() error is checked) could
    // slip through if the incoming snapshot/decision ever produced a
    // default-shaped AccountState by coincidence. Use a prior with concrete,
    // non-default history/windows/last_target -- values a buggy cycle would
    // visibly clobber with this cycle's own (unactuated) observation -- so
    // an equality failure here can only mean the state was actually mutated.
    #[test]
    fn run_cycle_does_not_advance_a_richly_populated_prior_state_on_actuation_failure() {
        let dir = tempfile::tempdir().unwrap();
        let snapshot_path = dir.path().join("snapshot.json");
        let snapshot = json!({
            "observed_at": Utc::now(),
            "fresh": true,
            "windows": [
                {"id": "five_hour", "used_fraction": 0.1, "resets_at": Utc::now() + chrono::Duration::hours(2)},
            ],
        });
        fs::write(&snapshot_path, snapshot.to_string()).unwrap();

        let mut accounts = BTreeMap::new();
        accounts.insert(
            "a".to_string(),
            account_config_with_failing_actuator(snapshot_path),
        );
        let config = Config {
            version: 1,
            poll_interval_seconds: 300,
            state_path: None,
            accounts,
            federation: None,
        };

        let prior = subscription_governor::state::AccountState {
            last_target: Some(7),
            windows: BTreeMap::from([(
                "five_hour".to_string(),
                subscription_governor::state::WindowSample {
                    observed_at: Utc::now() - chrono::Duration::hours(1),
                    used_fraction: 0.42,
                    resets_at: Utc::now() + chrono::Duration::hours(1),
                    workers: 2,
                },
            )]),
            ..Default::default()
        };

        let mut state = State::default();
        state.accounts.insert("a".to_string(), prior.clone());
        let shutdown = AtomicBool::new(false);
        let outcome = run_cycle(&config, &mut state, false, &shutdown, None);

        assert_eq!(outcome.actuation_failures, 1);
        assert_eq!(
            state.accounts.get("a"),
            Some(&prior),
            "a failed actuation must never overwrite the account's prior recorded state"
        );
    }
}

#[cfg(test)]
mod status_tests {
    use super::*;
    use subscription_governor::controller::{
        AdvisorySeverity, BankedResetDecision, WindowDecision,
    };

    fn decision(stale: bool, windows: Vec<WindowDecision>) -> Decision {
        let binding_window = windows.first().map(|window| window.id.clone());
        Decision {
            account: "a".to_owned(),
            observed_at: Utc::now(),
            current_workers: 1,
            desired_workers: 1,
            stale,
            windows,
            binding_window,
            banked_resets: None,
            backpressure: None,
            saturation: None,
            unowned_workers: 0,
            desired_total: None,
            catch_up_limits: None,
        }
    }

    fn window(reason: &str, desired_workers: u32) -> WindowDecision {
        WindowDecision {
            id: "five_hour".to_owned(),
            used_fraction: 0.5,
            target_utilization: 0.9,
            resets_at: Utc::now(),
            desired_workers,
            reason: reason.to_owned(),
            observed_burn_per_worker_hour: None,
        }
    }

    #[test]
    fn stale_decision_is_a_stale_drain() {
        let readiness = readiness_for_decision(&decision(true, Vec::new()));
        assert_eq!(readiness.state, ReadinessState::StaleDrain);
    }

    fn snapshot_with_lane_starved(lane_starved: Option<bool>) -> QuotaSnapshot {
        QuotaSnapshot {
            demand_summary: None,
            observed_at: Utc::now(),
            fresh: true,
            windows: Vec::new(),
            eligible_backlog_capacity: None,
            lane_starved,
            reset_credits: None,
            backpressure: None,
            saturation: None,
        }
    }

    /// subgov-6db97205: the demand publisher's lane-starvation verdict lands
    /// in the account's status.json entry exactly as published, and stays
    /// absent when the source publishes no verdict.
    #[test]
    fn lane_starvation_verdict_is_surfaced_into_the_readiness_report() {
        let surfaced = serde_json::to_value(AccountReadiness {
            lane_starved: snapshot_with_lane_starved(Some(true)).lane_starved,
            ..readiness_for_decision(&decision(false, Vec::new()))
        })
        .unwrap();
        assert_eq!(surfaced["lane_starved"], serde_json::json!(true));

        let silent = serde_json::to_value(AccountReadiness {
            lane_starved: snapshot_with_lane_starved(None).lane_starved,
            ..readiness_for_decision(&decision(false, Vec::new()))
        })
        .unwrap();
        assert!(silent.get("lane_starved").is_none());

        let failed = serde_json::to_value(readiness_for_failure(&AccountFailure::Observation(
            anyhow!("source unavailable"),
        )))
        .unwrap();
        assert!(failed.get("lane_starved").is_none());
    }

    #[test]
    fn demand_summary_is_surfaced_into_status_json() {
        let summary = DemandSummary {
            dispatchable_ready: 11,
            blocked_by_reason: BTreeMap::from([
                ("not_currently_claimable".to_owned(), 142),
                ("workspace_gate_degraded".to_owned(), 153),
            ]),
            gate_degraded_workspaces: 6,
        };
        let surfaced = serde_json::to_value(AccountReadiness {
            demand_summary: Some(summary),
            ..readiness_for_decision(&decision(false, Vec::new()))
        })
        .unwrap();
        assert_eq!(surfaced["demand_summary"]["dispatchable_ready"], 11);
        assert_eq!(
            surfaced["demand_summary"]["blocked_by_reason"]["workspace_gate_degraded"],
            153
        );
        assert_eq!(surfaced["demand_summary"]["gate_degraded_workspaces"], 6);
    }

    #[test]
    fn target_reached_window_is_an_intentional_hold() {
        let readiness = readiness_for_decision(&decision(false, vec![window("target_reached", 0)]));
        assert_eq!(readiness.state, ReadinessState::IntentionalHold);
    }

    #[test]
    fn manual_redemption_recommended_is_an_intentional_hold() {
        let mut d = decision(false, vec![window("paced_to_reset", 0)]);
        d.banked_resets = Some(BankedResetDecision {
            available_count: 1,
            governing_window: "weekly".to_owned(),
            minimum_pace_multiplier: 2.0,
            required_burn_per_hour: 0.1,
            aggregate_burn_per_hour: None,
            governed_worker_burn_per_hour: None,
            exogenous_burn_per_hour: None,
            max_feasible_burn_per_hour: None,
            feasible: false,
            eligible_backlog_capacity: 0,
            desired_workers: 0,
            freed_quota_usable: true,
            manual_redemption_recommended: true,
            deadline_missed: false,
            reason: "weekly_window_awaiting_manual_redemption".to_owned(),
            known_expirations: Vec::new(),
            credit_deadlines: Vec::new(),
            advisories: Vec::new(),
        });
        let readiness = readiness_for_decision(&d);
        assert_eq!(readiness.state, ReadinessState::IntentionalHold);
    }

    #[test]
    fn credit_deadline_advisory_is_emitted_as_a_standalone_operator_event() {
        let expires_at = "2026-10-05T04:19:00Z".parse().unwrap();
        let time = "2026-10-02T21:13:00Z".parse().unwrap();
        let advisory = CreditDeadlineAdvisory {
            credit_id: "8a8b".into(),
            expires_at,
            severity: AdvisorySeverity::Infeasible,
            slack_hours: -148.0,
            required_burn_per_hour: Some(0.0202),
            max_feasible_burn_per_hour: Some(0.005),
            feasible: false,
        };

        let event = banked_reset_advisory_event("codex", time, &advisory);
        assert_eq!(event["event"], "banked_reset_advisory");
        assert_eq!(event["account"], "codex");
        assert_eq!(event["advisory"]["credit_id"], "8a8b");
        assert_eq!(event["advisory"]["severity"], "infeasible");
        assert_eq!(event["advisory"]["required_burn_per_hour"], 0.0202);
        assert_eq!(event["advisory"]["max_feasible_burn_per_hour"], 0.005);
        assert!(event.get("redeem").is_none());
        serde_json::to_string(&event).unwrap();
    }

    #[test]
    fn an_ordinary_decision_is_healthy_learning_with_the_binding_reason() {
        let readiness = readiness_for_decision(&decision(false, vec![window("paced_to_reset", 2)]));
        assert_eq!(readiness.state, ReadinessState::HealthyLearning);
        assert_eq!(readiness.reason, "paced_to_reset");
    }

    #[test]
    fn observation_failure_is_a_provider_failure() {
        let readiness = readiness_for_failure(&AccountFailure::Observation(anyhow!("boom")));
        assert_eq!(readiness.state, ReadinessState::ProviderFailure);
    }

    #[test]
    fn actuation_failure_is_an_actuation_failure() {
        let readiness = readiness_for_failure(&AccountFailure::Actuation(anyhow!("boom")));
        assert_eq!(readiness.state, ReadinessState::ActuationFailure);
    }

    #[test]
    fn merge_status_report_updates_only_the_given_accounts_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("status.json");

        let mut first = BTreeMap::new();
        first.insert(
            "a".to_owned(),
            readiness_for_failure(&AccountFailure::Observation(anyhow!("x"))),
        );
        first.insert(
            "b".to_owned(),
            readiness_for_decision(&decision(true, Vec::new())),
        );
        merge_status_report(&path, &first).unwrap();

        let mut second = BTreeMap::new();
        second.insert(
            "a".to_owned(),
            readiness_for_decision(&decision(false, vec![window("below_ceiling", 3)])),
        );
        merge_status_report(&path, &second).unwrap();

        let bytes = fs::read(&path).unwrap();
        let recorded: BTreeMap<String, AccountReadiness> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            recorded.len(),
            2,
            "account b must survive an update that only touches a"
        );
        assert_eq!(recorded["a"].state, ReadinessState::HealthyLearning);
        assert_eq!(recorded["b"].state, ReadinessState::StaleDrain);
    }

    #[test]
    fn status_path_is_a_sibling_of_the_state_file() {
        let mut config = Config {
            version: 1,
            poll_interval_seconds: 300,
            state_path: Some(PathBuf::from("/var/lib/subscription-governor/state.json")),
            accounts: BTreeMap::new(),
            federation: None,
        };
        assert_eq!(
            config.status_path(),
            PathBuf::from("/var/lib/subscription-governor/status.json")
        );
        config.state_path = None;
        assert_eq!(
            config.status_path().file_name(),
            Some(std::ffi::OsStr::new("status.json"))
        );
    }
}

#[cfg(test)]
mod metrics_tests {
    use super::*;
    use subscription_governor::controller::WindowDecision;

    fn window(id: &str, resets_at: DateTime<Utc>) -> WindowDecision {
        WindowDecision {
            id: id.to_owned(),
            used_fraction: 0.42,
            target_utilization: 0.9,
            resets_at,
            desired_workers: 2,
            reason: "paced_to_reset".to_owned(),
            observed_burn_per_worker_hour: Some(0.01),
        }
    }

    fn decision(windows: Vec<WindowDecision>) -> Decision {
        Decision {
            account: "a".to_owned(),
            observed_at: Utc::now(),
            current_workers: 1,
            desired_workers: 3,
            stale: false,
            windows,
            binding_window: Some("weekly".to_owned()),
            banked_resets: None,
            backpressure: None,
            saturation: None,
            unowned_workers: 0,
            desired_total: None,
            catch_up_limits: None,
        }
    }

    #[test]
    fn a_fresh_metrics_line_reports_only_the_event_and_account_before_any_step_succeeds() {
        let now = Utc::now();
        let metrics = AccountMetrics::new("a".to_owned(), now);
        let value = serde_json::to_value(&metrics).unwrap();
        let object = value.as_object().unwrap();
        assert_eq!(object["event"], "metrics");
        assert_eq!(object["account"], "a");
        assert_eq!(object["source_success"], false);
        assert_eq!(object["actuation_attempted"], false);
        assert!(object["windows"].as_array().unwrap().is_empty());
        assert!(
            !object.contains_key("hosts"),
            "single-host metrics retain their existing JSON shape"
        );
        for absent in [
            "sample_age_seconds",
            "current_workers",
            "desired_workers",
            "decision_reason",
            "binding_window",
            "actuation_succeeded",
        ] {
            assert!(
                !object.contains_key(absent),
                "unpopulated field {absent:?} must be omitted, not printed as null"
            );
        }
    }

    #[test]
    fn apply_decision_fills_desired_workers_reason_and_binding_window() {
        let now = Utc::now();
        let mut metrics = AccountMetrics::new("a".to_owned(), now);
        let d = decision(vec![window("weekly", now + chrono::Duration::hours(2))]);
        metrics.apply_decision(&d, "paced_to_reset".to_owned(), now);
        assert_eq!(metrics.desired_workers, Some(3));
        assert_eq!(metrics.decision_reason.as_deref(), Some("paced_to_reset"));
        assert_eq!(metrics.binding_window.as_deref(), Some("weekly"));
        assert_eq!(metrics.windows.len(), 1);
        assert_eq!(metrics.windows[0].id, "weekly");
        assert_eq!(metrics.windows[0].seconds_until_reset, 2 * 3600);
    }

    #[test]
    fn apply_decision_clamps_seconds_until_reset_to_zero_for_a_reset_already_in_the_past() {
        let now = Utc::now();
        let mut metrics = AccountMetrics::new("a".to_owned(), now);
        let d = decision(vec![window(
            "five_hour",
            now - chrono::Duration::minutes(5),
        )]);
        metrics.apply_decision(&d, "reset_due".to_owned(), now);
        assert_eq!(metrics.windows[0].seconds_until_reset, 0);
    }
}
