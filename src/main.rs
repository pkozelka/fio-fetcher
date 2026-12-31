//! fio-fetcher: CLI tool for fetching FIO Banka transactions and storing them locally or in Google Sheets.

mod daily;
use anyhow::Result;
use chrono::NaiveDate;
use clap::{Parser, Subcommand};
use std::path::PathBuf;

use fio_fetcher::{archive, client, fetcher, storage};

use client::api::FioApiClient;
use storage::TransactionStorage;

/// CLI tool for fetching FIO Banka transactions.
#[derive(Parser)]
#[command(name = "fio-fetcher")]
#[command(
    version,
    about = "Archive Fio transactions and prepare domestic payments for bank approval"
)]
struct Cli {
    /// Increase verbosity (-v for info, -vv for debug)
    #[arg(short = 'v', long = "verbose", global = true, action = clap::ArgAction::Count)]
    verbose: u8,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
enum Commands {
    /// Submit one CZK payment for signature. Use --dry for preview.
    #[command(name = "payment", visible_alias = "payments")]
    Payments(archive::Payments),
    /// Submit one CZK order or a batch from JSON for signature. Use --dry for preview.
    PaymentJson(archive::PaymentJson),
    /// Sync a named profile and then archive statements using daily.toml.
    Daily(daily::Daily),
    /// Archive one confirmed monthly PDF per Prague day.
    Statements(archive::Statements),
    /// Resume private transaction history, replaying recent dates.
    Sync(archive::SyncArgs),
    /// Import a private Internetbanking CSV with provenance.
    ImportCsv(archive::Import),
    /// Upgrade an existing private archive offline.
    Migrate(archive::Location),
    /// Atomically regenerate private transaction JSONL offline.
    ExportJsonl(archive::Location),
    /// Audit monthly PDF and movement evidence offline, without changing the archive.
    Coverage(archive::Coverage),
    /// Show local coverage and freshness without contacting Fio.
    Status(archive::Location),
    /// Check local archive integrity, freshness and credential accessibility offline.
    Doctor(archive::DiagnosticArgs),
    /// Fetch transactions for a specific account
    FetchAccount {
        /// Account ID to fetch (e.g. "2301234567")
        account_id: String,

        /// FIO API token (or read from config / FIO_TOKEN env var)
        #[arg(long, env = "FIO_TOKEN", hide_env_values = true)]
        token: Option<String>,

        /// Start date (YYYY-MM-DD). Auto-resumes from last known date if omitted.
        #[arg(long, env = "FIO_FROM_DATE")]
        from_date: Option<String>,

        /// End date (YYYY-MM-DD). Defaults to today.
        #[arg(long, env = "FIO_TO_DATE")]
        to_date: Option<String>,

        /// Max transactions to process (0 = unlimited)
        #[arg(long, default_value = "0")]
        limit: u32,

        /// Storage backend: filesystem or gdrive
        #[arg(long, env = "FIO_STORAGE", default_value = "filesystem")]
        storage: String,

        /// Local storage directory for filesystem backend
        #[arg(long, env = "FIO_MESSAGE_DIR")]
        message_dir: Option<String>,

        /// Path to Google service account credentials JSON (for gdrive backend)
        #[arg(long, env = "FIO_GDRIVE_CREDENTIALS")]
        gdrive_credentials: Option<String>,

        /// Google Drive folder spec (path, id:..., or drive:...)
        #[arg(long, env = "FIO_GDRIVE_FOLDER")]
        gdrive_folder: Option<String>,

        /// Domain-wide delegation user for Google service account
        #[arg(long, env = "FIO_GDRIVE_IMPERSONATE")]
        gdrive_impersonate: Option<String>,

        /// Output results as JSON
        #[arg(long)]
        json: bool,
    },

