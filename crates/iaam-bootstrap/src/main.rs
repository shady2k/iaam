//! Composition root (§3.2).
//!
//! The only place that knows about both transport and adapters.
//! The architecture guard verifies that this remains true.

mod bundle;
mod config;
mod connect;
mod finam_diagnostic;
mod instance;
mod provision;
mod repair_redemptions;
mod tinvest_diagnostic;
mod token;

use std::sync::Arc;

use iaam_app::AppServices;
use iaam_app::adapters::market::HttpOutbound;
use iaam_app::adapters::profile_ledger::StoreVersionLedger;
use iaam_app::adapters::sqlite::SqliteAdapter;
use iaam_app::ingest::profile::ProfileCatalogue;
use iaam_app::ports::{
    BrokerChannelFactory, BrokerVault, ClassificationRuleStore, Clock, SystemClock, TokenAdmin,
};
use iaam_broker::credentials::Key;
use iaam_broker::environment::Environment;
use iaam_http::{BrokerEgress, Gateway};
use iaam_server::rate_limit::RateLimiter;
use iaam_server::{ServerState, build};
use iaam_store::SqliteStore;
use zeroize::Zeroizing;

use crate::config::{Config, Place, PlaceSource, Places};
use crate::instance::{ensure_private_directory, open_database};
use crate::token::{SHOWN_ONCE, TokenCommand, claim_owner, issue_token, list_tokens, revoke_token};
use clap::{Parser, Subcommand, ValueEnum};

#[derive(Debug, Parser)]
#[command(name = "iaam", about = "The iaam service and local administration CLI")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the iaam server.
    Serve,
    /// Show where the instance's database and broker key live.
    Status,
    /// Claim a fresh instance and print its owner token once.
    ///
    /// The one command that creates a database: the file, and its
    /// directory with mode 0700, come into being here and nowhere else.
    /// Without `--label` the token is named `owner`.
    Claim {
        #[arg(long)]
        label: Option<String>,
    },
    /// Manage API tokens.
    Token {
        #[command(subcommand)]
        command: TokenCommand,
    },
    /// Manage broker credentials and access.
    Broker {
        #[command(subcommand)]
        command: BrokerCommand,
    },
    /// Move an instance's transferable state in and out of a file (§14).
    ///
    /// A local administration command and not a route: see the doc comment
    /// on `crate::bundle` for why an export is not the same act as reading a
    /// report and does not belong beside them on the HTTP surface.
    Bundle {
        #[command(subcommand)]
        command: BundleCommand,
    },
}

#[derive(Debug, Subcommand)]
enum BundleCommand {
    /// Export the sole owner's bundle to a file.
    Export {
        /// Where to write the archive. Refused if it already exists.
        #[arg(long)]
        output: std::path::PathBuf,
    },
    /// Restore an archive written by `bundle export` into this instance.
    Import {
        /// The archive to read.
        #[arg(long)]
        input: std::path::PathBuf,
        /// Required when this instance already holds journal facts: an
        /// explicit acknowledgement that the archive is merged into them
        /// rather than restored into an empty database.
        #[arg(long)]
        merge: bool,
    },
}

#[derive(Debug, Subcommand)]
enum BrokerCommand {
    /// Summarize Finam portfolio and trade contracts from a read-only database copy.
    DiagnoseFinam(finam_diagnostic::Args),
    /// Answer the open T-Invest refusals and cash differences from a read-only
    /// database copy, printing only allowlisted codes and magnitudes.
    DiagnoseTinvest(tinvest_diagnostic::Args),
    /// One-shot repair of historical redemption events missing `cash_posted`.
    /// Runs in read-only dry-run mode unless `--apply` is passed.
    RepairRedemptions(repair_redemptions::Args),
    /// Connect a broker with one command: key, hidden token, one checking
    /// call, stored credential, and the instance's broker requests on.
    Connect {
        /// The broker to connect: `finam` or `tinkoff`.
        broker: String,
        /// T-Invest's sandbox. Finam has only production and refuses it.
        #[arg(long)]
        sandbox: bool,
        /// Replace the active credential for this broker and environment
        /// after the same check, instead of refusing while one exists.
        #[arg(long)]
        replace: bool,
    },
    /// Turn the instance's stored broker-egress switch off.
    Off,
    /// Manage the broker encryption key.
    Key {
        #[command(subcommand)]
        command: BrokerKeyCommand,
    },
    /// Manage broker access credentials.
    Access {
        #[command(subcommand)]
        command: BrokerAccessCommand,
    },
}

#[derive(Debug, Subcommand)]
enum BrokerKeyCommand {
    /// Generate a broker encryption key at the broker key place (the
    /// default place, or IAAM_BROKER_KEY_FILE when set).
    Generate,
    /// Re-encrypt all broker access with a new key.
    Rotate {
        #[arg(long)]
        old: std::path::PathBuf,
        #[arg(long)]
        new: std::path::PathBuf,
    },
}

