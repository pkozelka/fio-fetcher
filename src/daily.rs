//! Run sync and statements in order for --profile using private daily.toml settings.
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{
    collections::BTreeMap, fs::OpenOptions, os::unix::fs::OpenOptionsExt, path::PathBuf,
    process::Command,
};

#[derive(clap::Args)]
pub struct Daily {
    #[arg(long)]
    profile: String,
    /// Print the plan without opening logs or starting either command.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Job {
    log: PathBuf,
    #[serde(default)]
    multi_month: bool,
    from_month: Option<String>,
}

impl Daily {
    pub fn run(self) -> Result<()> {
        // SAFETY: this dedicated CLI process only tightens permissions before launching children.
        unsafe {
            libc::umask(0o077);
        }
        let path = dirs::config_dir()
            .context("Missing configuration directory")?
            .join("fio-fetcher/daily.toml");
        use std::os::unix::fs::MetadataExt;
        let check_private = |m: std::fs::Metadata| -> Result<()> {
            ensure!(
                m.is_file()
                    && m.nlink() == 1
                    && m.mode() & 0o077 == 0
                    && m.uid() == unsafe { libc::getuid() },
                "Expected a private file owned by this user"
            );
            Ok(())
        };
        check_private(path.symlink_metadata()?)?;
        let jobs: BTreeMap<String, Job> = toml::from_str(&std::fs::read_to_string(path)?)
            .map_err(|_| anyhow::anyhow!("Invalid daily configuration"))?;
        let name = self.profile.as_str();
        let job = jobs.get(name).context("Unknown daily profile")?;
        ensure!(job.log.is_absolute(), "Expected an absolute log path");
        let sync = vec!["sync", "--profile", name];
        let mut statements = vec!["statements", "--profile", name];
        if job.multi_month {
            statements.push("--multi-month");
        }
        if let Some(month) = &job.from_month {
            statements.extend(["--from-month", month]);
        }
        // Validate both invocations before making any request.
        use clap::Parser;
        for args in [&sync, &statements] {
            crate::Cli::try_parse_from(std::iter::once("fio-fetcher").chain(args.iter().copied()))?;
        }
        if self.dry_run {
            println!(
                "{} && {} >> {}",
                sync.join(" "),
                statements.join(" "),
                job.log.display()
            );
            return Ok(());
        }
        let exe = std::env::current_exe()?;
        let version = exe
            .file_name()
            .and_then(|s| s.to_str())
            .and_then(|s| s.strip_prefix("fio-fetcher-"))
            .unwrap_or(env!("CARGO_PKG_VERSION"));
        let mut log = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&job.log)?;
        check_private(log.metadata()?)?;
        for args in [sync, statements] {
            let status = Command::new(&exe)
                .args(args)
                .stdout(log.try_clone()?)
                .stderr(log.try_clone()?)
                .status()?;
            if !status.success() {
                std::process::exit(status.code().unwrap_or(1));
            }
        }
        use std::io::Write;
        writeln!(
            log,
            "fio-{version}-ok-{}",
            chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
        )?;
        Ok(())
    }
}
