//! Non-secret settings for the private archive commands (not the older fetch-account config).
use super::*;
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(clap::Args)]
pub struct Location {
    /// Account number for explicit operation.
    #[arg(long, requires = "data_dir", conflicts_with = "profile")]
    account: Option<String>,
    /// Private archive directory for explicit operation.
    #[arg(long, requires = "account")]
    data_dir: Option<PathBuf>,
    /// Named archive account in archive.toml.
    #[arg(long, required_unless_present = "account")]
    profile: Option<String>,
    /// Override the named-account TOML path.
    #[arg(long, requires = "profile")]
    config: Option<PathBuf>,
}

pub struct Resolved {
    pub local: Local,
    pub token_file: Option<PathBuf>,
    pub pdf_dir: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    accounts: BTreeMap<String, Account>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Account {
    account_id: String,
    data_dir: PathBuf,
    token_file: Option<PathBuf>,
    pdf_dir: Option<PathBuf>,
}

impl Location {
    pub(super) fn payment_settings(&self) -> Result<(&str, PathBuf)> {
        let name = self
            .profile
            .as_deref()
            .context("Submission requires a named profile")?;
        Ok((name, self.config_path()?.with_file_name("payments.toml")))
    }
    fn config_path(&self) -> Result<PathBuf> {
        let path = self
            .config
            .clone()
            .or_else(|| dirs::config_dir().map(|d| d.join("fio-fetcher/archive.toml")))
            .context("Archive configuration directory unavailable; specify --config")?;
        std::path::absolute(path).context("Invalid archive configuration path")
    }

    pub fn resolve(&self) -> Result<Resolved> {
        if let Some(name) = &self.profile {
            let path = self.config_path()?;
            reject_symlink_components(&path).context("Archive configuration is inaccessible")?;
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&path)
                .context("Cannot open archive configuration")?;
            let meta = file.metadata()?;
            ensure!(
                meta.is_file() && private(&meta) && meta.nlink() == 1,
                "Archive configuration must be an owner-only regular file (chmod 600)"
            );
            let raw = bank::read_limited(file, 64 * 1024)?;
            let raw =
                std::str::from_utf8(&raw).context("Invalid archive configuration encoding")?;
            let settings: Settings = toml::from_str(raw)
                .map_err(|_| anyhow::anyhow!("Invalid archive configuration"))?;
            let selected = settings
                .accounts
                .get(name)
                .context("Unknown archive account profile")?;
            let parent = path
                .parent()
                .context("Invalid archive configuration path")?;
            let resolve = |p: &Path| -> Result<PathBuf> {
                ensure!(
                    !p.as_os_str().is_empty(),
                    "Empty archive configuration path"
                );
                Ok(parent.join(p))
            };
            return Ok(Resolved {
                local: Local {
                    account: selected.account_id.clone(),
                    data_dir: resolve(&selected.data_dir)?,
                },
                token_file: selected.token_file.as_deref().map(resolve).transpose()?,
                pdf_dir: selected.pdf_dir.as_deref().map(resolve).transpose()?,
            });
        }
        Ok(Resolved {
            local: Local {
                account: self
                    .account
                    .clone()
                    .context("Specify --account or --profile")?,
                data_dir: self.data_dir.clone().context("Specify --data-dir")?,
            },
            token_file: None,
            pdf_dir: None,
        })
    }
}