#[derive(Debug, Subcommand)]
enum BrokerAccessCommand {
    /// Add a broker credential read from standard input.
    Add {
        #[arg(long)]
        broker: String,
        #[arg(long, value_enum)]
        environment: BrokerEnvironmentArg,
    },
    /// Replace an active broker credential from standard input.
    Rotate {
        #[arg(long)]
        broker: String,
        #[arg(long, value_enum)]
        environment: BrokerEnvironmentArg,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum BrokerEnvironmentArg {
    Prod,
    Sandbox,
}

impl From<BrokerEnvironmentArg> for Environment {
    fn from(environment: BrokerEnvironmentArg) -> Self {
        match environment {
            BrokerEnvironmentArg::Prod => Self::Prod,
            BrokerEnvironmentArg::Sandbox => Self::Sandbox,
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum BrokerKeyError {
    #[error("key file {path} not found; run `iaam broker key generate`")]
    Missing {
        path: String,
        #[source]
        source: iaam_broker::credentials::CryptoError,
    },
    #[error(
        "key file {path} exists but is unreadable or has an invalid format; \
         do not create a new one over it: that would make all provisioned \
         accesses unreadable"
    )]
    Existing {
        path: String,
        #[source]
        source: iaam_broker::credentials::CryptoError,
    },
}

fn read_broker_key(path: &std::path::Path) -> Result<Key, BrokerKeyError> {
    let path_text = path.display().to_string();
    let missing = matches!(
        std::fs::metadata(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    );
    Key::from_file(path).map_err(|source| {
        if missing {
            BrokerKeyError::Missing {
                path: path_text,
                source,
            }
        } else {
            BrokerKeyError::Existing {
                path: path_text,
                source,
            }
        }
    })
}

fn format_error_chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str("\ncause: ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

fn report_error(error: &dyn std::error::Error) {
    eprintln!("error: {}", format_error_chain(error));
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    match run().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            report_error(error.as_ref());
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    reject_legacy_environment()?;
    let cli = Cli::parse();
    if matches!(
        &cli.command,
        Command::Broker {
            command: BrokerCommand::DiagnoseFinam(_)
        }
    ) {
        finam_diagnostic::quiet_process()?;
    }
    execute(cli.command, |name| std::env::var_os(name)).await
}

/// Runs one command against one resolved instance.
///
/// The resolver decides the database place for every command; the key
/// place is decided for the commands that need the key and asked about by
/// nobody else, so a container that names no key place cannot stand
/// between the owner and `claim`, `status`, the token commands or the
/// bundle commands. `status` and `broker key generate` need the places
/// alone; so are `broker off` and `broker key rotate`, whose two keys are
/// its own arguments. The commands that read the key — `serve`, `broker
/// connect` and the access commands — resolve the whole configuration. No arm creates anything by accident: creation
/// belongs to `claim` (the database, with its directory) and to `broker
/// key generate` (the key, with its directory). Every command that finds
/// no database refuses, naming the place it looked at, having created no
/// file and no directory.
async fn execute<F>(command: Command, get: F) -> Result<(), Box<dyn std::error::Error>>
where
    F: Fn(&str) -> Option<std::ffi::OsString>,
{
    match command {
        Command::Broker {
            command: BrokerCommand::DiagnoseFinam(args),
        } => {
            let report = finam_diagnostic::run(args, &get).await?;
            println!("{report}");
            Ok(())
        }
        Command::Broker {
            command: BrokerCommand::DiagnoseTinvest(args),
        } => {
            let report = tinvest_diagnostic::run(args, &get).await?;
            println!("{report}");
            Ok(())
        }
        Command::Broker {
            command: BrokerCommand::RepairRedemptions(args),
        } => {
            let report = repair_redemptions::run(args, &get).await?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(())
        }
        Command::Serve => serve(Config::from_lookup(&get)?).await,
        Command::Status => {
            let places = Places::from_lookup(&get)?;
            // The standing reads the place, then the database through the
            // one non-creating open: `status` stays safe to run before
            // anything exists, and an unreachable database is named with
            // its cause instead of being read as absence.
            let standing = crate::connect::database_standing(&places.database);
            print!("{}", status_report(&places, &standing));
            Ok(())
        }
        Command::Broker {
            command:
                BrokerCommand::Key {
                    command: BrokerKeyCommand::Generate,
                },
        } => {
            let places = Places::from_lookup(&get)?;
            generate_key(&places).await
        }
        Command::Claim { label } => {
            let Places {
                database,
                broker_key: _,
            } = Places::from_lookup(&get)?;
            ensure_private_directory(&database.path, "the instance's database")?;
            let mut store = SqliteStore::open(&database.path)?;
            iaam_app::adapters::sqlite::refresh_broker_operation_dictionaries(&mut store)?;
            // The claim is the one command that creates a database; the
            // dictionary it is read with is seeded here, before the first
            // `serve` opens it, so no file exists without it.
            iaam_app::adapters::sqlite::refresh_market_source_codes(&mut store)?;
            let admin = SqliteAdapter::new(store);
            let token = claim_owner(&admin, label).await?;
            println!("{token}");
            eprintln!("{SHOWN_ONCE}");
            Ok(())
        }
        Command::Token {
            command: TokenCommand::Issue { scope, label },
        } => {
            let places = Places::from_lookup(&get)?;
            let store = open_database(&places.database)?;
            let admin = SqliteAdapter::new(store);
            let token = issue_token(
                &admin,
                scope.into(),
                label,
                &SystemClock.today().to_string(),
            )
            .await?;
            println!("{token}");
            eprintln!("{SHOWN_ONCE}");
            Ok(())
        }
        Command::Token {
            command: TokenCommand::List,
        } => {
            let places = Places::from_lookup(&get)?;
            let store = open_database(&places.database)?;
            let admin = SqliteAdapter::new(store);
            print!("{}", list_tokens(&admin).await?);
            Ok(())
        }
        Command::Token {
            command: TokenCommand::Revoke { target },
        } => {
            let places = Places::from_lookup(&get)?;
            let store = open_database(&places.database)?;
            let admin = SqliteAdapter::new(store);
            println!("{}", revoke_token(&admin, &target).await?);
            Ok(())
        }
        Command::Broker {
            command:
                BrokerCommand::Key {
                    command: BrokerKeyCommand::Rotate { old, new },
                },
        } => {
            let places = Places::from_lookup(&get)?;
            let mut store = open_database(&places.database)?;
            let old_key = read_broker_key(&old).map_err(|error| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("old key could not be read: {error}"),
                )
            })?;
            let new_key = read_broker_key(&new).map_err(|error| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("new key could not be read: {error}"),
                )
            })?;
            let rotated = provision::rotate_broker_access(&mut store, &old_key, &new_key)?;
            println!("broker accesses re-encrypted: {rotated}");
            Ok(())
        }
        Command::Broker {
            command:
                BrokerCommand::Access {
                    command:
                        BrokerAccessCommand::Add {
                            broker,
                            environment,
                        },
                },
        } => {
            let config = Config::from_lookup(&get)?;
            let mut store = open_database(&config.database)?;
            let key = read_broker_key(&config.broker_key.path)?;
            let id = provision::add_broker_access(
                &mut store,
                &key,
                &broker,
                environment.into(),
                &read_token()?,
            )?;
            println!(
                "broker access {broker} ({}) provisioned: {id}",
                Environment::from(environment).code()
            );
            Ok(())
        }
        Command::Broker {
            command:
                BrokerCommand::Access {
                    command:
                        BrokerAccessCommand::Rotate {
                            broker,
                            environment,
                        },
                },
        } => {
            let config = Config::from_lookup(&get)?;
            let mut store = open_database(&config.database)?;
            let key = read_broker_key(&config.broker_key.path)?;
            let id = provision::replace_broker_access(
                &mut store,
                &key,
                &broker,
                environment.into(),
                &read_token()?,
            )?;
            println!(
                "broker access {broker} ({}) replaced: {id}",
                Environment::from(environment).code()
            );
            Ok(())
        }
        Command::Broker {
            command:
                BrokerCommand::Connect {
                    broker,
                    sandbox,
                    replace,
                },
        } => {
            let config = Config::from_lookup(&get)?;
            let mut store = open_database(&config.database)?;
            let key = crate::connect::key_for_connect(&config.broker_key)?;
            // The owner is connecting: the check goes out under the same
            // gateway and tally as every broker request, whether or not the
            // stored switch was on before. On success the stored switch is
            // turned on; on refusal it is left as it was.
            let gateway = Arc::new(Gateway::production(
                BrokerEgress::On,
                &config.database.path,
            )?);
            let environment = if sandbox {
                Environment::Sandbox
            } else {
                Environment::Prod
            };
            let (display, _) = crate::connect::broker_display(&broker, environment).ok_or_else(
                || -> Box<dyn std::error::Error> {
                    crate::connect::ConnectError::UnsupportedBroker {
                        broker: broker.clone(),
                    }
                    .into()
                },
            )?;
            let token = crate::connect::read_token_hidden(display, environment)?;
            let message = crate::connect::run(crate::connect::ConnectRun {
                store: &mut store,
                key: &key,
                database: &config.database.path,
                gateway,
                broker: &broker,
                environment,
                token,
                replace,
            })
            .await?;
            println!("{message}");
            Ok(())
        }
        Command::Broker {
            command: BrokerCommand::Off,
        } => {
            let places = Places::from_lookup(&get)?;
            let mut store = open_database(&places.database)?;
            store.set_broker_egress_enabled(false)?;
            println!(
                "broker requests are off: `serve` will not send them; \
                 `iaam broker connect <broker>` turns them on again, \
                 and IAAM_BROKER_EGRESS=on still forces them on for developer tools."
            );
            Ok(())
        }
        Command::Bundle {
            command: BundleCommand::Export { output },
        } => {
            let places = Places::from_lookup(&get)?;
            let store = open_database(&places.database)?;
            let summary = bundle::export_to_file(&store, &output)?;
            println!("{summary}");
            Ok(())
        }
        Command::Bundle {
            command: BundleCommand::Import { input, merge },
        } => {
            let places = Places::from_lookup(&get)?;
            let mut store = open_database(&places.database)?;
            let report = bundle::import_from_file(&mut store, &input, merge)?;
            println!("{report}");
            Ok(())
        }
    }
}
fn legacy_replacement(is_set: impl Fn(&str) -> bool) -> Option<(&'static str, &'static str)> {
    [
        ("IAAM_ISSUE_OWNER_TOKEN", "token issue"),
        ("IAAM_ADD_BROKER_ACCESS", "broker access add"),
        ("IAAM_GENERATE_BROKER_KEY", "broker key generate"),
        (
            "IAAM_BROKER_KEY_OLD_FILE",
            "broker key rotate --old <path> --new <path>",
        ),
        (
            "IAAM_BROKER_KEY_NEW_FILE",
            "broker key rotate --old <path> --new <path>",
        ),
    ]
    .into_iter()
    .find(|(variable, _)| is_set(variable))
}

fn reject_legacy_environment() -> Result<(), Box<dyn std::error::Error>> {
    if let Some((variable, command)) =
        legacy_replacement(|variable| std::env::var_os(variable).is_some())
    {
        return Err(
            format!("environment variable {variable} was replaced by `iaam {command}`").into(),
        );
    }
    Ok(())
}

async fn serve(config: Config) -> Result<(), Box<dyn std::error::Error>> {
    // Logging is mandatory: without it, acceptance debugging is impossible.
    // Sensitive fields are never logged — only the token's hash, never the
    // token itself, reaches the log (§14).
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let store = open_database(&config.database)?;
    let broker_key = broker_key_for_serve(&config.broker_key)?;
    let market_store = open_database(&config.database)?;
    // The one gateway of the process. Each broker endpoint is owned by one
    // process for this gateway's lifetime; boot-clock budgets, spacing and the
    // rolling 24-hour ceiling persist in the configured outbound tally.
    // The switch is the instance's stored word (migration 0008): a successful
    // `broker connect` turned it on and `broker off` turns it off. The
    // environment variable still overrides it: `off` forces a deployment that
    // must not call a broker, `on` serves developer tools.
    let broker_egress = BrokerEgress::resolve(
        |name| std::env::var_os(name),
        store.broker_egress()?.enabled,
    )?;
    let gateway = Arc::new(Gateway::production(broker_egress, &config.database.path)?);
    let http = Arc::new(HttpOutbound::new(gateway.clone()));

    // Assembled once, here, because the catalogue belongs to the deployment.
    // Bundled profiles always; the operator's directory only where he named
    // one, and never from a default path.
    //
    // Bound against this instance's own record before the store is handed on,
    // and before anything reads a document. A version is a name for a content
    // (decision 0019 §5): a profile whose content changed under a version this
    // instance already recorded is refused here, rather than stamping a second
    // content on a `ParserVersion` that facts in the journal already carry.
    let profiles = Arc::new(
        match &config.source_profiles {
            Some(directory) => ProfileCatalogue::with_local(directory),
            None => ProfileCatalogue::bundled(),
        }
        .bound_by(&mut StoreVersionLedger::new(&store)),
    );
    // Published on the catalogue route as well, but an operator whose import
    // stopped working reads the log first, and a refusal nobody sees is the
    // silence this whole arrangement exists to break.
    for refused in profiles.refused() {
        tracing::warn!(
            profile = refused.id.as_deref().unwrap_or("unnamed"),
            reason = %refused.reason,
            "a source profile was refused and will not read documents"
        );
    }

    // The same adapter serves as both fact storage and broker-access
    // storage: both use one database connection, and a second instance
    // would mean a second writer. Every broker channel it opens sends through
    // the process's one gateway, built above, so channels and market sources
    // draw on the same budgets.
    let adapter = Arc::new(SqliteAdapter::with_broker_key(
        store,
        broker_key,
        gateway.clone(),
    ));
    let broker: Arc<dyn BrokerVault> = adapter.clone();
    let channels: Arc<dyn BrokerChannelFactory> = adapter.clone();
    let rules: Arc<dyn ClassificationRuleStore> = adapter.clone();
    let broker_dictionary: Arc<dyn iaam_app::ports::BrokerDictionary> = adapter.clone();
    let tokens: Arc<dyn TokenAdmin> = adapter.clone();
    let services = Arc::new(AppServices {
        store: adapter.clone(),
        directory: adapter.clone(),
        broker,
        tokens,
        clock: Arc::new(SystemClock),
        channels,
        categories: adapter,
        rules,
        http,
        broker_dictionary,
        market_store: Arc::new(tokio::sync::Mutex::new(market_store)),
        profiles,
        running_syncs: iaam_app::sync::RunningSyncs::default(),
    });
    let limiter = Arc::new(RateLimiter::new(config.rate_limit, config.rate_window));
    let state = ServerState::new(services, limiter);
    // The daily queue: off unless the deployment named series, and the whole
    // plan is installed before the first pass so a started instance never
    // runs half of one.
    if config.market_sync.is_off() {
        tracing::info!(
            "daily queue: off (IAAM_MARKET_SYNC_SERIES names no series              and IAAM_BROKER_SYNC_FROM names no start date)"
        );
    } else {
        let schedule = config.market_sync.schedule();
        let broker_from = config
            .market_sync
            .broker_sync()
            .map(|plan| plan.from().to_string())
            .unwrap_or_else(|| "off".to_owned());
        tracing::info!(
            series = %config
                .market_sync
                .series()
                .iter()
                .map(iaam_app::jobs::MarketSeries::text)
                .collect::<Vec<_>>()
                .join(","),
            broker_from = %broker_from,
            at = %schedule.close_time(),
            offset_hours = schedule.offset().whole_hours(),
            "daily queue: enabled"
        );
        state.schedule_market_sync(config.market_sync.clone());
    }
    let scheduler = state.market_scheduler.clone();
    let (router, _api) = build(state)?;

    let listener = tokio::net::TcpListener::bind(config.listen).await?;
    // The queue starts only once the address is ours: a second instance that
    // finds the port taken must not reach a source or write a run, because it
    // has not started at all.
    let queue = scheduler.clone().spawn();
    tracing::info!(address = %config.listen, "server started");
    let stopping = scheduler.clone();
    let served = axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            shutdown().await;
            // Stop taking new targets as the signal arrives, not after the
            // in-flight HTTP requests have been answered: during that wait the
            // queue would otherwise be free to start a new pass.
            stopping.stop();
        })
        .await;
    // Let a pass already under way finish, rather than tearing a write in half.
    scheduler.stop();
    scheduler.wait_idle().await;
    queue.abort();
    tracing::info!("daily queue: stopped");
    served?;
    Ok(())
}