    /// List configured accounts from config file
    ListAccounts,
}

/// Account entry in the config file.
#[derive(Debug, serde::Deserialize)]
struct AccountConfig {
    #[serde(default)]
    name: String,
    account_id: String,
    token: String,
}

/// Top-level config file structure.
#[derive(Debug, serde::Deserialize)]
struct Config {
    #[serde(default)]
    accounts: Vec<AccountConfig>,
}

fn load_config() -> Result<Config> {
    let config_dir = dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("fio-fetcher");
    let config_path = config_dir.join("config.toml");

    if !config_path.exists() {
        return Ok(Config {
            accounts: Vec::new(),
        });
    }

    let content = std::fs::read_to_string(&config_path)?;
    let config: Config =
        toml::from_str(&content).map_err(|_| anyhow::anyhow!("Invalid Fio config"))?;
    Ok(config)
}

fn find_token_for_account(
    config: &Config,
    account_id: &str,
    cli_token: Option<String>,
) -> Result<String> {
    if let Some(token) = cli_token {
        return Ok(token);
    }

    // Search in config by account_id or name
    for account in &config.accounts {
        if account.account_id == account_id || account.name == account_id {
            return Ok(account.token.clone());
        }
    }

    anyhow::bail!(
        "No token found for account '{}'. Set FIO_TOKEN env var, pass --token, or configure in ~/.config/fio-fetcher/config.toml",
        account_id
    )
}

fn create_storage(
    backend: &str,
    account_id: &str,
    message_dir: Option<&str>,
    _gdrive_credentials: Option<&str>,
    _gdrive_folder: Option<&str>,
    _gdrive_impersonate: Option<&str>,
) -> Result<Box<dyn TransactionStorage>> {
    match backend {
        "filesystem" => {
            let base_dir = match message_dir {
                Some(dir) => PathBuf::from(dir),
                None => dirs::data_local_dir()
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join("fio-fetcher"),
            };
            Ok(Box::new(storage::FilesystemStorage::new(
                base_dir, account_id,
            )))
        }
        #[cfg(feature = "gdrive")]
        "gdrive" | "gdrive-sheets" => {
            let credentials_path = _gdrive_credentials.ok_or_else(|| {
                anyhow::anyhow!("--gdrive-credentials required for gdrive storage")
            })?;
            let folder_name = _gdrive_folder
                .ok_or_else(|| anyhow::anyhow!("--gdrive-folder required for gdrive storage"))?;
            let spreadsheet_name = format!("FIO Account {}", account_id);

            let storage = storage::GDriveStorage::new(
                PathBuf::from(credentials_path).as_path(),
                folder_name,
                &spreadsheet_name,
                account_id,
                Some(account_id),
                None,
                _gdrive_impersonate,
            )?;

            Ok(Box::new(storage))
        }
        #[cfg(not(feature = "gdrive"))]
        "gdrive" | "gdrive-sheets" => {
            anyhow::bail!(
                "Google Drive storage requires the 'gdrive' feature. Rebuild with --features gdrive"
            );
        }
        other => {
            anyhow::bail!(
                "Unknown storage backend: '{}'. Use 'filesystem' or 'gdrive'",
                other
            );
        }
    }
}

fn init_logging(verbose: u8) {
    let level = match verbose {
        0 => log::LevelFilter::Warn,
        1 => log::LevelFilter::Info,
        _ => log::LevelFilter::Debug,
    };

    env_logger::Builder::new()
        .filter_level(log::LevelFilter::Off)
        .filter_module("fio_fetcher", level)
        .format_timestamp_secs()
        .init();
}

fn parse_date(s: &str) -> Result<NaiveDate> {
    NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .map_err(|e| anyhow::anyhow!("Invalid date '{}': {}. Use YYYY-MM-DD format.", s, e))
}

fn main() -> Result<()> {
    run().map_err(|error| {
        // SQLite diagnostics (including trigger messages) and decoder errors
        // can contain bank fields. Never print their source chains.
        if error.is::<rusqlite::Error>() || error.is::<rusqlite::types::FromSqlError>() {
            anyhow::anyhow!("Archive database operation failed")
        } else if error.is::<serde_json::Error>() {
            anyhow::anyhow!("Invalid archived JSON")
        } else if error.is::<reqwest::Error>() {
            anyhow::anyhow!("Network request failed")
        } else {
            error
        }
    })
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    init_logging(cli.verbose);

    match cli.command {
        Commands::Payments(a) => a.run()?,
        Commands::PaymentJson(a) => a.run()?,
        Commands::Daily(a) => a.run()?,
        Commands::Statements(a) => a.run()?,
        Commands::Sync(a) => {
            if !a.run()? {
                std::process::exit(4)
            }
        }
        Commands::ImportCsv(a) => a.run()?,
        Commands::Migrate(a) => {
            a.resolve()?.local.existing()?;
        }
        Commands::ExportJsonl(a) => {
            let local = a.resolve()?.local;
            local.export(&local.existing()?.db)?;
        }
        Commands::Coverage(a) => a.run()?,
        Commands::Status(a) => a.status()?,
        Commands::Doctor(a) => a.run()?,
        Commands::FetchAccount {
            account_id,
            token,
            from_date,
            to_date,
            limit,
            storage,
            message_dir,
            gdrive_credentials,
            gdrive_folder,
            gdrive_impersonate,
            json,
        } => {
            let config = load_config()?;
            let account_id = config
                .accounts
                .iter()
                .find(|a| a.name == account_id)
                .map(|a| a.account_id.clone())
                .unwrap_or(account_id);
            anyhow::ensure!(
                !account_id.is_empty()
                    && account_id.len() <= 10
                    && account_id.bytes().all(|x| x.is_ascii_digit()),
                "Invalid Fio account number"
            );
            let token = find_token_for_account(&config, &account_id, token)?;

            let to = match &to_date {
                Some(s) => parse_date(s)?,
                None => chrono::Local::now().date_naive(),
            };

            let client = FioApiClient::new(&token);

            // Determine from_date: explicit > auto-resume from storage
            let from = match &from_date {
                Some(s) if s != "auto" => parse_date(s)?,
                _ => {
                    let storage = create_storage(
                        &storage,
                        &account_id,
                        message_dir.as_deref(),
                        gdrive_credentials.as_deref(),
                        gdrive_folder.as_deref(),
                        gdrive_impersonate.as_deref(),
                    )?;
                    match storage.get_latest_transaction_date()? {
                        Some(date) => {
                            log::info!("Auto-resuming from last known date: {}", date);
                            date
                        }
                        None => {
                            let default_from = to - chrono::Duration::days(30);
                            log::info!(
                                "No previous transactions found, defaulting to {} (30 days ago)",
                                default_from
                            );
                            default_from
                        }
                    }
                }
            };

            let mut storage = create_storage(
                &storage,
                &account_id,
                message_dir.as_deref(),
                gdrive_credentials.as_deref(),
                gdrive_folder.as_deref(),
                gdrive_impersonate.as_deref(),
            )?;

            let results = fetcher::fetch_transactions(
                &client,
                storage.as_mut(),
                &from,
                &to,
                &account_id,
                limit,
                json,
            )?;

            let stored = results
                .iter()
                .filter(|r| matches!(r.status, fetcher::FetchStatus::Stored))
                .count();
            let skipped = results
                .iter()
                .filter(|r| matches!(r.status, fetcher::FetchStatus::Skipped))
                .count();
            let failed = results
                .iter()
                .filter(|r| matches!(r.status, fetcher::FetchStatus::Failed(_)))
                .count();

            log::info!(
                "Done: {} stored, {} skipped, {} failed",
                stored,
                skipped,
                failed
            );
            anyhow::ensure!(failed == 0, "One or more transactions could not be stored");
        }
        Commands::ListAccounts => {
            let config = load_config()?;
            if config.accounts.is_empty() {
                println!("No accounts configured.");
                println!();
                println!("Add accounts to ~/.config/fio-fetcher/config.toml:");
                println!();
                println!("[[accounts]]");
                println!("name = \"my-account\"");
                println!("account_id = \"1234567890\"");
                println!("token = \"<private token>\"");
            } else {
                println!("Configured FIO accounts:");
                println!();
                for account in &config.accounts {
                    println!("  {}", account.name);
                }
            }
        }
    }

    Ok(())
}
