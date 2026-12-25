use config::{Config, ConfigError, Environment, File};
use serde::Deserialize;
use std::env;
use std::path::{Path, PathBuf};
use url::Url;
use uuid::Uuid;

/// Stores settings read from config files.
#[derive(Debug, Deserialize, Clone)]
#[allow(unused)]
pub struct Settings {
    /// Full app title shown in navbar
    pub app_title: String,
    /// Publicly accessible URL of this instance
    pub instance_url: String,
    /// How long should a project be kept in memory after it was last accessed in seconds
    pub project_cache_time: u64,
    /// Where should the app store the data
    pub data_path: String,
    /// PostgreSQL connection string (e.g. postgresql://user@host:5432/db)
    pub database_url: String,
    /// Max connections to postgresql db
    pub database_max_connections: u32,
    /// How long should the app wait for a file lock in ms
    pub file_lock_timeout: u64,
    pub backup_to_file_interval: u64,
    pub max_connections_to_rendering_server: u64,
    pub max_import_threads: u64,
    pub max_external_rendering_jobs: u64,
    /// Seconds a finished external rendering job's results stay downloadable before the job and
    /// its result files are removed.
    pub external_rendering_result_validity: u64,
    /// Seconds a rendering may take from the moment its request is sent to a rendering server
    /// until the result arrived (including template transfer and the server's own queue) before
    /// it is aborted. 0 disables the timeout.
    pub rendering_server_timeout: u64,
    /// Seconds connecting to a single rendering server may take before the next one is tried.
    /// 0 disables the timeout.
    pub rendering_server_connect_timeout: u64,
    /// Seconds preparing a project for rendering (before it is sent to a rendering server) may
    /// take before it is aborted. 0 disables the timeout.
    pub rendering_preprocessing_timeout: u64,
    /// Seconds an import job may take before it is aborted. 0 disables the timeout.
    pub import_timeout: u64,
    pub zotero_translation_server: String,
    pub export_servers: Vec<ExportServer>,
    pub ca_cert_path: String,
    pub client_cert_path: String,
    pub client_key_path: String,
    pub revocation_list_path: String,
    pub version: String,
    /// How many failed login attempts within `lockout_window_minutes` trigger a lockout.
    pub max_login_attempts: i64,
    /// Rolling window (in minutes) used both to count recent failed login attempts and to
    /// lock the account.
    pub lockout_window_minutes: i64,
    /// Whether anyone may create an account via `/register`. Registering through a team
    /// invitation is always possible, regardless of this setting.
    pub public_registration: bool,
    /// Connection string for smtp server
    pub smtp_connection_url: String,
    /// From Adress used for outgoing mails
    pub mail_from_address: String,
    /// SMTP minimum number of idle connections
    pub smtp_pool_min_idle: u32,
    /// SMTP maximum number of pooled connections
    pub smtp_pool_max_size: u32,
    /// SMTP connection idle timeout in seconds
    pub smtp_pool_idle_timeout: u64,
    /// Maximum number of times a failed mail job is retried before it is dropped
    pub mail_max_retries: u8,
    /// Base delay in seconds before the first retry attempt, multiplied by the retry attempt number for each subsequent retry
    pub mail_base_retry_delay_seconds: u64,
    /// Hours an email verification link stays valid.
    pub email_verification_validity_hours: i64,
    /// Minutes that must pass before another verification mail is sent to the same account.
    pub email_verification_resend_cooldown_minutes: i64,
    /// Minimum number of characters for a new password.
    pub min_password_length: usize,
    /// Seconds a request to the zotero translation server may take before it is aborted.
    pub zotero_translation_timeout: u64,
    /// Seconds downloading a single media file during import may take before it is aborted.
    pub import_media_download_timeout: u64,
    /// Seconds a push to or pull from the git remote of a template may take.
    pub git_remote_timeout: u64,
    /// Maximum size in MB of what is fetched from the git remote of a template, and of the
    /// files taken from it.
    pub git_remote_max_size_mb: u64,
    /// Hosts (names or IP addresses, exactly as in the remote URL) that template git remotes may
    /// be on although they resolve to private or local addresses, e.g. an intranet git server.
    /// Empty by default, so users can't point the server at internal hosts. There is deliberately
    /// no way to allow all private hosts.
    pub git_remote_allowed_private_hosts: Vec<String>,
    /// At most this many files and folders are taken from the git remote of a template.
    pub git_remote_max_entries: usize,
    /// Directories nested deeper than this aren't taken from the git remote of a template.
    pub git_remote_max_depth: usize,
    /// Maximum size in KB of the metadata file (`template.json`) taken from the git remote of a
    /// template.
    pub git_remote_max_metadata_kb: usize,
    /// Name of the fixed identity all template commits are made with. Never a user's: the
    /// repositories are pushed to external remotes.
    pub git_author_name: String,
    /// E-mail address of the fixed identity all template commits are made with.
    pub git_author_email: String,
    /// How many seconds older than a commit a file's timestamps must be for its hash to be
    /// cached: a file rewritten within the file system's timestamp granularity keeps its
    /// timestamps, so a younger one could change later without its stat showing it.
    pub git_racy_window_seconds: u64,
    /// Seconds after a change of a template before it is auto-pushed; further changes within
    /// that time are pushed together.
    pub git_auto_push_delay: u64,
}

#[derive(Debug, Deserialize, Clone)]
pub struct ExportServer {
    pub hostname: String,
    pub port: u32,
    pub domain_name: String,
}

impl Settings {
    pub fn builder() -> Result<Self, ConfigError> {
        let run_mode = env::var("RUN_MODE").unwrap_or_else(|_| "development".into());
        // Read version String from version.txt
        let version = env!("CARGO_PKG_VERSION");

        let s = Config::builder()
            .add_source(File::with_name("config/default"))
            .add_source(File::with_name(&format!("config/{}", run_mode)).required(false))
            .add_source(File::with_name("config/local").required(false))
            .add_source(Environment::with_prefix("app"))
            .set_override("version", version)?
            .build()?;

        let mut settings: Settings = s.try_deserialize()?;

        // Check if instance url is valid and remove trailing slashes, so that paths can be
        // appended with a plain `format!("{}/path", ...)`.
        settings.instance_url = settings.instance_url.trim_end_matches('/').to_string();
        if let Err(e) = settings.instance_url.parse::<Url>() {
            error!("Invalid instance url: {}", e);
            panic!("Invalid instance url: {}", e);
        }

        Ok(settings)
    }

    /// Directory all template directories are in.
    pub fn templates_dir(&self) -> PathBuf {
        Path::new(&self.data_path).join("templates")
    }

    /// Directory all template repositories are in.
    pub fn template_git_root(&self) -> PathBuf {
        Path::new(&self.data_path).join("template-git")
    }

    /// Directory of a template, the working tree of its git repository.
    pub fn template_dir(&self, template_id: Uuid) -> PathBuf {
        self.templates_dir().join(template_id.to_string())
    }

    /// Where the git repository of a template lives, outside of its [`Self::template_dir`].
    pub fn template_git_dir(&self, template_id: Uuid) -> PathBuf {
        self.template_git_root().join(format!("{template_id}.git"))
    }

    /// Directory of the files uploaded to a project, each stored under its id
    pub fn project_uploads_dir(&self, project_id: Uuid) -> PathBuf {
        PathBuf::from(&self.data_path)
            .join("projects")
            .join(project_id.to_string())
            .join("uploads")
    }

    pub fn get_instance_url(&self) -> Url {
        self.instance_url.parse().expect("Instance URL is invalid!")
    }
}