/// Reads the broker key for `serve`, which may run without one.
///
/// The key place is always resolved, but `serve` still starts without
/// encryption when the default place holds no file: an instance that never
/// talks to a broker has none, and the routes that would need it answer
/// `not_configured` until a key is generated and the service restarted. A
/// place named by `IAAM_BROKER_KEY_FILE` is a different fact — the operator
/// said the key is there, so a missing file is a refusal, not a silent
/// start without encryption.
fn broker_key_for_serve(place: &Place) -> Result<Option<Key>, Box<dyn std::error::Error>> {
    match place.source {
        PlaceSource::Variable => Ok(Some(read_broker_key(&place.path)?)),
        PlaceSource::Default if place.path.is_file() => Ok(Some(read_broker_key(&place.path)?)),
        PlaceSource::Default => Ok(None),
    }
}

/// The report `iaam status` prints: where the instance's database and
/// broker key live, whether each file is there, who chose the place, and —
/// when the database opened — the stored broker word: whether broker
/// requests are on and which brokers are connected, names and environments
/// only. No secret is read at all — this command exists to be safe to run
/// before anything exists. A place counts as present only when a regular
/// file is there: a directory in its way is reported as absent, and a file
/// that cannot be read is reported as unreachable with its cause, never as
/// absent.
fn status_report(places: &Places, database: &crate::connect::DatabaseStanding) -> String {
    // A key place that does not exist is not an error for `status`: the
    // command still answers for the database, and the reason is the answer
    // for the key.
    let broker_key = match &places.broker_key {
        Ok(place) => format!(
            "broker key: {} ({}; {})",
            place.path.display(),
            place_source_text(place.source, "IAAM_BROKER_KEY_FILE"),
            existence_text(place.path.is_file()),
        ),
        Err(reason) => format!("broker key: {reason}"),
    };
    let (database_word, broker_lines) = match database {
        crate::connect::DatabaseStanding::Absent => (
            "absent".to_owned(),
            "broker requests: off (no database yet, so nothing is stored anywhere)\n".to_owned(),
        ),
        crate::connect::DatabaseStanding::Unreachable { cause } => (
            format!("unreachable: {cause}"),
            format!("broker requests: unknown, the database cannot be read ({cause})\n"),
        ),
        crate::connect::DatabaseStanding::Read { broker_lines } => {
            ("present".to_owned(), broker_lines.clone())
        }
    };
    let mut report = format!(
        "database: {} ({}; {database_word})\n{broker_key}\n",
        places.database.path.display(),
        place_source_text(places.database.source, "IAAM_DATABASE"),
    );
    report.push_str(&broker_lines);
    report
}

/// `iaam broker key generate`: writes the key at the resolved place, but
/// only onto an instance that exists — the database is opened first, so a
/// command refused for a missing instance has created no file and no
/// directory, not even the key's.
async fn generate_key(places: &Places) -> Result<(), Box<dyn std::error::Error>> {
    open_database(&places.database)?;
    let key_place = places.key_place()?;
    ensure_private_directory(&key_place.path, "the broker key file")?;
    Key::create_at(&key_place.path)?;
    println!("key created: {}", key_place.path.display());
    Ok(())
}

fn place_source_text(source: PlaceSource, variable: &'static str) -> &'static str {
    match source {
        PlaceSource::Variable => variable,
        PlaceSource::Default => "default",
    }
}

fn existence_text(exists: bool) -> &'static str {
    if exists { "present" } else { "absent" }
}

/// Read the token from standard input.
///
/// Returned in zeroizing memory: the plaintext token lives only until
/// encryption and does not remain in freed process memory.
fn read_token() -> Result<Zeroizing<String>, Box<dyn std::error::Error>> {
    // The prompt goes to stderr: stdout carries the command's response,
    // and the prompt must not be mixed into it.
    eprintln!("paste the broker token and finish input (Ctrl-D):");
    let mut token = Zeroizing::new(String::new());
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut token)?;
    Ok(token)
}

async fn shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {
                        tracing::info!(signal = "SIGINT", "shutdown signal received");
                    }
                    _ = terminate.recv() => {
                        tracing::info!(signal = "SIGTERM", "shutdown signal received");
                    }
                }
                return;
            }
            Err(error) => {
                tracing::warn!(%error, "could not install SIGTERM handler; waiting for SIGINT");
            }
        }
    }

    let _ = tokio::signal::ctrl_c().await;
    tracing::info!(signal = "SIGINT", "shutdown signal received");
}

#[cfg(test)]
mod tests {
    use super::{
        BrokerAccessCommand, BrokerCommand, BrokerEnvironmentArg, BrokerKeyCommand, BundleCommand,
        Cli, Command, Config, Key, Place, PlaceSource, Places, SqliteAdapter, TokenCommand,
        broker_key_for_serve, claim_owner, execute, format_error_chain, legacy_replacement,
        read_broker_key, serve, status_report,
    };
    use crate::token::TokenScopeArg;
    use clap::Parser;

    #[cfg(unix)]
    async fn assert_shutdown_signal(signal: nix::sys::signal::Signal, expected: &str) {
        use std::future::{Future, poll_fn};
        use std::sync::{Arc, Mutex};
        use std::task::Poll;
        use std::time::Duration;
        use tracing::instrument::WithSubscriber;

        #[derive(Clone)]
        struct Capture(Arc<Mutex<Vec<u8>>>);

        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
            type Writer = tracing_subscriber::fmt::writer::MutexGuardWriter<'a, Vec<u8>>;

            fn make_writer(&'a self) -> Self::Writer {
                self.0.make_writer()
            }
        }

        let capture = Capture(Arc::default());
        let subscriber = tracing_subscriber::fmt()
            .with_writer(capture.clone())
            .with_ansi(false)
            .without_time()
            .finish();
        let mut shutdown = Box::pin(super::shutdown().with_subscriber(subscriber));
        // Polling to Pending installs both handlers before a signal can be raised.
        // No other task runs on this current-thread runtime between here and spawn.
        poll_fn(|cx| {
            assert!(shutdown.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        let task = tokio::spawn(shutdown);
        nix::sys::signal::raise(signal).expect("raise the registered signal");
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("shutdown responds to the signal")
            .expect("shutdown task completes without panicking");

        let log = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        assert!(log.contains("shutdown signal received"), "{log}");
        assert!(log.contains(&format!("signal=\"{expected}\"")), "{log}");
    }

    // Separate tests give each signal its own process under nextest.
    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_receives_sigterm_in_process() {
        assert_shutdown_signal(nix::sys::signal::Signal::SIGTERM, "SIGTERM").await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_receives_sigint_in_process() {
        assert_shutdown_signal(nix::sys::signal::Signal::SIGINT, "SIGINT").await;
    }

    #[test]
    fn missing_broker_key_explains_generation_command() {
        let path = std::env::temp_dir().join(format!(
            "iaam-bootstrap-missing-broker-key-{}",
            std::process::id()
        ));
        let error = match read_broker_key(&path) {
            Ok(_) => panic!("test key file unexpectedly exists"),
            Err(error) => error,
        };

        let text = format_error_chain(&error);
        assert!(text.contains("iaam broker key generate"));
        assert!(text.contains("key file"));
        assert!(!text.contains("KeyFileUnreadable"));
        assert!(!text.contains("Invalid {"));
    }

    #[test]
    fn invalid_existing_broker_key_warns_against_replacement() {
        let path = std::env::temp_dir().join(format!(
            "iaam-bootstrap-invalid-broker-key-{}",
            std::process::id()
        ));
        if let Err(error) = std::fs::write(&path, "not-base64") {
            panic!("could not prepare test key file: {error}");
        }

        let error = match read_broker_key(&path) {
            Ok(_) => panic!("corrupted test key was unexpectedly accepted"),
            Err(error) => error,
        };
        let _ = std::fs::remove_file(&path);

        let text = format_error_chain(&error);
        assert!(text.contains("exists"));
        assert!(text.contains("invalid format"));
        assert!(text.contains("do not create a new one over it"));
        assert!(!text.contains("IAAM_GENERATE_BROKER_KEY=1"));
        assert!(!text.contains("Invalid {"));
    }

    #[test]
    fn cli_parses_broker_access_rotate_without_a_token_argument() {
        let cli = Cli::try_parse_from([
            "iaam",
            "broker",
            "access",
            "rotate",
            "--broker",
            "tinkoff",
            "--environment",
            "sandbox",
        ])
        .unwrap();

        assert!(matches!(
            cli.command,
            Command::Broker {
                command: BrokerCommand::Access {
                    command: BrokerAccessCommand::Rotate {
                        broker,
                        environment: BrokerEnvironmentArg::Sandbox,
                    },
                },
            } if broker == "tinkoff"
        ));
    }

    #[test]
    fn cli_parses_bundle_export_and_import() {
        let export =
            Cli::try_parse_from(["iaam", "bundle", "export", "--output", "out.json"]).unwrap();
        assert!(matches!(
            export.command,
            Command::Bundle {
                command: BundleCommand::Export { output }
            } if output == std::path::Path::new("out.json")
        ));

        let import =
            Cli::try_parse_from(["iaam", "bundle", "import", "--input", "in.json", "--merge"])
                .unwrap();
        assert!(matches!(
            import.command,
            Command::Bundle {
                command: BundleCommand::Import { input, merge: true }
            } if input == std::path::Path::new("in.json")
        ));

        let import_no_merge =
            Cli::try_parse_from(["iaam", "bundle", "import", "--input", "in.json"]).unwrap();
        assert!(matches!(
            import_no_merge.command,
            Command::Bundle {
                command: BundleCommand::Import { merge: false, .. }
            }
        ));
    }

    #[test]
    fn legacy_variables_name_their_replacement_commands() {
        let cases = [
            ("IAAM_ISSUE_OWNER_TOKEN", "token issue"),
            ("IAAM_ADD_BROKER_ACCESS", "broker access add"),
            ("IAAM_GENERATE_BROKER_KEY", "broker key generate"),
            (
                "IAAM_BROKER_KEY_OLD_FILE",
                "broker key rotate --old <path> --new <path>",
            ),
            (
                "IAAM_BROKER_KEY_NEW_FILE",
                "broker key rotate --old <path> --new <path>",
            ),
        ];

        for (variable, command) in cases {
            assert_eq!(
                legacy_replacement(|candidate| candidate == variable),
                Some((variable, command))
            );
        }
    }

    /// The property defended here is that exactly one of two simultaneous
    /// claims wins. Moving issuance behind `TokenAdmin` did not change it: two
    /// operating-system threads, one barrier, two connections to one file. Each
    /// thread drives the async port on a runtime of its own, because the race
    /// has to happen between threads rather than between two tasks that a
    /// single-threaded executor would interleave for them.
    #[test]
    fn concurrent_claims_leave_one_owner_and_refuse_the_other() {
        use std::sync::{Arc, Barrier};
        use std::thread;

        let path = std::env::temp_dir().join(format!(
            "iaam-bootstrap-concurrent-claim-{}.sqlite",
            uuid::Uuid::new_v4()
        ));
        let first = SqliteAdapter::new(iaam_store::SqliteStore::open(&path).unwrap());
        let second = SqliteAdapter::new(iaam_store::SqliteStore::open(&path).unwrap());
        let barrier = Arc::new(Barrier::new(2));

        let claim = |adapter: SqliteAdapter, label: &'static str, barrier: Arc<Barrier>| {
            thread::spawn(move || {
                // The runtime is built before the barrier: the threads must meet
                // at the claim itself, not at each other's start-up.
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap();
                barrier.wait();
                runtime
                    .block_on(claim_owner(&adapter, Some(label.to_owned())))
                    .map_err(|error| error.to_string())
            })
        };
        let first_thread = claim(first, "Main", Arc::clone(&barrier));
        let second_thread = claim(second, "Savings", Arc::clone(&barrier));

        let first_result = first_thread.join().unwrap();
        let second_result = second_thread.join().unwrap();
        let results = [first_result, second_result];
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        let refusal = results
            .iter()
            .find_map(|result| result.as_ref().err())
            .expect("one claim must be refused");
        assert!(refusal.to_string().contains("instance is already claimed"));

        let check = iaam_store::SqliteStore::open(&path).unwrap();
        assert!(matches!(
            check.sole_token_owner().unwrap(),
            iaam_store::broker_access::SoleOwner::Single(_)
        ));
        std::fs::remove_file(path).unwrap();
    }

    /// A lookup closure over a private temporary home: it stands in for the
    /// environment, so the real home directory is never touched.
    fn lookup_with(values: &[(&str, &str)]) -> impl Fn(&str) -> Option<std::ffi::OsString> {
        let owned: Vec<(String, std::ffi::OsString)> = values
            .iter()
            .map(|(key, value)| ((*key).to_owned(), std::ffi::OsString::from(*value)))
            .collect();
        move |name| {
            owned
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        }
    }

    fn places_with(values: &[(&str, &str)]) -> Places {
        Places::from_lookup(lookup_with(values)).unwrap()
    }

    fn config_with(values: &[(&str, &str)]) -> Config {
        Config::from_lookup(lookup_with(values)).unwrap()
    }

    fn temp_home(tag: &str) -> std::path::PathBuf {
        let home =
            std::env::temp_dir().join(format!("iaam-bootstrap-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&home).unwrap();
        home
    }

    fn directory_mode(path: &std::path::Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[tokio::test]
    async fn token_issue_without_a_database_refuses_and_creates_nothing() {
        let home = temp_home("token-refusal");
        let database = home.join(".local/share/iaam/iaam.db");
        let home_str = home.to_str().unwrap();
        let values = [("HOME", home_str)];
        let lookup = lookup_with(&values);

        let error = execute(
            Command::Token {
                command: TokenCommand::Issue {
                    label: None,
                    scope: TokenScopeArg::Owner,
                },
            },
            lookup,
        )
        .await
        .unwrap_err();

        let text = format_error_chain(error.as_ref());
        assert!(text.contains("no database at"), "{text}");
        assert!(
            text.contains(database.display().to_string().as_str()),
            "{text}"
        );
        assert!(text.contains("iaam claim"), "{text}");
        assert!(
            !database.exists(),
            "the refused command must not create the file"
        );
        assert!(
            !home.join(".local").exists(),
            "no directory may appear either"
        );
        std::fs::remove_dir_all(&home).unwrap();
    }
    #[tokio::test]
    async fn token_list_without_a_database_refuses_and_creates_nothing() {
        let home = temp_home("token-list-refusal");
        let database = home.join(".local/share/iaam/iaam.db");
        let values = [("HOME", home.to_str().unwrap())];
        let lookup = lookup_with(&values);

        let error = execute(
            Command::Token {
                command: TokenCommand::List,
            },
            lookup,
        )
        .await
        .unwrap_err();

        let text = format_error_chain(error.as_ref());
        assert!(text.contains("no database at"), "{text}");
        assert!(
            text.contains(database.display().to_string().as_str()),
            "{text}"
        );
        assert!(!database.exists());
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[tokio::test]
    async fn token_revoke_without_a_database_refuses_and_creates_nothing() {
        let home = temp_home("token-revoke-refusal");
        let database = home.join(".local/share/iaam/iaam.db");
        let values = [("HOME", home.to_str().unwrap())];
        let lookup = lookup_with(&values);

        let error = execute(
            Command::Token {
                command: TokenCommand::Revoke {
                    target: "home agent".to_owned(),
                },
            },
            lookup,
        )
        .await
        .unwrap_err();

        let text = format_error_chain(error.as_ref());
        assert!(text.contains("no database at"), "{text}");
        assert!(
            text.contains(database.display().to_string().as_str()),
            "{text}"
        );
        assert!(!database.exists());
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[tokio::test]
    async fn bundle_export_without_a_database_refuses_and_creates_nothing() {
        let home = temp_home("bundle-refusal");
        let database = home.join(".local/share/iaam/iaam.db");
        let output = home.join("out.bundle.json");
        let home_str = home.to_str().unwrap();
        let values = [("HOME", home_str)];
        let lookup = lookup_with(&values);

        let error = execute(
            Command::Bundle {
                command: BundleCommand::Export {
                    output: output.clone(),
                },
            },
            lookup,
        )
        .await
        .unwrap_err();

        let text = format_error_chain(error.as_ref());
        assert!(text.contains("no database at"), "{text}");
        assert!(
            text.contains(database.display().to_string().as_str()),
            "{text}"
        );
        assert!(!database.exists());
        assert!(!output.exists(), "no archive was written either");
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[tokio::test]
    async fn broker_access_add_without_a_database_refuses_before_reading_input() {
        let home = temp_home("access-refusal");
        let database = home.join(".local/share/iaam/iaam.db");
        let home_str = home.to_str().unwrap();
        let values = [("HOME", home_str)];
        let lookup = lookup_with(&values);

        let error = execute(
            Command::Broker {
                command: BrokerCommand::Access {
                    command: BrokerAccessCommand::Add {
                        broker: "tinkoff".to_owned(),
                        environment: BrokerEnvironmentArg::Sandbox,
                    },
                },
            },
            lookup,
        )
        .await
        .unwrap_err();

        let text = format_error_chain(error.as_ref());
        assert!(text.contains("no database at"), "{text}");
        assert!(
            text.contains(database.display().to_string().as_str()),
            "{text}"
        );
        assert!(!database.exists());
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[tokio::test]
    async fn serve_without_a_database_refuses_and_creates_nothing() {
        let home = temp_home("serve-refusal");
        let database = home.join(".local/share/iaam/iaam.db");
        let home_str = home.to_str().unwrap();
        let values = [("HOME", home_str)];

        let error = serve(config_with(&values)).await.unwrap_err();

        let text = format_error_chain(error.as_ref());
        assert!(text.contains("no database at"), "{text}");
        assert!(
            text.contains(database.display().to_string().as_str()),
            "{text}"
        );
        assert!(!database.exists());
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[tokio::test]
    async fn claim_creates_the_database_and_its_private_directory() {
        let home = temp_home("claim-creates");
        let database = home.join(".local/share/iaam/iaam.db");
        let home_str = home.to_str().unwrap();
        let values = [("HOME", home_str)];
        let lookup = lookup_with(&values);

        execute(
            Command::Claim {
                label: Some("Main".to_owned()),
            },
            lookup,
        )
        .await
        .expect("claim creates the instance");

        assert!(database.is_file(), "claim created the database");
        assert_eq!(
            directory_mode(&home.join(".local/share/iaam")),
            0o700,
            "the instance directory is private"
        );
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[tokio::test]
    async fn a_set_variable_moves_the_instance_and_the_default_place_stays_untouched() {
        let home = temp_home("override");
        let home_str = home.to_str().unwrap();
        let database = home.join("other.db");
        let values = [
            ("IAAM_DATABASE", database.to_str().unwrap()),
            ("HOME", home_str),
        ];
        let lookup = lookup_with(&values);

        execute(
            Command::Claim {
                label: Some("Main".to_owned()),
            },
            lookup,
        )
        .await
        .expect("claim honours the override");

        assert!(database.is_file());
        assert!(
            !home.join(".local").exists(),
            "the default place was not created"
        );
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[tokio::test]
    async fn broker_key_generate_without_an_instance_refuses_and_creates_nothing() {
        let home = temp_home("generate-refusal");
        let database = home.join(".local/share/iaam/iaam.db");
        let home_str = home.to_str().unwrap();
        let values = [("HOME", home_str)];
        let lookup = lookup_with(&values);

        let error = execute(
            Command::Broker {
                command: BrokerCommand::Key {
                    command: BrokerKeyCommand::Generate,
                },
            },
            lookup,
        )
        .await
        .unwrap_err();

        let text = format_error_chain(error.as_ref());
        assert!(text.contains("no database at"), "{text}");
        assert!(
            text.contains(database.display().to_string().as_str()),
            "{text}"
        );
        assert!(text.contains("iaam claim"), "{text}");
        assert!(!database.exists());
        assert!(
            !home.join(".config").exists(),
            "a refused generate creates not even the key directory"
        );
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[tokio::test]
    async fn broker_key_generate_creates_its_directory_and_never_overwrites() {
        let home = temp_home("key-generate");
        let key = home.join(".config/iaam/broker-key");

        // The documented order: the instance is claimed, then the key is
        // generated for it.
        execute(
            Command::Claim {
                label: Some("Main".to_owned()),
            },
            lookup_with(&[("HOME", home.to_str().unwrap())]),
        )
        .await
        .expect("claim creates the instance");
        execute(
            Command::Broker {
                command: BrokerCommand::Key {
                    command: BrokerKeyCommand::Generate,
                },
            },
            lookup_with(&[("HOME", home.to_str().unwrap())]),
        )
        .await
        .expect("generate creates the key");

        assert!(key.is_file(), "the key was written at the resolved place");
        assert_eq!(directory_mode(&home.join(".config/iaam")), 0o700);

        let error = execute(
            Command::Broker {
                command: BrokerCommand::Key {
                    command: BrokerKeyCommand::Generate,
                },
            },
            lookup_with(&[("HOME", home.to_str().unwrap())]),
        )
        .await
        .unwrap_err();
        assert!(
            format_error_chain(error.as_ref()).contains("already exists"),
            "an existing key is never overwritten"
        );
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn status_reports_a_directory_in_a_files_place_as_absent() {
        let home = temp_home("status-directory");
        std::fs::create_dir_all(home.join(".local/share/iaam/iaam.db")).unwrap();
        std::fs::create_dir_all(home.join(".config/iaam/broker-key")).unwrap();

        let places = places_with(&[("HOME", home.to_str().unwrap())]);
        let standing = crate::connect::database_standing(&places.database);
        let report = status_report(&places, &standing);

        assert!(!report.contains("present"), "{report}");
        assert_eq!(report.matches("(default; absent)").count(), 2, "{report}");
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn status_reports_an_unreachable_database_with_its_cause() {
        use std::os::unix::fs::PermissionsExt;
        let home = temp_home("status-unreachable");
        std::fs::create_dir_all(home.join(".local/share/iaam")).unwrap();
        std::fs::write(home.join(".local/share/iaam/iaam.db"), b"not a database").unwrap();

        let places = places_with(&[("HOME", home.to_str().unwrap())]);
        // The directory is made unreadable after the places are resolved:
        // the file is there, but nothing about it can be examined. The old
        // is-file check read this as absence.
        let directory = home.join(".local/share/iaam");
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o000)).unwrap();
        let standing = crate::connect::database_standing(&places.database);
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        let report = status_report(&places, &standing);

        assert!(report.contains("(default; unreachable: "), "{report}");
        assert!(report.contains("Permission denied"), "{report}");
        assert!(
            report.contains("broker requests: unknown, the database cannot be read ("),
            "{report}"
        );
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[tokio::test]
    async fn status_reports_places_existence_and_source() {
        let home = temp_home("status");
        let database = home.join(".local/share/iaam/iaam.db");
        let key = home.join(".config/iaam/broker-key");
        let places = places_with(&[("HOME", home.to_str().unwrap())]);
        let standing = crate::connect::database_standing(&places.database);
        let report = status_report(&places, &standing);
        assert!(
            report.contains(database.display().to_string().as_str()),
            "{report}"
        );
        assert!(report.contains("(default; absent)"), "{report}");
        assert!(
            report.contains(key.display().to_string().as_str()),
            "{report}"
        );

        // After the creating command, status says the database is present —
        // and names a variable-set place by its variable.
        execute(
            Command::Claim {
                label: Some("Main".to_owned()),
            },
            lookup_with(&[("HOME", home.to_str().unwrap())]),
        )
        .await
        .unwrap();
        let standing = crate::connect::database_standing(
            &places_with(&[
                ("HOME", home.to_str().unwrap()),
                ("IAAM_DATABASE", database.to_str().unwrap()),
            ])
            .database,
        );
        let report = status_report(
            &places_with(&[
                ("HOME", home.to_str().unwrap()),
                ("IAAM_DATABASE", database.to_str().unwrap()),
            ]),
            &standing,
        );
        assert!(report.contains("(IAAM_DATABASE; present)"), "{report}");
        assert!(report.contains("broker requests: off"), "{report}");
        assert!(report.contains("connected brokers: none"), "{report}");
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// A no-`HOME` deployment names only `IAAM_DATABASE`. `broker off` and
    /// `broker key rotate` use the database alone — the rotate's two keys
    /// are its own arguments — so the key place is nobody's question here,
    /// and neither command may refuse for a key place it never reads.
    #[tokio::test]
    async fn broker_off_and_key_rotate_need_no_key_place() {
        let database = std::env::temp_dir().join(format!(
            "iaam-bootstrap-off-no-key-place-{}.sqlite",
            uuid::Uuid::new_v4()
        ));
        let values = [("IAAM_DATABASE", database.to_str().unwrap())];
        let lookup = lookup_with(&values);
        execute(
            Command::Claim {
                label: Some("Main".to_owned()),
            },
            lookup,
        )
        .await
        .expect("claim creates the instance");

        execute(
            Command::Broker {
                command: BrokerCommand::Off,
            },
            lookup_with(&[("IAAM_DATABASE", database.to_str().unwrap())]),
        )
        .await
        .expect("broker off needs only the database place");

        let directory = std::env::temp_dir().join(format!(
            "iaam-bootstrap-rotate-keys-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let old = directory.join("old.key");
        let new = directory.join("new.key");
        Key::create_at(&old).unwrap();
        Key::create_at(&new).unwrap();
        execute(
            Command::Broker {
                command: BrokerCommand::Key {
                    command: BrokerKeyCommand::Rotate {
                        old: old.clone(),
                        new: new.clone(),
                    },
                },
            },
            lookup_with(&[("IAAM_DATABASE", database.to_str().unwrap())]),
        )
        .await
        .expect("rotate needs only the database place and its two key files");

        let store = iaam_store::SqliteStore::open_existing(&database).unwrap();
        assert!(!store.broker_egress().unwrap().enabled, "the switch is off");
        std::fs::remove_file(&database).unwrap();
        std::fs::remove_dir_all(&directory).unwrap();
    }

    /// The documented container invocation: an explicit database and no
    /// home directory. `claim` never needs the key, so the key place is
    /// nobody's question here.
    #[tokio::test]
    async fn claim_with_an_explicit_database_and_no_key_place_claims() {
        let database = std::env::temp_dir().join(format!(
            "iaam-bootstrap-claim-no-key-place-{}.sqlite",
            uuid::Uuid::new_v4()
        ));

        execute(
            Command::Claim {
                label: Some("Main".to_owned()),
            },
            lookup_with(&[("IAAM_DATABASE", database.to_str().unwrap())]),
        )
        .await
        .unwrap();

        assert!(database.is_file(), "claim created the database");
        std::fs::remove_file(database).unwrap();
    }

    #[tokio::test]
    async fn token_and_bundle_commands_do_not_ask_for_the_key_place() {
        for command in [
            Command::Token {
                command: TokenCommand::List,
            },
            Command::Bundle {
                command: BundleCommand::Export {
                    output: std::env::temp_dir()
                        .join(format!("iaam-export-{}.json", uuid::Uuid::new_v4())),
                },
            },
        ] {
            let database = std::env::temp_dir().join(format!(
                "iaam-bootstrap-no-key-place-{}.sqlite",
                uuid::Uuid::new_v4()
            ));
            let error = execute(
                command,
                lookup_with(&[("IAAM_DATABASE", database.to_str().unwrap())]),
            )
            .await
            .unwrap_err();

            let text = format_error_chain(error.as_ref());
            assert!(text.contains("no database at"), "{text}");
            assert!(
                !text.contains("no place for the broker key file"),
                "the command asked for the key place it never needs: {text}"
            );
            assert!(!database.exists());
        }
    }

    #[test]
    fn status_says_why_the_key_has_no_place() {
        let places = places_with(&[("IAAM_DATABASE", "/var/lib/iaam/iaam.db")]);
        let standing = crate::connect::database_standing(&places.database);
        let report = status_report(&places, &standing);

        assert!(
            report.contains("database: /var/lib/iaam/iaam.db (IAAM_DATABASE; absent)"),
            "{report}"
        );
        assert!(
            report.contains("broker key: no place for the broker key file"),
            "{report}"
        );
        assert!(report.contains("IAAM_BROKER_KEY_FILE"), "{report}");
        assert!(report.contains("XDG_CONFIG_HOME"), "{report}");
    }

    #[tokio::test]
    async fn the_status_arm_answers_for_a_claimed_instance() {
        let home = temp_home("status-arm");
        let home_str = home.to_str().unwrap();

        execute(
            Command::Claim {
                label: Some("Main".to_owned()),
            },
            lookup_with(&[("HOME", home_str)]),
        )
        .await
        .expect("claim creates the instance");

        execute(Command::Status, lookup_with(&[("HOME", home_str)]))
            .await
            .expect("status runs against the claimed instance");

        std::fs::remove_dir_all(&home).unwrap();
    }

    #[tokio::test]
    async fn the_token_arms_issue_list_and_revoke_end_to_end() {
        use iaam_app::ports::{SoleOwner, TokenAdmin};

        let home = temp_home("token-arms");
        let home_str = home.to_str().unwrap();

        execute(
            Command::Claim {
                label: Some("Main".to_owned()),
            },
            lookup_with(&[("HOME", home_str)]),
        )
        .await
        .expect("claim creates the instance");
        execute(
            Command::Token {
                command: TokenCommand::Issue {
                    scope: TokenScopeArg::Agent,
                    label: Some("ci-agent".to_owned()),
                },
            },
            lookup_with(&[("HOME", home_str)]),
        )
        .await
        .expect("issue runs for the sole owner");
        execute(
            Command::Token {
                command: TokenCommand::List,
            },
            lookup_with(&[("HOME", home_str)]),
        )
        .await
        .expect("list runs");
        execute(
            Command::Token {
                command: TokenCommand::Revoke {
                    target: "ci-agent".to_owned(),
                },
            },
            lookup_with(&[("HOME", home_str)]),
        )
        .await
        .expect("revoke by the issued label runs");

        let admin = SqliteAdapter::new(
            iaam_store::SqliteStore::open_existing(&home.join(".local/share/iaam/iaam.db"))
                .unwrap(),
        );
        let owner = match admin.sole_owner().await.unwrap() {
            SoleOwner::Single(owner) => owner,
            other => panic!("a claimed instance has one owner: {other:?}"),
        };
        let issued = admin
            .list_tokens(owner)
            .await
            .unwrap()
            .into_iter()
            .find(|token| token.label == "ci-agent")
            .expect("the issued token is listed");
        assert!(
            issued.revoked_at.is_some(),
            "the revoke arm revoked the token"
        );
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[tokio::test]
    async fn the_bundle_import_arm_reads_what_export_wrote() {
        let home = temp_home("bundle-arms");
        let home_str = home.to_str().unwrap();
        let archive = home.join("instance.bundle.json");

        execute(
            Command::Claim {
                label: Some("Main".to_owned()),
            },
            lookup_with(&[("HOME", home_str)]),
        )
        .await
        .expect("claim creates the instance");
        execute(
            Command::Bundle {
                command: BundleCommand::Export {
                    output: archive.clone(),
                },
            },
            lookup_with(&[("HOME", home_str)]),
        )
        .await
        .expect("export writes the archive");
        assert!(archive.is_file(), "the archive was written");

        // A second claimed instance takes the archive in: the arm opens its
        // own database and imports there.
        let other = temp_home("bundle-arms-target");
        execute(
            Command::Claim {
                label: Some("Main".to_owned()),
            },
            lookup_with(&[("HOME", other.to_str().unwrap())]),
        )
        .await
        .expect("claim creates the target instance");
        execute(
            Command::Bundle {
                command: BundleCommand::Import {
                    input: archive,
                    merge: true,
                },
            },
            lookup_with(&[("HOME", other.to_str().unwrap())]),
        )
        .await
        .expect("import reads what export wrote");

        std::fs::remove_dir_all(&home).unwrap();
        std::fs::remove_dir_all(&other).unwrap();
    }

    #[test]
    fn serve_takes_the_key_only_where_a_place_promises_one() {
        let home = temp_home("serve-key");
        let existing = home.join("broker.key");
        Key::create_at(&existing).unwrap();

        let missing_at_default = broker_key_for_serve(&Place {
            path: home.join("absent.key"),
            source: PlaceSource::Default,
        })
        .unwrap();
        assert!(
            missing_at_default.is_none(),
            "a default place may hold no key: serve starts without encryption"
        );

        let present_at_default = broker_key_for_serve(&Place {
            path: existing.clone(),
            source: PlaceSource::Default,
        })
        .unwrap();
        assert!(present_at_default.is_some(), "a default key is read");

        let named = broker_key_for_serve(&Place {
            path: existing,
            source: PlaceSource::Variable,
        })
        .unwrap();
        assert!(named.is_some(), "a named key is read");

        let error = broker_key_for_serve(&Place {
            path: home.join("absent.key"),
            source: PlaceSource::Variable,
        })
        .expect_err("a named key place is a promise, not a hope");
        let text = format_error_chain(error.as_ref());
        assert!(text.contains("absent.key"), "{text}");

        std::fs::remove_dir_all(&home).unwrap();
    }
}
