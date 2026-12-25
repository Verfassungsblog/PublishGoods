//! Git remotes of templates: pushing a template's repository (see [`super::git`]) to an external
//! repository, pulling from it, and pushing every change automatically.
//!
//! Authentication is by an SSH deploy key generated per template: its public key is added to the
//! remote repository (on GitHub: Settings → Deploy keys), the private key never leaves the
//! database and the server. Public repositories can also be pulled over anonymous HTTPS. The
//! remote's SSH host key is remembered on first contact, a changed one is refused until the user
//! resets it.
//!
//! The server connects to URLs users enter, so they are checked first: only `ssh://`, scp-like
//! (`git@host:path`) and `https://` URLs, and only to public addresses (unless the host is listed
//! in `git_remote_allowed_private_hosts`). Fetches are limited in size and time.
//!
//! Network operations run without the template's [`git::lock`], so a slow remote doesn't block
//! editing the template; they are serialized per template by a lock of their own. Only applying a
//! pull to the template takes the template lock. A pull never merges: it fast-forwards, or, if
//! the histories diverged and the user asks for it, replaces the template with the remote's state
//! in a merge commit that keeps the local history (so the next push is a fast-forward).

use crate::db::repositories::template_remotes::{
    self, GitLogEntry, Operation, PatchTemplateRemote, TemplateRemote,
};
use crate::db::repositories::{DbError, templates};
use crate::projects::collab::CollabManager;
use crate::settings::Settings;
use crate::templates_editor::git::TemplateFile;
use crate::templates_editor::git::{self, CommitConfig, GitError};
use crate::templates_editor::template::describe_errors;
use crate::utils::api_helpers::{ApiError, ApiErrorType};
use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use git2::cert::Cert;
use git2::{
    AutotagOption, CertificateCheckStatus, Cred, CredentialType, ErrorClass, ErrorCode,
    FetchOptions, ObjectType, Odb, Oid, PushOptions, Reference, RemoteCallbacks, RemoteRedirect,
    Repository, Tree,
};
use log::{error, info, warn};
use sqlx::PgPool;
use std::cell::{Cell, RefCell};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use url::{Host, Url};
use uuid::Uuid;

/// Where the last fetched or pushed state of the remote branch is kept in a template's repository.
const TRACKING_REF: &str = "refs/remotes/origin/tracked";
/// Where a fetch puts the remote branch until it succeeded.
const FETCHING_REF: &str = "refs/remotes/origin/fetching";
/// The commit a push sends, see [`push_to`].
const PUSHING_REF: &str = "refs/remotes/origin/pushing";
/// Prefix of the directories a pull stages the template's new files in, next to the template
/// directories.
const STAGING_PREFIX: &str = ".pull-";
/// Prefix of a template directory a pull replaced, until it is deleted.
const REPLACED_PREFIX: &str = ".replaced-";
/// Prefix of the [`PullJournal`] of a pull, next to the template directories.
const JOURNAL_PREFIX: &str = ".journal-";
/// At most this many of the remote's unusable file names are named in the error.
const MAX_INVALID_NAMES_SHOWN: usize = 5;
/// The SSH user if the URL names none.
const DEFAULT_SSH_USER: &str = "git";

/// What a pull may take from the remote, from the [`Settings`].
#[derive(Clone, Copy, Debug)]
struct PullLimits {
    /// Size of all files.
    max_bytes: usize,
    /// Files and folders.
    max_entries: usize,
    /// Nesting of directories.
    max_depth: usize,
    /// Size of the [`git::METADATA_FILE`].
    max_metadata_bytes: usize,
}

impl PullLimits {
    fn new(settings: &Settings) -> PullLimits {
        PullLimits {
            max_bytes: settings.git_remote_max_size_mb.saturating_mul(1024 * 1024) as usize,
            max_entries: settings.git_remote_max_entries,
            max_depth: settings.git_remote_max_depth,
            max_metadata_bytes: settings.git_remote_max_metadata_kb.saturating_mul(1024),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    Ssh,
    Https,
}

/// A remote URL as accepted by [`parse_url`].
#[derive(Debug, PartialEq, Eq)]
pub struct RemoteUrl {
    pub transport: Transport,
    /// The URL, a scp-like one as the `ssh://` URL it stands for. Its host is normalized
    /// (lowercase, punycode).
    url: Url,
    /// The path of a scp-like URL as entered (relative to the SSH user's home directory, unlike
    /// the path of an `ssh://` URL), `None` for a real URL.
    scp_path: Option<String>,
}

impl RemoteUrl {
    /// SSH user, if the URL names one.
    pub fn user(&self) -> Option<&str> {
        Some(self.url.username()).filter(|user| !user.is_empty())
    }

    /// The host, an IPv6 address without brackets.
    pub fn host(&self) -> String {
        match self.url.host() {
            Some(Host::Domain(domain)) => domain.to_string(),
            Some(Host::Ipv4(ip)) => ip.to_string(),
            Some(Host::Ipv6(ip)) => ip.to_string(),
            None => String::new(),
        }
    }

    /// The host, if it is an IP address.
    fn ip(&self) -> Option<IpAddr> {
        match self.url.host() {
            Some(Host::Ipv4(ip)) => Some(IpAddr::V4(ip)),
            Some(Host::Ipv6(ip)) => Some(IpAddr::V6(ip)),
            _ => None,
        }
    }

    pub fn port(&self) -> u16 {
        self.url.port().unwrap_or(match self.transport {
            Transport::Ssh => 22,
            Transport::Https => 443,
        })
    }

    /// The URL with its host replaced by `ip`, so libgit2 connects to the address
    /// [`check_host`] checked instead of resolving the name again. Safe for SSH, whose host key is
    /// checked by fingerprint, not by name. Keeps the URL's form, see [`RemoteUrl::scp_path`].
    fn pinned(&self, ip: IpAddr) -> String {
        let mut url = self.url.clone();
        // only fails for URLs without a host, which `parse_url` refuses
        let _ = url.set_ip_host(ip);
        let Some(path) = &self.scp_path else {
            return url.to_string();
        };
        let user = self
            .user()
            .map(|user| format!("{user}@"))
            .unwrap_or_default();
        format!("{user}{}:{path}", url.host_str().unwrap_or_default())
    }
}

/// Parses a remote URL as users enter it: `ssh://[user@]host[:port]/path`, the scp-like
/// `[user@]host:path` or `https://host[:port]/path` (pull only, without credentials). Anything
/// else, in particular local paths and `file://`, is refused, with a message for the user.
pub fn parse_url(url: &str) -> Result<RemoteUrl, String> {
    const FORMATS: &str = "Use an SSH URL (git@github.com:owner/repo.git or \
                           ssh://git@host/owner/repo.git) or, for pulling public repositories, an \
                           https:// URL.";
    let invalid = || format!("Invalid repository URL. {FORMATS}");
    let no_repository = || format!("The URL doesn't name a repository. {FORMATS}");
    if url.is_empty()
        || url.len() > 2048
        || url.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(invalid());
    }

    // `Url::parse` alone can't tell the forms apart: it reads `host:path` as a URL with the
    // scheme `host`.
    let (mut parsed, scp_path) = if url.contains("://") {
        let parsed =
            Url::parse(url).map_err(|e| format!("Invalid repository URL ({e}). {FORMATS}"))?;
        if parsed.path().trim_matches('/').is_empty() {
            return Err(no_repository());
        }
        (parsed, None)
    } else {
        // A scp-like URL isn't a URL: it stands for `ssh://[user@]host/path`. A slash before the
        // colon makes it a local path.
        let (authority, path) = url.split_once(':').ok_or_else(invalid)?;
        if authority.contains('/') {
            return Err(invalid());
        }
        if path.is_empty() || path.starts_with('-') {
            return Err(no_repository());
        }
        let parsed = Url::parse(&format!("ssh://{authority}/{path}")).map_err(|_| invalid())?;
        // The path is sent as entered: one the URL would encode or cut off can't be used.
        if parsed.port().is_some() || parsed.path().get(1..) != Some(path) {
            return Err(invalid());
        }
        (parsed, Some(path.to_string()))
    };

    let transport = match parsed.scheme() {
        "ssh" => Transport::Ssh,
        "https" => Transport::Https,
        scheme => return Err(format!("Unsupported URL scheme {scheme:?}. {FORMATS}")),
    };
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(no_repository());
    }
    if parsed.password().is_some()
        || (transport == Transport::Https && !parsed.username().is_empty())
    {
        return Err(
            "The URL must not contain credentials: the template's deploy key is used instead."
                .to_string(),
        );
    }
    let user = parsed.username();
    if user.starts_with('-')
        || !user
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(invalid());
    }
    // The url crate doesn't check the host of an `ssh://` URL like that of an `https://` one:
    // parsing it as a host does, and normalizes it.
    let host = match parsed.host() {
        Some(Host::Domain(domain)) => Host::parse(domain).map_err(|_| invalid())?,
        Some(host) => host.to_owned(),
        None => return Err(format!("The URL has no host. {FORMATS}")),
    };
    // the url crate keeps an IP address in an `ssh://` URL as a name
    match &host {
        Host::Domain(domain) if domain.starts_with('-') => return Err(invalid()),
        Host::Domain(domain) => parsed.set_host(Some(domain)).map_err(|_| invalid())?,
        Host::Ipv4(ip) => parsed.set_ip_host(IpAddr::V4(*ip)).map_err(|_| invalid())?,
        Host::Ipv6(ip) => parsed.set_ip_host(IpAddr::V6(*ip)).map_err(|_| invalid())?,
    }
    Ok(RemoteUrl {
        transport,
        url: parsed,
        scp_path,
    })
}

/// Whether a connection to `ip` stays on the public internet: not loopback, private, link-local,
/// carrier-grade NAT, documentation, multicast, reserved or unspecified.
fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_broadcast()
                || ip.is_documentation()
                || ip.is_unspecified()
                || ip.is_multicast()
                || a == 0
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && (b == 18 || b == 19))
                || a >= 240)
        }
        IpAddr::V6(ip) => {
            if let Some(v4) = ip.to_ipv4_mapped() {
                return is_public(IpAddr::V4(v4));
            }
            let [first, second, ..] = ip.segments();
            // Only global unicast (2000::/3), without the ranges that tunnel to or embed other,
            // possibly internal, addresses (Teredo and the other IETF protocol assignments in
            // 2001::/23, 6to4) or are for documentation. Everything else (NAT64, IPv4-compatible
            // and site-local addresses, ...) isn't public.
            (first & 0xe000) == 0x2000
                && !(first == 0x2001 && second < 0x0200)
                && !(first == 0x2001 && second == 0x0db8)
                && first != 0x2002
                && !(first == 0x3fff && second < 0x1000)
        }
    }
}

/// Whether the host of `url` is listed in `git_remote_allowed_private_hosts`. Only exact hosts
/// are listed, never ranges: allowing all private hosts would let users reach any internal one.
fn is_allowed_private_host(url: &RemoteUrl, settings: &Settings) -> bool {
    let host = url.host();
    let ip = url.ip();
    settings
        .git_remote_allowed_private_hosts
        .iter()
        .any(|allowed| {
            let allowed = allowed.trim().trim_start_matches('[').trim_end_matches(']');
            match (ip, allowed.parse::<IpAddr>()) {
                (Some(ip), Ok(allowed)) => ip == allowed,
                _ => allowed.eq_ignore_ascii_case(&host),
            }
        })
}

/// Checks that the host of `url` only resolves to public addresses, see [`is_public`], and returns
/// the one to connect to (an IPv4 one if there is one). Hosts listed in
/// `git_remote_allowed_private_hosts` may resolve to anything, so they aren't checked (`None`).
/// libgit2 resolves the name again when it connects, so SSH connections are pinned to the
/// returned address, see [`RemoteUrl::pinned`]. HTTPS ones can't be (the certificate is checked
/// against the name): a rebound name only gets as far as a TLS handshake whose certificate check
/// fails, and [`Connection::network_error`] doesn't tell the user how far it got.
async fn check_host(url: &RemoteUrl, settings: &Settings) -> Result<Option<IpAddr>, String> {
    if is_allowed_private_host(url, settings) {
        return Ok(None);
    }
    let host = url.host();
    let addresses: Vec<IpAddr> = match url.ip() {
        Some(ip) => vec![ip],
        None => tokio::net::lookup_host((host.as_str(), url.port()))
            .await
            .map_err(|_| format!("Couldn't resolve the host {host}."))?
            .map(|address| address.ip())
            .collect(),
    };
    if addresses.is_empty() {
        return Err(format!("Couldn't resolve the host {host}."));
    }
    if addresses.iter().any(|&ip| !is_public(ip)) {
        return Err(format!(
            "{host} is not a public host. Only repositories on the internet can be used."
        ));
    }
    Ok(addresses
        .iter()
        .find(|ip| ip.is_ipv4())
        .or(addresses.first())
        .copied())
}

/// Whether `branch` can be used as the remote branch.
fn is_valid_branch(branch: &str) -> bool {
    !branch.starts_with('-') && Reference::is_valid_name(&format!("refs/heads/{branch}"))
}

/// A new ed25519 deploy key for a template, as OpenSSH public and private key.
fn generate_key(template_id: Uuid) -> Result<(String, String), RemoteError> {
    use ssh_key::{Algorithm, LineEnding, PrivateKey, rand_core::OsRng};
    let local = |e: ssh_key::Error| RemoteError::Local(format!("key generation failed: {e}"));
    let mut key = PrivateKey::random(&mut OsRng, Algorithm::Ed25519).map_err(local)?;
    key.set_comment(format!("publishgoods-template-{template_id}"));
    let public = key.public_key().to_openssh().map_err(local)?;
    let private = key.to_openssh(LineEnding::LF).map_err(local)?.to_string();
    Ok((public, private))
}

/// A host key hash the way `ssh-keygen -l` shows it.
fn fingerprint(sha256: &[u8]) -> String {
    format!("SHA256:{}", STANDARD_NO_PAD.encode(sha256))
}

#[derive(Debug)]
pub enum RemoteError {
    /// The template has no remote.
    NoRemote,
    /// Invalid input or configuration; the message is for the user.
    Invalid(String),
    /// The remote couldn't be reached or refused the operation; the message is for the user.
    Remote(String),
    /// The remote's SSH host key isn't the one remembered.
    HostKeyChanged {
        fingerprint: String,
    },
    Db(DbError),
    /// Anything else, logged but not shown.
    Local(String),
}

impl RemoteError {
    /// The message for the user, recorded in the template's git protocol; `None` if they
    /// shouldn't see it there.
    fn user_message(&self) -> Option<String> {
        match self {
            RemoteError::NoRemote | RemoteError::Db(_) => None,
            RemoteError::Invalid(message) | RemoteError::Remote(message) => Some(message.clone()),
            RemoteError::HostKeyChanged { fingerprint } => Some(format!(
                "The SSH host key of the remote changed (it is now {fingerprint}). If the host \
                 really changed its key, reset the remembered host key and try again."
            )),
            RemoteError::Local(_) => Some("Internal error, see the server log.".to_string()),
        }
    }
}

impl From<DbError> for RemoteError {
    fn from(e: DbError) -> Self {
        RemoteError::Db(e)
    }
}
impl From<GitError> for RemoteError {
    fn from(e: GitError) -> Self {
        match e {
            GitError::Db(e) => RemoteError::Db(e),
            e => RemoteError::Local(e.to_string()),
        }
    }
}
impl From<git2::Error> for RemoteError {
    fn from(e: git2::Error) -> Self {
        RemoteError::Local(format!("git error: {e}"))
    }
}
impl From<std::io::Error> for RemoteError {
    fn from(e: std::io::Error) -> Self {
        RemoteError::Local(format!("io error: {e}"))
    }
}
impl From<tokio::task::JoinError> for RemoteError {
    fn from(e: tokio::task::JoinError) -> Self {
        RemoteError::Local(format!("task error: {e}"))
    }
}

impl From<RemoteError> for ApiError {
    fn from(e: RemoteError) -> Self {
        match e {
            RemoteError::NoRemote => {
                ApiErrorType::ResourceNotFound("template remote".to_string()).into()
            }
            RemoteError::Db(e) => e.into(),
            RemoteError::Local(e) => {
                error!("Template remote operation failed: {e}");
                ApiErrorType::InternalServerError.into()
            }
            e @ RemoteError::HostKeyChanged { .. } => {
                ApiErrorType::Conflict(e.user_message().unwrap_or_default()).into()
            }
            RemoteError::Invalid(message) | RemoteError::Remote(message) => {
                ApiErrorType::BadRequest(message).into()
            }
        }
    }
}

/// Everything a network operation needs, owned so it can move into a blocking task.
struct Connection {
    url: String,
    transport: Transport,
    user: String,
    public_key: String,
    private_key: String,
    known_host_key: Option<[u8; 32]>,
    deadline: Instant,
    max_bytes: usize,
}

impl Connection {
    /// `pinned`: the address to connect to, see [`check_host`].
    fn new(
        remote: &TemplateRemote,
        url: &RemoteUrl,
        pinned: Option<IpAddr>,
        settings: &Settings,
    ) -> Connection {
        Connection {
            url: match (url.transport, pinned) {
                (Transport::Ssh, Some(ip)) => url.pinned(ip),
                _ => remote.url.clone(),
            },
            transport: url.transport,
            user: url.user().unwrap_or(DEFAULT_SSH_USER).to_string(),
            public_key: remote.public_key.clone(),
            private_key: remote.private_key.clone(),
            known_host_key: remote
                .host_key_sha256
                .as_deref()
                .and_then(|key| key.try_into().ok()),
            deadline: Instant::now() + Duration::from_secs(settings.git_remote_timeout),
            max_bytes: PullLimits::new(settings).max_bytes,
        }
    }

    fn timed_out(&self) -> bool {
        Instant::now() > self.deadline
    }

    /// Authenticates with the deploy key. libgit2 asks again after every rejected credential, so
    /// it gives up after offering the key once. A refusal fails the operation with a message for
    /// the user, see [`network_error`].
    fn authenticate(
        &self,
        url_user: Option<&str>,
        allowed: CredentialType,
        key_offered: &mut bool,
    ) -> Result<Cred, git2::Error> {
        let user = url_user.unwrap_or(&self.user);
        if self.transport == Transport::Https {
            return Err(user_error(
                ErrorCode::Auth,
                "The repository requires authentication, so it can't be pulled over HTTPS. Use \
                 its SSH URL and the template's deploy key.",
            ));
        }
        if allowed.contains(CredentialType::SSH_KEY) && !*key_offered {
            *key_offered = true;
            return Cred::ssh_key_from_memory(
                user,
                Some(&self.public_key),
                &self.private_key,
                None,
            );
        }
        if allowed.contains(CredentialType::USERNAME) && !*key_offered {
            return Cred::username(user);
        }
        Err(user_error(
            ErrorCode::Auth,
            "The remote refused the template's deploy key.",
        ))
    }

    /// Checks the remote's SSH host key against the remembered one and puts the one it presented
    /// in `presented`. HTTPS certificates are left to libgit2, which checks them against the
    /// system's CAs.
    fn check_host_key(
        &self,
        cert: &Cert,
        presented: &Cell<Option<[u8; 32]>>,
    ) -> Result<CertificateCheckStatus, git2::Error> {
        let Some(host_key) = cert.as_hostkey() else {
            return Ok(CertificateCheckStatus::CertificatePassthrough);
        };
        let Some(&hash) = host_key.hash_sha256() else {
            return Err(user_error(
                ErrorCode::Certificate,
                "The remote's SSH host key couldn't be verified.",
            ));
        };
        presented.set(Some(hash));
        match self.known_host_key {
            // reported as `RemoteError::HostKeyChanged`, see `network_error`
            Some(known) if known != hash => Err(git2::Error::from_str("host key changed")),
            _ => Ok(CertificateCheckStatus::CertificateOk),
        }
    }

    /// The error of a failed network operation. `presented` is the host key the remote
    /// presented, see [`Connection::check_host_key`].
    fn network_error(&self, e: git2::Error, presented: Option<[u8; 32]>) -> RemoteError {
        if let (Some(known), Some(presented)) = (self.known_host_key, presented)
            && known != presented
        {
            return RemoteError::HostKeyChanged {
                fingerprint: fingerprint(&presented),
            };
        }
        // HTTPS connections aren't pinned to the checked address (see `check_host`): a rebound
        // name could make them reach an internal host. Whether that refused the connection, timed
        // out or failed the TLS handshake would tell which internal ports are open, so the user
        // learns none of it. Only past the handshake, with a certificate valid for the host, are
        // the remote's own errors shown.
        if self.transport == Transport::Https
            && (self.timed_out()
                || matches!(
                    e.class(),
                    ErrorClass::Net | ErrorClass::Os | ErrorClass::Ssl | ErrorClass::Ssh
                )
                || e.code() == ErrorCode::Certificate)
        {
            return RemoteError::Remote(
                "Couldn't connect to the remote, or it took too long to respond. Check the URL \
                 and that the host has a valid certificate."
                    .to_string(),
            );
        }
        // a passed deadline explains the failure, whatever libgit2 makes of the aborted operation
        if self.timed_out() {
            return RemoteError::Remote("The remote took too long to respond.".to_string());
        }
        if e.class() == ErrorClass::Callback {
            // A progress callback returned `false`: libgit2 reports that as a generic error.
            // (the deadline is checked above, so it was the size limit)
            if e.code() == ErrorCode::GenericError {
                return RemoteError::Remote(format!(
                    "The repository is larger than the limit of {} MB.",
                    self.max_bytes / (1024 * 1024)
                ));
            }
            // why a callback aborted the operation, see `user_error`
            return RemoteError::Remote(e.message().to_string());
        }
        if e.code() == ErrorCode::Auth {
            return RemoteError::Remote(
                "The remote refused the template's deploy key.".to_string(),
            );
        }
        // libgit2's message is about the remote, e.g. "Repository not found", or the connection
        RemoteError::Remote(format!("The remote operation failed: {}", e.message()))
    }
}

/// An error a callback aborts a network operation with: libgit2 keeps its message, which
/// [`Connection::network_error`] passes on to the user. `code` must not be
/// [`ErrorCode::GenericError`], which stands for an aborting progress callback there.
fn user_error(code: ErrorCode, message: &str) -> git2::Error {
    git2::Error::new(code, ErrorClass::Callback, message)
}

/// Fetches `branch` of the remote into [`TRACKING_REF`]. Returns the fetched commit (`None` if
/// the remote has no such branch) and the remote's host key, if it presented one. Blocking.
fn fetch(
    git_dir: &Path,
    connection: &Connection,
    branch: &str,
) -> Result<(Option<Oid>, Option<[u8; 32]>), RemoteError> {
    let repo = Repository::open(git_dir)?;
    // Fetched into a ref of its own first: a failed fetch must keep what is known about the
    // remote branch, a successful one must not leave a ref of a branch that disappeared.
    let delete_fetching = |repo: &Repository| -> Result<(), git2::Error> {
        match repo.find_reference(FETCHING_REF) {
            Ok(mut reference) => reference.delete(),
            Err(_) => Ok(()),
        }
    };
    delete_fetching(&repo)?;
    let presented = Cell::new(None);
    let mut key_offered = false;
    let mut callbacks = RemoteCallbacks::new();
    callbacks
        .credentials(|_url, url_user, allowed| {
            connection.authenticate(url_user, allowed, &mut key_offered)
        })
        .certificate_check(|cert, _host| connection.check_host_key(cert, &presented))
        .transfer_progress(|progress| {
            progress.received_bytes() <= connection.max_bytes && !connection.timed_out()
        })
        .sideband_progress(|_| !connection.timed_out());
    let mut options = FetchOptions::new();
    options
        .remote_callbacks(callbacks)
        .download_tags(AutotagOption::None)
        // a redirect could lead to a host check_host never saw
        .follow_redirects(RemoteRedirect::None);
    let mut remote = repo.remote_anonymous(&connection.url)?;
    let refspec = format!("+refs/heads/{branch}:{FETCHING_REF}");
    remote
        .fetch(&[&refspec], Some(&mut options), None)
        .map_err(|e| connection.network_error(e, presented.get()))?;
    drop(options);
    let fetched = repo.refname_to_id(FETCHING_REF).ok();
    match fetched {
        Some(oid) => {
            repo.reference(TRACKING_REF, oid, true, "fetch")?;
        }
        None => {
            if let Ok(mut reference) = repo.find_reference(TRACKING_REF) {
                reference.delete()?;
            }
        }
    }
    delete_fetching(&repo)?;
    Ok((fetched, presented.get()))
}

#[derive(Debug, PartialEq, serde::Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PushOutcome {
    Pushed,
    /// The remote refused the push, usually because it has commits the template doesn't.
    Rejected {
        message: String,
    },
}

/// Pushes the local branch to `branch` of the remote (`force`: even if that discards commits
/// there). Returns the outcome and the remote's host key, if it presented one. Blocking.
///
/// The deadline is checked before the upload starts: libgit2 can't abort an upload once it runs,
/// so that is only bounded by the network timeouts set in [`init`].
fn push_to(
    git_dir: &Path,
    connection: &Connection,
    branch: &str,
    force: bool,
) -> Result<(PushOutcome, Option<[u8; 32]>), RemoteError> {
    let repo = Repository::open(git_dir)?;
    // Pushed from a ref of its own: the local branch may move meanwhile (pushes don't hold the
    // template lock), and `TRACKING_REF` must name the commit that was pushed.
    let head = repo.refname_to_id(git::BRANCH_REF)?;
    repo.reference(PUSHING_REF, head, true, "push")?;
    let result = push_ref(&repo, connection, branch, force);
    if let Ok(mut reference) = repo.find_reference(PUSHING_REF)
        && let Err(e) = reference.delete()
    {
        warn!("Couldn't delete {PUSHING_REF} in {git_dir:?}: {e}");
    }
    let (outcome, presented) = result?;
    if outcome == PushOutcome::Pushed {
        repo.reference(TRACKING_REF, head, true, "push")?;
    }
    Ok((outcome, presented))
}

/// Pushes [`PUSHING_REF`], see [`push_to`].
fn push_ref(
    repo: &Repository,
    connection: &Connection,
    branch: &str,
    force: bool,
) -> Result<(PushOutcome, Option<[u8; 32]>), RemoteError> {
    const REJECTED: &str = "The remote has commits that this template doesn't have. Pull them \
                            first, or force the push to overwrite them.";

    let presented = Cell::new(None);
    let rejection = RefCell::new(None);
    let mut key_offered = false;
    let mut callbacks = RemoteCallbacks::new();
    callbacks
        .credentials(|_url, url_user, allowed| {
            connection.authenticate(url_user, allowed, &mut key_offered)
        })
        .certificate_check(|cert, _host| connection.check_host_key(cert, &presented))
        .push_negotiation(|_| {
            if connection.timed_out() {
                Err(user_error(
                    ErrorCode::User,
                    "The remote took too long to respond.",
                ))
            } else {
                Ok(())
            }
        })
        .push_update_reference(|_reference, status| {
            if let Some(status) = status {
                *rejection.borrow_mut() = Some(status.to_string());
            }
            Ok(())
        });
    let mut options = PushOptions::new();
    options
        .remote_callbacks(callbacks)
        .follow_redirects(RemoteRedirect::None);
    let mut remote = repo.remote_anonymous(&connection.url)?;
    let refspec = format!(
        "{}{PUSHING_REF}:refs/heads/{branch}",
        if force { "+" } else { "" },
    );
    let result = remote.push(&[&refspec], Some(&mut options));
    drop(options);
    let outcome = match result {
        Ok(()) => match rejection.into_inner() {
            Some(status) => PushOutcome::Rejected {
                message: format!("The remote refused the push ({status}). {REJECTED}"),
            },
            None => PushOutcome::Pushed,
        },
        Err(e) if e.code() == ErrorCode::NotFastForward => PushOutcome::Rejected {
            message: REJECTED.to_string(),
        },
        Err(e) => return Err(connection.network_error(e, presented.get())),
    };
    Ok((outcome, presented.get()))
}

/// Reads and validates the [`TemplateFile`] in `tree`, `None` if it has none.
fn read_metadata(
    repo: &Repository,
    tree: &Tree,
    max_bytes: usize,
) -> Result<Option<TemplateFile>, RemoteError> {
    let Some(entry) = tree.get_name(git::METADATA_FILE) else {
        return Ok(None);
    };
    if entry.kind() != Some(ObjectType::Blob) {
        return Ok(None);
    }
    let invalid = |reason: String| {
        RemoteError::Invalid(format!(
            "The {} of the remote repository is invalid: {reason}",
            git::METADATA_FILE
        ))
    };
    // the size first: `find_blob` loads the whole blob into memory
    let (size, _) = repo.odb()?.read_header(entry.id())?;
    if size > max_bytes {
        return Err(invalid("it is too large".to_string()));
    }
    let blob = repo.find_blob(entry.id())?;
    let mut metadata: TemplateFile =
        serde_json::from_slice(blob.content()).map_err(|e| invalid(e.to_string()))?;
    if metadata.name.trim().is_empty() {
        return Err(invalid("the template has no name".to_string()));
    }
    for (slug, format) in &mut metadata.export_formats {
        if *slug != format.slug || !super::api::is_valid_name(slug) {
            return Err(invalid(format!("invalid export format slug {slug:?}")));
        }
        for step in &mut format.export_steps {
            step.id.get_or_insert_with(Uuid::new_v4);
        }
    }
    if let Some(layout) = &metadata.layout
        && let Err(errors) = layout.validate()
    {
        return Err(invalid(format!(
            "invalid layout: {}",
            describe_errors(&errors)
        )));
    }
    Ok(Some(metadata))
}

/// What a pull may still write, see [`write_tree`].
struct Budget {
    /// The limits the budget started from, for messages and [`PullLimits::max_depth`].
    limits: PullLimits,
    /// Files and folders.
    entries: usize,
    bytes: usize,
    /// The entries with names the editor can't handle, see [`super::api::is_valid_name`].
    invalid_names: Offenders,
    /// The symlinks and submodules, which templates can't contain.
    unsupported: Offenders,
}

/// Paths of entries a pull can't take (at most [`MAX_INVALID_NAMES_SHOWN`]), and how many there
/// are.
#[derive(Default)]
struct Offenders {
    paths: Vec<String>,
    count: usize,
}

impl Offenders {
    fn add(&mut self, path: String) {
        self.count += 1;
        if self.paths.len() < MAX_INVALID_NAMES_SHOWN {
            self.paths.push(path);
        }
    }

    /// The paths for a message, e.g. `a, b and 3 more`.
    fn list(&self) -> String {
        let more = self.count - self.paths.len();
        if more > 0 {
            format!("{} and {more} more", self.paths.join(", "))
        } else {
            self.paths.join(", ")
        }
    }
}

impl Budget {
    fn new(limits: PullLimits) -> Budget {
        Budget {
            limits,
            entries: limits.max_entries,
            bytes: limits.max_bytes,
            invalid_names: Offenders::default(),
            unsupported: Offenders::default(),
        }
    }

    /// Takes one file or folder from the budget.
    fn take_entry(&mut self) -> Result<(), RemoteError> {
        self.entries = self
            .entries
            .checked_sub(1)
            .ok_or_else(|| self.too_large())?;
        Ok(())
    }

    /// Takes `size` bytes from the budget.
    fn take_bytes(&mut self, size: usize) -> Result<(), RemoteError> {
        self.bytes = self
            .bytes
            .checked_sub(size)
            .ok_or_else(|| self.too_large())?;
        Ok(())
    }

    fn too_large(&self) -> RemoteError {
        RemoteError::Invalid(format!(
            "The remote repository is too large (more than {} files and folders or more than \
             {} MB).",
            self.limits.max_entries,
            self.limits.max_bytes / (1024 * 1024)
        ))
    }
}

/// Writes the files of `tree` into the (existing, empty) directory `dir`, with the same rules as
/// commits (see `git::build_tree`): only regular files and directories, and not
/// [`git::METADATA_FILE`] at the root, which goes to the database instead. Symlinks, submodules
/// and entries with names the editor can't handle are recorded in `budget` instead of written.
/// `prefix` is the path of `tree` in the repository, for messages. Blocking.
fn write_tree(
    repo: &Repository,
    odb: &Odb,
    tree: &Tree,
    dir: &Path,
    prefix: &str,
    depth: usize,
    budget: &mut Budget,
) -> Result<(), RemoteError> {
    if depth > budget.limits.max_depth {
        return Err(RemoteError::Invalid(
            "The remote repository has too deeply nested directories.".to_string(),
        ));
    }
    for entry in tree.iter() {
        // every entry counts, also folders and those that aren't written: a few kB of trees
        // that refer to each other can stand for millions of paths
        budget.take_entry()?;
        let name = entry.name().ok();
        let path_for_message =
            || format!("{prefix}{}", String::from_utf8_lossy(entry.name_bytes()));
        let is_dir = match (entry.kind(), entry.filemode()) {
            (Some(ObjectType::Tree), _) => true,
            (Some(ObjectType::Blob), 0o100644 | 0o100664 | 0o100755) => false,
            // Symlinks and submodules: left out, the commit of the pulled state wouldn't have
            // them, and the next push would delete them in the remote.
            _ => {
                budget.unsupported.add(path_for_message());
                continue;
            }
        };
        if depth == 0 && name == Some(git::METADATA_FILE) {
            continue;
        }
        let Some(name) = name.filter(|name| super::api::is_valid_name(name)) else {
            budget.invalid_names.add(path_for_message());
            continue;
        };
        let path = dir.join(name);
        if is_dir {
            std::fs::create_dir(&path)?;
            let subtree = repo.find_tree(entry.id())?;
            let prefix = format!("{prefix}{name}/");
            write_tree(repo, odb, &subtree, &path, &prefix, depth + 1, budget)?;
            continue;
        }
        // the size first: `find_blob` loads the whole blob into memory
        let (size, _) = odb.read_header(entry.id())?;
        budget.take_bytes(size)?;
        std::fs::write(&path, repo.find_blob(entry.id())?.content())?;
        #[cfg(unix)]
        if entry.filemode() == 0o100755 {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        }
    }
    Ok(())
}

/// Writes the files of `tree` into the new directory `staging`, see [`write_tree`], together with
/// the folders the editor expects (git doesn't track empty ones): `assets` and one per export
/// format in `slugs`. Fails if the tree has symlinks, submodules or names the editor can't
/// handle: left out, they would be deleted in the remote by the next push.
fn stage_tree(
    repo: &Repository,
    tree: &Tree,
    staging: &Path,
    slugs: &[&str],
    limits: PullLimits,
) -> Result<(), RemoteError> {
    std::fs::create_dir_all(staging)?;
    let mut budget = Budget::new(limits);
    write_tree(repo, &repo.odb()?, tree, staging, "", 0, &mut budget)?;
    let mut problems = Vec::new();
    if budget.unsupported.count > 0 {
        problems.push(format!(
            "{} symbolic link(s) or submodule(s), which templates can't contain: {}. Replace \
             them with regular files or folders",
            budget.unsupported.count,
            budget.unsupported.list()
        ));
    }
    if budget.invalid_names.count > 0 {
        problems.push(format!(
            "{} file(s) or folder(s) with names the editor can't handle: {}. Names may only \
             contain letters, digits, '_', '-' and '.'. Rename them",
            budget.invalid_names.count,
            budget.invalid_names.list()
        ));
    }
    if !problems.is_empty() {
        return Err(RemoteError::Invalid(format!(
            "The remote repository has {} in the repository and pull again.",
            problems.join("; and it has ")
        )));
    }
    std::fs::create_dir_all(staging.join("assets"))?;
    for slug in slugs {
        std::fs::create_dir_all(staging.join("formats").join(slug))?;
    }
    Ok(())
}

#[derive(Debug, PartialEq, serde::Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PullOutcome {
    /// The template already has everything the remote has.
    UpToDate,
    /// The template has commits the remote doesn't have, but not the other way round.
    LocalAhead,
    /// The template was fast-forwarded to the remote's state.
    FastForwarded,
    /// The histories diverged, and the template was replaced by the remote's state.
    Replaced,
    /// The histories diverged; nothing was changed. Pull with `replace_local` or force a push.
    Diverged,
}

/// What [`prepare_pull`] decided.
enum PreparedPull {
    /// Nothing to apply.
    Done(PullOutcome),
    /// Make `target` the template's state: its files are in `staging`, its metadata in `metadata`.
    /// `local` is the template's state before.
    Apply {
        outcome: PullOutcome,
        local: Oid,
        target: Oid,
        metadata: Option<TemplateFile>,
        staging: PathBuf,
    },
}

/// Decides how the fetched commit `fetched` is pulled into the template and stages its files in
/// `staging`, see [`stage_tree`]. First commits the template's current state (`snapshot` being
/// its metadata, `current_slugs` its export formats), so nothing that wasn't committed yet is
/// lost. `config`: how commits are made. Blocking; the caller holds the template lock.
#[allow(clippy::too_many_arguments)]
fn prepare_pull(
    workdir: &Path,
    git_dir: &Path,
    snapshot: &str,
    current_slugs: &[String],
    fetched: Oid,
    replace_local: bool,
    staging: PathBuf,
    limits: PullLimits,
    config: &CommitConfig,
) -> Result<PreparedPull, RemoteError> {
    git::commit_template_dir(
        workdir,
        git_dir,
        "Save changes before pull",
        snapshot,
        config,
    )?;
    let repo = Repository::open(git_dir)?;
    let local = repo.refname_to_id(git::BRANCH_REF)?;
    if local == fetched {
        return Ok(PreparedPull::Done(PullOutcome::UpToDate));
    }
    if repo.graph_descendant_of(local, fetched)? {
        return Ok(PreparedPull::Done(PullOutcome::LocalAhead));
    }
    let (outcome, target) =
        if repo.graph_descendant_of(fetched, local)? || is_empty_start(&repo, local)? {
            (PullOutcome::FastForwarded, fetched)
        } else if replace_local {
            // a merge commit with the remote's files: keeps the local history, and the remote's
            // is part of it, so the next push is a fast-forward
            let local_commit = repo.find_commit(local)?;
            let remote_commit = repo.find_commit(fetched)?;
            let signature = config.signature()?;
            let merge = repo.commit(
                None,
                &signature,
                &signature,
                "Replace the template with the state of the remote",
                &remote_commit.tree()?,
                &[&local_commit, &remote_commit],
            )?;
            (PullOutcome::Replaced, merge)
        } else {
            return Ok(PreparedPull::Done(PullOutcome::Diverged));
        };

    let tree = repo.find_commit(target)?.tree()?;
    let metadata = read_metadata(&repo, &tree, limits.max_metadata_bytes)?;
    // without metadata, the database keeps the template's export formats
    let slugs: Vec<&str> = match &metadata {
        Some(metadata) => metadata.export_formats.keys().map(String::as_str).collect(),
        None => current_slugs
            .iter()
            .map(String::as_str)
            .filter(|slug| super::api::is_valid_name(slug))
            .collect(),
    };
    if let Err(e) = stage_tree(&repo, &tree, &staging, &slugs, limits) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(e);
    }
    Ok(PreparedPull::Apply {
        outcome,
        local,
        target,
        metadata,
        staging,
    })
}

/// Whether `commit` is the only commit of a template that has no files (only its metadata), like
/// one just created to pull a repository into: there is nothing to lose, so a pull takes the
/// remote's history as it is instead of reporting diverged histories.
fn is_empty_start(repo: &Repository, commit: Oid) -> Result<bool, git2::Error> {
    let commit = repo.find_commit(commit)?;
    let tree = commit.tree()?;
    Ok(commit.parent_count() == 0
        && tree
            .iter()
            .all(|entry| entry.name() == Ok(git::METADATA_FILE)))
}

/// The name of a temporary directory next to the template directory `workdir`, see
/// [`STAGING_PREFIX`] and [`REPLACED_PREFIX`]: `<prefix><template id>-<random>`, so [`init`] can
/// tell which template it belongs to.
fn temporary_dir(workdir: &Path, prefix: &str) -> PathBuf {
    let template = workdir.file_name().unwrap_or_default().to_string_lossy();
    workdir.with_file_name(format!("{prefix}{template}-{}", Uuid::new_v4()))
}

/// What [`finish_pull`] writes before it changes anything, and the pull deletes once it is
/// recorded or undone: if the process dies in between, [`init`] uses it to tell whether the
/// pull's transaction was committed, and keeps or undoes the pull accordingly.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct PullJournal {
    template_id: Uuid,
    /// The name of the directory the template directory is moved to, see [`REPLACED_PREFIX`].
    replaced: String,
    /// The template's commit before the pull.
    local: String,
    /// The commit the pull points the template's branch at.
    target: String,
    /// The template version the pull's transaction sets, see [`templates::set_version`].
    version: Uuid,
}

impl PullJournal {
    /// Writes the journal to `path`, durably: it must be on disk before the pull changes anything.
    fn write(&self, path: &Path) -> std::io::Result<()> {
        use std::io::Write;
        let mut file = std::fs::File::create_new(path)?;
        file.write_all(&serde_json::to_vec(self)?)?;
        file.sync_all()?;
        // the directory entry too
        #[cfg(unix)]
        if let Some(dir) = path.parent() {
            std::fs::File::open(dir)?.sync_all()?;
        }
        Ok(())
    }
}

/// Deletes the [`PullJournal`] at `path`, once the pull it is about is recorded or undone.
fn remove_journal(path: &Path) {
    if let Err(e) = std::fs::remove_file(path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        error!("Couldn't delete the pull journal {path:?}: {e}");
    }
}

/// Replaces the template directory `workdir` by `staging` and points the local branch at
/// `target`, after writing `journal` to `journal_path`. Returns where the replaced directory was
/// moved (`None` if there was none): it is kept until the pull is recorded, then deleted by
/// [`discard_replaced`] or put back by [`undo_pull`]. On failure, nothing is changed and
/// `staging` and the journal are removed. Blocking; the caller holds the template lock.
fn finish_pull(
    workdir: &Path,
    git_dir: &Path,
    staging: &Path,
    target: Oid,
    journal: &PullJournal,
    journal_path: &Path,
) -> Result<Option<PathBuf>, RemoteError> {
    let result = (|| {
        journal.write(journal_path)?;
        let replaced = workdir.with_file_name(&journal.replaced);
        let replaced = match std::fs::rename(workdir, &replaced) {
            Ok(()) => Some(replaced),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        if let Err(e) = std::fs::rename(staging, workdir) {
            if let Some(replaced) = &replaced {
                let _ = std::fs::rename(replaced, workdir);
            }
            return Err(e.into());
        }
        let moved = Repository::open(git_dir).and_then(|repo| {
            repo.reference(git::BRANCH_REF, target, true, "pull")
                .map(drop)
        });
        if let Err(e) = moved {
            restore_replaced(workdir, replaced.as_deref());
            return Err(e.into());
        }
        Ok(replaced)
    })();
    if result.is_err() {
        let _ = std::fs::remove_dir_all(staging);
        remove_journal(journal_path);
    }
    result
}

/// Puts the template directory `replaced` (see [`finish_pull`]) back in place of `workdir`.
fn restore_replaced(workdir: &Path, replaced: Option<&Path>) {
    if let Err(e) = std::fs::remove_dir_all(workdir)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        error!("Couldn't remove the pulled template directory {workdir:?}: {e}");
    }
    if let Some(replaced) = replaced
        && let Err(e) = std::fs::rename(replaced, workdir)
    {
        error!("Couldn't restore the template directory {workdir:?} from {replaced:?}: {e}");
    }
}

/// Undoes [`finish_pull`]: puts the replaced directory back and the local branch at `local`.
/// Blocking; the caller holds the template lock.
fn undo_pull(workdir: &Path, git_dir: &Path, replaced: Option<&Path>, local: Oid) {
    restore_replaced(workdir, replaced);
    let reset = Repository::open(git_dir).and_then(|repo| {
        repo.reference(git::BRANCH_REF, local, true, "undo pull")
            .map(drop)
    });
    if let Err(e) = reset {
        error!("Couldn't reset the branch of {git_dir:?} after a failed pull: {e}");
    }
}

/// Deletes the directory a recorded pull replaced, see [`finish_pull`].
async fn discard_replaced(replaced: Option<PathBuf>) {
    if let Some(replaced) = replaced
        && let Err(e) = tokio::fs::remove_dir_all(&replaced).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        warn!("Couldn't delete the replaced template directory {replaced:?}: {e}");
    }
}

/// One lock per template for network operations, see the module documentation.
static REMOTE_LOCKS: git::KeyedLocks = git::KeyedLocks::new();

/// The template's remote and a connection to it, after checking its URL.
async fn checked_remote(
    pool: &PgPool,
    settings: &Settings,
    template_id: Uuid,
) -> Result<(TemplateRemote, Connection), RemoteError> {
    let remote = template_remotes::get(pool, template_id)
        .await?
        .ok_or(RemoteError::NoRemote)?;
    let url = parse_url(&remote.url).map_err(RemoteError::Invalid)?;
    let pinned = check_host(&url, settings)
        .await
        .map_err(RemoteError::Invalid)?;
    let connection = Connection::new(&remote, &url, pinned, settings);
    Ok((remote, connection))
}

/// Remembers the host key the remote presented on first contact (trust on first use).
async fn remember_host_key(
    pool: &PgPool,
    remote: &TemplateRemote,
    seen: Option<[u8; 32]>,
) -> Result<(), RemoteError> {
    if let (None, Some(key)) = (&remote.host_key_sha256, seen) {
        let patch = PatchTemplateRemote {
            host_key_sha256: Some(Some(key.to_vec())),
            ..Default::default()
        };
        template_remotes::update(pool, remote.template_id, patch).await?;
    }
    Ok(())
}

/// Adds the result of a push or pull with the remote to the template's git protocol, for the UI.
async fn record<T>(
    pool: &PgPool,
    template_id: Uuid,
    operation: Operation,
    result: &Result<T, RemoteError>,
    failure: impl FnOnce(&T) -> Option<String>,
) {
    let error = match result {
        Ok(value) => failure(value),
        Err(e) => match e.user_message() {
            Some(message) => Some(message),
            None => return,
        },
    };
    let recorded =
        template_remotes::log_operation(pool, template_id, operation, error.as_deref()).await;
    if let Err(e) = recorded {
        error!("Couldn't record the result of a git operation of template {template_id}: {e:?}");
    }
}

/// Pushes the template to its remote. Runs to completion even if the caller is dropped.
pub async fn push(
    pool: &PgPool,
    settings: &Settings,
    template_id: Uuid,
    force: bool,
) -> Result<PushOutcome, RemoteError> {
    let (pool, settings) = (pool.clone(), settings.clone());
    tokio::spawn(async move { push_and_record(&pool, &settings, template_id, force).await }).await?
}

/// Pushes the template to its remote and records the result.
async fn push_and_record(
    pool: &PgPool,
    settings: &Settings,
    template_id: Uuid,
    force: bool,
) -> Result<PushOutcome, RemoteError> {
    let result = push_inner(pool, settings, template_id, force).await;
    record(
        pool,
        template_id,
        Operation::Push,
        &result,
        |outcome| match outcome {
            PushOutcome::Pushed => None,
            PushOutcome::Rejected { message } => Some(message.clone()),
        },
    )
    .await;
    result
}

async fn push_inner(
    pool: &PgPool,
    settings: &Settings,
    template_id: Uuid,
    force: bool,
) -> Result<PushOutcome, RemoteError> {
    let _guard = REMOTE_LOCKS.lock(template_id).await;
    let (remote, connection) = checked_remote(pool, settings, template_id).await?;
    if connection.transport != Transport::Ssh {
        return Err(RemoteError::Invalid(
            "HTTPS remotes can only be pulled from. To push, use the repository's SSH URL and \
             the template's deploy key."
                .to_string(),
        ));
    }
    let git_dir = settings.template_git_dir(template_id);
    let branch = remote.branch.clone();
    let (outcome, host_key) =
        tokio::task::spawn_blocking(move || push_to(&git_dir, &connection, &branch, force))
            .await??;
    remember_host_key(pool, &remote, host_key).await?;
    Ok(outcome)
}

/// Pulls the remote's state into the template, see the module documentation. `replace_local`:
/// replace the template by the remote's state if the histories diverged. Runs to completion
/// even if the caller is dropped. If the layout changed, the editors of the template's projects
/// are told so (see `projects::collab`), by the user `by`.
pub async fn pull(
    pool: &PgPool,
    settings: &Settings,
    collab: &Arc<CollabManager>,
    template_id: Uuid,
    replace_local: bool,
    by: Uuid,
) -> Result<PullOutcome, RemoteError> {
    let (pool, settings, collab) = (pool.clone(), settings.clone(), Arc::clone(collab));
    tokio::spawn(async move {
        let result = pull_inner(&pool, &settings, &collab, template_id, replace_local, by).await;
        record(&pool, template_id, Operation::Pull, &result, |outcome| {
            (*outcome == PullOutcome::Diverged).then(|| {
                "The template and the remote both have changes the other doesn't have. Replace \
                 the template with the remote's state, or force a push to overwrite the remote."
                    .to_string()
            })
        })
        .await;
        result
    })
    .await?
}

async fn pull_inner(
    pool: &PgPool,
    settings: &Settings,
    collab: &CollabManager,
    template_id: Uuid,
    replace_local: bool,
    by: Uuid,
) -> Result<PullOutcome, RemoteError> {
    let _guard = REMOTE_LOCKS.lock(template_id).await;
    let (remote, connection) = checked_remote(pool, settings, template_id).await?;
    let limits = PullLimits::new(settings);
    let config = CommitConfig::new(settings);
    let git_dir = settings.template_git_dir(template_id);
    let branch = remote.branch.clone();

    // make sure the repository exists before fetching into it; uncommitted changes are committed
    // by `prepare_pull`
    let lock = git::lock(template_id).await;
    let init_dir = git_dir.clone();
    tokio::task::spawn_blocking(move || {
        let _lock = lock;
        git::open_or_init(&init_dir).map(drop)
    })
    .await??;
    let fetch_dir = git_dir.clone();
    let (fetched, host_key) =
        tokio::task::spawn_blocking(move || fetch(&fetch_dir, &connection, &branch)).await??;
    remember_host_key(pool, &remote, host_key).await?;
    let Some(fetched) = fetched else {
        return Err(RemoteError::Remote(format!(
            "The remote repository has no branch {:?}. Check the branch in the remote settings \
             (older repositories often use \"master\"), or push the template to create it.",
            remote.branch
        )));
    };

    let lock = git::lock(template_id).await;
    let current = templates::get(pool, template_id).await?;
    let layout = templates::get_layout(pool, template_id).await?;
    let snapshot = git::snapshot(&current, &layout)?;
    let current_slugs: Vec<String> = current.export_formats.into_keys().collect();
    let workdir = settings.template_dir(template_id);
    let staging = temporary_dir(&workdir, STAGING_PREFIX);
    let (prepare_workdir, prepare_git_dir) = (workdir.clone(), git_dir.clone());
    let prepared = tokio::task::spawn_blocking(move || {
        prepare_pull(
            &prepare_workdir,
            &prepare_git_dir,
            &snapshot,
            &current_slugs,
            fetched,
            replace_local,
            staging,
            limits,
            &config,
        )
    })
    .await??;
    let (outcome, local, target, metadata, staging) = match prepared {
        PreparedPull::Done(outcome) => return Ok(outcome),
        PreparedPull::Apply {
            outcome,
            local,
            target,
            metadata,
            staging,
        } => (outcome, local, target, metadata, staging),
    };

    // The metadata is only committed to the database once the files and the branch are in
    // place, and they are put back if that fails: either the whole pull is applied, or none.
    // The transaction sets a version of its own, so a journal can tell whether it was committed,
    // see `PullJournal`.
    let mut tx = pool.begin().await.map_err(DbError::from)?;
    let mut updated = match &metadata {
        Some(metadata) => {
            templates::replace(
                &mut *tx,
                template_id,
                metadata.name.trim(),
                &metadata.description,
                &metadata.export_formats,
            )
            .await
        }
        None => Ok(()),
    };
    if updated.is_ok()
        && let Some(layout) = metadata
            .as_ref()
            .and_then(|metadata| metadata.layout.as_ref())
    {
        updated = templates::set_layout(&mut *tx, template_id, layout).await;
    }
    let version = match updated {
        Ok(()) => templates::set_version(&mut *tx, template_id).await,
        Err(e) => Err(e),
    };
    let version = match version {
        Ok(version) => version,
        Err(e) => {
            let _ = tokio::fs::remove_dir_all(&staging).await;
            return Err(e.into());
        }
    };
    let journal = PullJournal {
        template_id,
        replaced: temporary_dir(&workdir, REPLACED_PREFIX)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        local: local.to_string(),
        target: target.to_string(),
        version,
    };
    let journal_path = temporary_dir(&workdir, JOURNAL_PREFIX);
    let (finish_workdir, finish_git_dir, finish_journal_path) =
        (workdir.clone(), git_dir.clone(), journal_path.clone());
    let replaced = tokio::task::spawn_blocking(move || {
        finish_pull(
            &finish_workdir,
            &finish_git_dir,
            &staging,
            target,
            &journal,
            &finish_journal_path,
        )
    })
    .await??;
    let committed = match tx.commit().await {
        Ok(()) => Ok(()),
        // the connection may have been lost after the commit went through
        Err(e) => match templates::version(pool, template_id).await {
            Ok(Some(current)) if current == version => Ok(()),
            _ => Err(e),
        },
    };
    if let Err(e) = committed {
        let (restored, undo_journal_path) = (replaced.clone(), journal_path.clone());
        tokio::task::spawn_blocking(move || {
            undo_pull(&workdir, &git_dir, restored.as_deref(), local);
            remove_journal(&undo_journal_path);
        })
        .await?;
        return Err(DbError::from(e).into());
    }
    discard_replaced(replaced).await;
    tokio::task::spawn_blocking(move || remove_journal(&journal_path)).await?;
    // the pull is applied, a stale title is fixed by the next write of the title field
    if let Some(new_layout) = metadata
        .as_ref()
        .and_then(|metadata| metadata.layout.as_ref())
    {
        collab
            .layout_changed(pool, template_id, &layout, new_layout, by)
            .await;
    }
    // records whatever the database made of the metadata (e.g. formatting), which pushes the
    // replacing merge commit if auto-push is on; if nothing changed, that is done here
    let committed = git::commit(pool, settings, template_id, lock, "Apply pulled state").await;
    if outcome == PullOutcome::Replaced && !committed {
        schedule_auto_push(pool, settings, template_id).await;
    }
    Ok(outcome)
}

/// Templates with an auto-push scheduled or running, and whether another one was requested
/// meanwhile.
static AUTO_PUSHES: LazyLock<DashMap<Uuid, bool>> = LazyLock::new(DashMap::new);

/// Removes the [`AUTO_PUSHES`] entry of an auto-push task that panics: left behind, it would make
/// every later [`schedule_auto_push`] think a push is pending, until the server restarts. Only on
/// a panic: a task that ends normally removes the entry itself, and a later task may own it then.
struct ForgetAutoPushOnPanic(Uuid);

impl Drop for ForgetAutoPushOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            AUTO_PUSHES.remove(&self.0);
        }
    }
}

/// Pushes the template in the background if its remote has auto-push enabled. Pushes are
/// delayed by `git_auto_push_delay` and coalesced: a series of edits ends up in one push, and
/// there is never more than one auto-push per template at a time. Never forces: a rejected push
/// is recorded as the remote's last error.
pub async fn schedule_auto_push(pool: &PgPool, settings: &Settings, template_id: Uuid) {
    // A pending auto-push checks whether auto-push is still on before it pushes, so a series of
    // edits needs no query per edit.
    if let Some(mut running) = AUTO_PUSHES.get_mut(&template_id) {
        *running = true;
        return;
    }
    if !auto_push_enabled(pool, template_id).await {
        return;
    }
    match AUTO_PUSHES.entry(template_id) {
        Entry::Occupied(mut running) => {
            *running.get_mut() = true;
            return;
        }
        Entry::Vacant(entry) => {
            entry.insert(false);
        }
    }
    let (pool, settings) = (pool.clone(), settings.clone());
    tokio::spawn(async move {
        let _guard = ForgetAutoPushOnPanic(template_id);
        loop {
            tokio::time::sleep(Duration::from_secs(settings.git_auto_push_delay)).await;
            // The push takes every change made until now; only later ones need another one.
            if let Some(mut again) = AUTO_PUSHES.get_mut(&template_id) {
                *again = false;
            }
            if auto_push_enabled(&pool, template_id).await {
                // already detached, so no need for `push`'s own task
                match push_and_record(&pool, &settings, template_id, false).await {
                    Ok(PushOutcome::Pushed) => info!("Auto-pushed template {template_id}"),
                    Ok(PushOutcome::Rejected { message }) => {
                        warn!("Auto-push of template {template_id} rejected: {message}")
                    }
                    // the template or its remote was deleted meanwhile
                    Err(RemoteError::NoRemote | RemoteError::Db(DbError::NotFound(_))) => {}
                    Err(e) => warn!("Auto-push of template {template_id} failed: {e:?}"),
                }
            }
            // Checked and removed at once: a push requested meanwhile (e.g. by turning auto-push
            // back on) is never lost.
            let done = AUTO_PUSHES
                .remove_if(&template_id, |_, again| !*again)
                .is_some();
            if done || !AUTO_PUSHES.contains_key(&template_id) {
                break;
            }
        }
    });
}

/// Whether the template's remote has auto-push on. Not cached: a lookup that started before
/// [`set_remote`] could overwrite what it cached with the old value. An error is logged and
/// counts as off.
async fn auto_push_enabled(pool: &PgPool, template_id: Uuid) -> bool {
    match template_remotes::auto_push_enabled(pool, template_id).await {
        Ok(enabled) => enabled,
        Err(e) => {
            error!("Couldn't check auto-push of template {template_id}: {e:?}");
            false
        }
    }
}

/// A template's remote as the API shows it: without the private key.
#[derive(Debug, serde::Serialize)]
pub struct RemoteView {
    pub url: String,
    pub branch: String,
    pub auto_push: bool,
    pub transport: Option<Transport>,
    /// The deploy key, to add to the remote repository.
    pub public_key: String,
    /// The remembered SSH host key of the remote.
    pub host_key_fingerprint: Option<String>,
    pub last_push_at: Option<DateTime<Utc>>,
    pub last_pull_at: Option<DateTime<Utc>>,
}

impl From<TemplateRemote> for RemoteView {
    fn from(remote: TemplateRemote) -> Self {
        RemoteView {
            transport: parse_url(&remote.url).ok().map(|url| url.transport),
            host_key_fingerprint: remote.host_key_sha256.as_deref().map(fingerprint),
            url: remote.url,
            branch: remote.branch,
            auto_push: remote.auto_push,
            public_key: remote.public_key,
            last_push_at: remote.last_push_at,
            last_pull_at: remote.last_pull_at,
        }
    }
}

/// The git state of a template.
#[derive(Debug, serde::Serialize)]
pub struct GitStatus {
    pub remote: Option<RemoteView>,
    /// The latest commit of the template, abbreviated.
    pub head: Option<String>,
    /// Commits of the template the remote doesn't have, and the other way round, as of the last
    /// push or pull; `None` if unknown.
    pub ahead: Option<usize>,
    pub behind: Option<usize>,
    /// The last pushes and pulls, newest first.
    pub log: Vec<GitLogEntry>,
}

pub async fn status(
    pool: &PgPool,
    settings: &Settings,
    template_id: Uuid,
) -> Result<GitStatus, RemoteError> {
    let git_dir = settings.template_git_dir(template_id);
    let repo_state = tokio::task::spawn_blocking(move || {
        let Ok(repo) = Repository::open(git_dir) else {
            return (None, None);
        };
        let head = repo.refname_to_id(git::BRANCH_REF).ok();
        let tracking = repo.refname_to_id(TRACKING_REF).ok();
        let ahead_behind = head
            .zip(tracking)
            .and_then(|(head, tracking)| repo.graph_ahead_behind(head, tracking).ok());
        (
            head.map(|oid| oid.to_string()[..8].to_string()),
            ahead_behind,
        )
    });
    let (remote, log, repo_state) = tokio::join!(
        template_remotes::get(pool, template_id),
        template_remotes::log(pool, template_id),
        repo_state
    );
    let (remote, log, (head, ahead_behind)) = (remote?, log?, repo_state?);
    Ok(GitStatus {
        remote: remote.map(RemoteView::from),
        head,
        ahead: ahead_behind.map(|(ahead, _)| ahead),
        behind: ahead_behind.map(|(_, behind)| behind),
        log,
    })
}

/// The remote settings users edit.
#[derive(Debug, serde::Deserialize)]
pub struct RemoteSettings {
    pub url: String,
    #[serde(default)]
    pub branch: String,
    #[serde(default)]
    pub auto_push: bool,
}

/// Checks remote settings users entered, with a [`RemoteError::Invalid`] message for them if they
/// can't be used. Returns the trimmed URL, parsed, and the branch ([`git::BRANCH`] if empty).
pub async fn validate<'a>(
    settings: &Settings,
    new: &'a RemoteSettings,
) -> Result<(&'a str, RemoteUrl, &'a str), RemoteError> {
    let url = new.url.trim();
    let branch = match new.branch.trim() {
        "" => git::BRANCH,
        branch => branch,
    };
    let parsed = parse_url(url).map_err(RemoteError::Invalid)?;
    if !is_valid_branch(branch) {
        return Err(RemoteError::Invalid(format!(
            "{branch:?} is not a valid branch name."
        )));
    }
    if new.auto_push && parsed.transport != Transport::Ssh {
        return Err(RemoteError::Invalid(
            "Auto-push needs an SSH URL: HTTPS remotes can only be pulled from.".to_string(),
        ));
    }
    check_host(&parsed, settings)
        .await
        .map_err(RemoteError::Invalid)?;
    Ok((url, parsed, branch))
}

/// Sets the remote of a template, see [`validate`]. A new remote gets a new deploy key; an
/// existing one keeps its key, and forgets its host key if it now points to another host. Pushes
/// right away if auto-push is on.
pub async fn set_remote(
    pool: &PgPool,
    settings: &Settings,
    template_id: Uuid,
    new: RemoteSettings,
) -> Result<RemoteView, RemoteError> {
    let (url, parsed, branch) = validate(settings, &new).await?;

    let _guard = REMOTE_LOCKS.lock(template_id).await;
    let existing = template_remotes::get(pool, template_id).await?;
    let forget_host_key = existing.as_ref().is_some_and(|existing| {
        parse_url(&existing.url).map_or(true, |old| {
            (old.host(), old.port()) != (parsed.host(), parsed.port())
        })
    });
    let target_changed = existing
        .as_ref()
        .is_some_and(|existing| existing.url != url || existing.branch != branch);
    let remote = if existing.is_some() {
        let patch = PatchTemplateRemote {
            url: Some(url.to_string()),
            branch: Some(branch.to_string()),
            auto_push: Some(new.auto_push),
            host_key_sha256: forget_host_key.then_some(None),
            ..Default::default()
        };
        template_remotes::update(pool, template_id, patch).await?
    } else {
        let (public_key, private_key) = generate_key(template_id)?;
        let remote = TemplateRemote {
            template_id,
            url: url.to_string(),
            branch: branch.to_string(),
            auto_push: new.auto_push,
            public_key,
            private_key,
            host_key_sha256: None,
            last_push_at: None,
            last_pull_at: None,
        };
        template_remotes::create(pool, &remote).await?
    };
    if target_changed {
        forget_tracking(settings, template_id).await;
    }
    drop(_guard);
    if remote.auto_push {
        schedule_auto_push(pool, settings, template_id).await;
    }
    Ok(remote.into())
}

/// Forgets what is known about the remote branch, after the remote changed.
async fn forget_tracking(settings: &Settings, template_id: Uuid) {
    let git_dir = settings.template_git_dir(template_id);
    let _ = tokio::task::spawn_blocking(move || {
        if let Ok(repo) = Repository::open(git_dir)
            && let Ok(mut reference) = repo.find_reference(TRACKING_REF)
        {
            let _ = reference.delete();
        }
    })
    .await;
}

/// Removes the remote (and with it the deploy key) of a template.
pub async fn delete_remote(
    pool: &PgPool,
    settings: &Settings,
    template_id: Uuid,
) -> Result<(), RemoteError> {
    let _guard = REMOTE_LOCKS.lock(template_id).await;
    template_remotes::delete(pool, template_id).await?;
    forget_tracking(settings, template_id).await;
    Ok(())
}

/// Replaces the deploy key of a template's remote, e.g. when the remote repository changed (a
/// key can only be added to one repository on GitHub) or the old one leaked.
pub async fn regenerate_key(pool: &PgPool, template_id: Uuid) -> Result<RemoteView, RemoteError> {
    let _guard = REMOTE_LOCKS.lock(template_id).await;
    let patch = PatchTemplateRemote {
        key: Some(generate_key(template_id)?),
        ..Default::default()
    };
    Ok(template_remotes::update(pool, template_id, patch)
        .await?
        .into())
}

/// Forgets the remembered host key of a template's remote: the next connection trusts whatever
/// key the host presents.
pub async fn forget_host_key(pool: &PgPool, template_id: Uuid) -> Result<(), RemoteError> {
    let _guard = REMOTE_LOCKS.lock(template_id).await;
    let patch = PatchTemplateRemote {
        host_key_sha256: Some(None),
        ..Default::default()
    };
    template_remotes::update(pool, template_id, patch).await?;
    Ok(())
}

/// Startup: checks that libgit2 can talk SSH, sets its network timeouts, and cleans up after
/// pulls a crash interrupted (see [`finish_pull`]). Call before any git operation runs.
pub async fn init(pool: &PgPool, settings: &Settings) {
    if !git2::Version::get().ssh() {
        error!("libgit2 was built without SSH support: template remotes won't work over SSH");
    }
    let timeout =
        i32::try_from(settings.git_remote_timeout.saturating_mul(1000)).unwrap_or(i32::MAX);
    // SAFETY: called at startup, before any git operation, so nothing reads these globals
    // concurrently.
    unsafe {
        if let Err(e) = git2::opts::set_server_connect_timeout_in_milliseconds(timeout.min(15_000))
            .and_then(|()| git2::opts::set_server_timeout_in_milliseconds(timeout))
        {
            error!("Couldn't set the git network timeouts: {e}");
        }
    }
    let templates_dir = settings.templates_dir();
    let mut interrupted = Vec::new();
    for (path, journal) in read_journals(&templates_dir) {
        let committed = match templates::version(pool, journal.template_id).await {
            Ok(Some(version)) => Some(version == journal.version),
            // the template is gone: nothing to put back
            Ok(None) => Some(true),
            Err(e) => {
                error!(
                    "Couldn't check whether the interrupted pull of template {} was recorded, \
                     leaving it as it is: {e:?}",
                    journal.template_id
                );
                None
            }
        };
        interrupted.push(InterruptedPull {
            path,
            journal,
            committed,
        });
    }
    clean_up_interrupted_pulls(&templates_dir, &interrupted, |template_id| {
        settings.template_git_dir(template_id)
    });
}

/// A pull the process died during, see [`PullJournal`].
struct InterruptedPull {
    /// Where its journal is.
    path: PathBuf,
    journal: PullJournal,
    /// Whether its transaction was committed, `None` if unknown.
    committed: Option<bool>,
}

/// The [`PullJournal`]s in `templates_dir`. Unreadable ones are deleted: a journal is complete
/// before the pull changes anything, so the pull didn't get further than writing it.
fn read_journals(templates_dir: &Path) -> Vec<(PathBuf, PullJournal)> {
    let Ok(entries) = std::fs::read_dir(templates_dir) else {
        return Vec::new();
    };
    let mut journals = Vec::new();
    for entry in entries.flatten() {
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with(JOURNAL_PREFIX)
        {
            continue;
        }
        let path = entry.path();
        let journal = std::fs::read(&path)
            .ok()
            .and_then(|content| serde_json::from_slice::<PullJournal>(&content).ok())
            .filter(|journal| {
                journal.replaced.starts_with(REPLACED_PREFIX)
                    && !journal.replaced.contains(['/', '\\'])
            });
        match journal {
            Some(journal) => journals.push((path, journal)),
            None => {
                warn!("Deleting the unreadable pull journal {path:?}");
                remove_journal(&path);
            }
        }
    }
    journals
}

/// Removes what pulls a crash interrupted left in `templates_dir`, see [`finish_pull`]: a pull
/// that got as far as replacing the template directory is kept if its transaction was committed,
/// and undone if not (see `interrupted`). `git_dir_of`: the repository of a template.
fn clean_up_interrupted_pulls(
    templates_dir: &Path,
    interrupted: &[InterruptedPull],
    git_dir_of: impl Fn(Uuid) -> PathBuf,
) {
    // replaced directories of pulls that can't be decided yet
    let mut kept = Vec::new();
    for pull in interrupted {
        let journal = &pull.journal;
        let template_id = journal.template_id;
        let workdir = templates_dir.join(template_id.to_string());
        let replaced = templates_dir.join(&journal.replaced);
        let git_dir = git_dir_of(template_id);
        let commits = Oid::from_str(&journal.local)
            .and_then(|local| Ok((local, Oid::from_str(&journal.target)?)));
        let branch_at_target = commits.as_ref().is_ok_and(|(_, target)| {
            Repository::open(&git_dir)
                .and_then(|repo| repo.refname_to_id(git::BRANCH_REF))
                .is_ok_and(|branch| branch == *target)
        });
        // The template is between its old and its pulled state if its branch was moved, or if
        // the pulled directory is in place (the branch is moved right after). Otherwise the pull
        // was undone or finished (and the branch may have moved on since), or the process died
        // between the renames, which the sweep below handles.
        if branch_at_target || (replaced.is_dir() && workdir.exists()) {
            match (pull.committed, commits) {
                // the sweep deletes the replaced directory
                (Some(true), _) => {}
                (Some(false), Ok((local, _))) => {
                    // without a replaced directory, the template had none before the pull
                    let replaced = Some(replaced.as_path()).filter(|replaced| replaced.is_dir());
                    undo_pull(&workdir, &git_dir, replaced, local);
                    warn!("Undid the interrupted pull of template {template_id}");
                }
                (Some(false), Err(_)) | (None, _) => {
                    error!(
                        "Can't tell how to finish the interrupted pull of template \
                         {template_id}: kept {replaced:?} and {:?}",
                        pull.path
                    );
                    kept.push(replaced);
                    continue;
                }
            }
        }
        remove_journal(&pull.path);
    }

    let Ok(entries) = std::fs::read_dir(templates_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(STAGING_PREFIX) && !name.starts_with(REPLACED_PREFIX)
            || kept.contains(&entry.path())
        {
            continue;
        }
        // A crash between the two renames of `finish_pull` leaves the template without its
        // directory: the replaced one is still its state (the branch and the database weren't
        // changed yet), so it goes back.
        if let Some(template_id) = name
            .strip_prefix(REPLACED_PREFIX)
            .and_then(|rest| rest.get(..36))
            .and_then(|id| Uuid::parse_str(id).ok())
        {
            let workdir = templates_dir.join(template_id.to_string());
            if !workdir.exists() {
                match std::fs::rename(entry.path(), &workdir) {
                    Ok(()) => warn!("Restored {workdir:?} after an interrupted pull"),
                    Err(e) => error!("Couldn't restore {workdir:?} from {:?}: {e}", entry.path()),
                }
                continue;
            }
        }
        if let Err(e) = std::fs::remove_dir_all(entry.path()) {
            warn!("Couldn't remove the leftover {:?}: {e}", entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// The limits of a test pull, with `max_bytes` for the files.
    fn limits(max_bytes: usize) -> PullLimits {
        PullLimits {
            max_bytes,
            max_entries: 20_000,
            max_depth: 64,
            max_metadata_bytes: 1024 * 1024,
        }
    }

    /// Transport, user, host and port of a URL.
    fn parts(url: &RemoteUrl) -> (Transport, Option<String>, String, u16) {
        (
            url.transport,
            url.user().map(str::to_string),
            url.host(),
            url.port(),
        )
    }

    #[test]
    fn urls_are_parsed() {
        let ssh = |user: Option<&str>, host: &str, port| {
            Ok((
                Transport::Ssh,
                user.map(str::to_string),
                host.to_string(),
                port,
            ))
        };
        let parse = |url: &str| parse_url(url).map(|url| parts(&url));
        assert_eq!(
            parse("git@github.com:owner/repo.git"),
            ssh(Some("git"), "github.com", 22)
        );
        assert_eq!(parse("GitHub.com:owner/repo"), ssh(None, "github.com", 22));
        assert_eq!(
            parse("ssh://git@gitlab.example.org:2222/group/repo.git"),
            ssh(Some("git"), "gitlab.example.org", 2222)
        );
        assert_eq!(
            parse("https://codeberg.org/owner/repo.git"),
            Ok((Transport::Https, None, "codeberg.org".to_string(), 443))
        );
    }

    #[test]
    fn dangerous_or_unsupported_urls_are_refused() {
        for url in [
            "",
            "/srv/git/repo.git",
            "./repo",
            "../repo:x",
            "file:///srv/git/repo.git",
            "git://github.com/owner/repo.git",
            "http://github.com/owner/repo.git",
            "ext::sh -c touch% /tmp/pwned",
            "https://user:token@github.com/owner/repo.git",
            "https://user@github.com/owner/repo.git",
            "ssh://git:secret@github.com/owner/repo.git",
            "https://github.com/",
            "https://github.com/owner/repo?x=1",
            "-oProxyCommand=touch:x",
            "git@-host:repo",
            "git@github.com:-repo",
            "git@github.com:",
            "git@github.com:owner/repo name",
            "git@github.com:owner/repo\n",
        ] {
            assert!(parse_url(url).is_err(), "accepted {url:?}");
        }
    }

    #[test]
    fn only_public_addresses_are_public() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "::1",
            "::",
            "fd00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "2001:db8::1",
            // tunnel to or embed IPv4 addresses
            "64:ff9b::a9fe:a9fe",
            "::a9fe:a9fe",
            "2002:a9fe:a9fe::1",
            "2001::1",
            "fec0::1",
            "3fff::1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip} is public");
        }
        for ip in ["140.82.121.4", "1.1.1.1", "2606:4700:4700::1111"] {
            assert!(is_public(ip.parse().unwrap()), "{ip} isn't public");
        }
    }

    #[test]
    fn ssh_urls_are_pinned_keeping_their_form() {
        let v4: IpAddr = "140.82.121.4".parse().unwrap();
        let v6: IpAddr = "2606:4700::1".parse().unwrap();
        assert_eq!(
            parse_url("git@github.com:owner/repo.git")
                .unwrap()
                .pinned(v4),
            "git@140.82.121.4:owner/repo.git"
        );
        assert_eq!(
            parse_url("host:repo.git").unwrap().pinned(v6),
            "[2606:4700::1]:repo.git"
        );
        assert_eq!(
            parse_url("ssh://git@example.org:2222/srv/repo.git")
                .unwrap()
                .pinned(v4),
            "ssh://git@140.82.121.4:2222/srv/repo.git"
        );
        assert_eq!(
            parse_url("ssh://example.org/repo.git").unwrap().pinned(v6),
            "ssh://[2606:4700::1]/repo.git"
        );
    }

    #[test]
    fn interrupted_pulls_are_cleaned_up() {
        let tmp = TempDir::new();
        let templates_dir = tmp.0.join("templates");
        std::fs::create_dir(&templates_dir).unwrap();
        let git_dir_of = |id: Uuid| tmp.0.join(format!("{id}.git"));
        // A template whose branch was moved from `local` to `pulled`.
        // (`moved_on`: and on to a later commit since)
        let repository = |id: Uuid, moved_on: bool| {
            let repo = Repository::init_bare(git_dir_of(id)).unwrap();
            let local = commit_files(&repo, &[("a.css", Some(b"old"))], &[]);
            let pulled = commit_files(&repo, &[("a.css", Some(b"new"))], &[local]);
            let branch = match moved_on {
                true => commit_files(&repo, &[("a.css", Some(b"later"))], &[pulled]),
                false => pulled,
            };
            repo.reference(git::BRANCH_REF, branch, true, "test")
                .unwrap();
            (local, pulled)
        };
        let branch = |id: Uuid| {
            Repository::open(git_dir_of(id))
                .unwrap()
                .refname_to_id(git::BRANCH_REF)
                .unwrap()
        };
        // An interrupted pull of `id`: its replaced directory with the old state, the template
        // directory with the pulled one (each if asked for), and its journal.
        let interrupted =
            |id: Uuid, workdir: bool, replaced: bool, moved_on: bool, committed: Option<bool>| {
                let (local, target) = repository(id, moved_on);
                let journal = PullJournal {
                    template_id: id,
                    replaced: format!("{REPLACED_PREFIX}{id}-{}", Uuid::new_v4()),
                    local: local.to_string(),
                    target: target.to_string(),
                    version: Uuid::new_v4(),
                };
                if replaced {
                    let dir = templates_dir.join(&journal.replaced);
                    std::fs::create_dir(&dir).unwrap();
                    std::fs::write(dir.join("a.css"), "old").unwrap();
                }
                if workdir {
                    let dir = templates_dir.join(id.to_string());
                    std::fs::create_dir(&dir).unwrap();
                    std::fs::write(dir.join("a.css"), "new").unwrap();
                }
                let path = templates_dir.join(format!("{JOURNAL_PREFIX}{id}-{}", Uuid::new_v4()));
                journal.write(&path).unwrap();
                (local, committed)
            };
        let content = |id: Uuid| std::fs::read(templates_dir.join(id.to_string()).join("a.css"));

        let [
            committed,
            uncommitted,
            unknown,
            finished,
            between_renames,
            first,
            legacy,
        ] = std::array::from_fn(|_| Uuid::new_v4());
        let mut decisions = HashMap::new();
        for (id, workdir, replaced, moved_on, decision) in [
            (committed, true, true, false, Some(true)),
            (uncommitted, true, true, false, Some(false)),
            (unknown, true, true, false, None),
            // undone or finished in-process, only the journal is left: the branch, moved on
            // since, must stay where it is
            (finished, true, false, true, Some(false)),
            (between_renames, false, true, false, Some(false)),
            // the template had no directory before the pull
            (first, true, false, false, Some(false)),
        ] {
            decisions.insert(id, interrupted(id, workdir, replaced, moved_on, decision));
        }
        // a replaced directory without a journal, and a staging directory
        std::fs::create_dir(templates_dir.join(legacy.to_string())).unwrap();
        let old = templates_dir.join(format!("{REPLACED_PREFIX}{legacy}-{}", Uuid::new_v4()));
        std::fs::create_dir(&old).unwrap();
        let staging = templates_dir.join(format!("{STAGING_PREFIX}{legacy}-{}", Uuid::new_v4()));
        std::fs::create_dir(&staging).unwrap();
        // an unreadable journal
        let broken = templates_dir.join(format!("{JOURNAL_PREFIX}{legacy}-x"));
        std::fs::write(&broken, "{").unwrap();

        let interrupted: Vec<InterruptedPull> = read_journals(&templates_dir)
            .into_iter()
            .map(|(path, journal)| InterruptedPull {
                committed: decisions[&journal.template_id].1,
                path,
                journal,
            })
            .collect();
        assert_eq!(interrupted.len(), 6);
        clean_up_interrupted_pulls(&templates_dir, &interrupted, git_dir_of);

        let left: Vec<String> = std::fs::read_dir(&templates_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with('.'))
            .collect();
        // only the undecidable pull is left as it was
        assert_eq!(left.len(), 2, "{left:?}");
        assert!(left.iter().all(|name| name.contains(&unknown.to_string())));
        assert_eq!(content(unknown).unwrap(), b"new");
        assert_ne!(branch(unknown), decisions[&unknown].0);

        assert_eq!(content(committed).unwrap(), b"new");
        assert_ne!(branch(committed), decisions[&committed].0);
        assert_eq!(content(uncommitted).unwrap(), b"old");
        assert_eq!(branch(uncommitted), decisions[&uncommitted].0);
        assert_eq!(content(finished).unwrap(), b"new");
        assert_ne!(branch(finished), decisions[&finished].0);
        assert_eq!(content(between_renames).unwrap(), b"old");
        assert!(!templates_dir.join(first.to_string()).exists());
        assert_eq!(branch(first), decisions[&first].0);
        assert!(templates_dir.join(legacy.to_string()).exists());
        assert!(!old.exists() && !staging.exists() && !broken.exists());
    }

    #[test]
    fn branch_names_are_validated() {
        assert!(is_valid_branch("main"));
        assert!(is_valid_branch("feature/x"));
        for branch in ["", "-x", "a..b", "a b", "x.lock", "a~1"] {
            assert!(!is_valid_branch(branch), "accepted {branch:?}");
        }
    }

    #[test]
    fn generated_keys_are_openssh_ed25519() {
        let id = Uuid::new_v4();
        let (public, private) = generate_key(id).unwrap();
        assert!(public.starts_with("ssh-ed25519 "));
        assert!(public.ends_with(&format!("publishgoods-template-{id}")));
        assert!(private.starts_with("-----BEGIN OPENSSH PRIVATE KEY-----"));
        assert_ne!(generate_key(id).unwrap().0, public);
    }

    /// A directory under the system temp dir, removed on drop.
    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> TempDir {
            let path = std::env::temp_dir().join(format!("vb-template-remote-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&path).unwrap();
            TempDir(path)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A commit in `repo` with the given files (path, content; `None` content: symlink to
    /// `/etc/passwd`), on no branch.
    fn commit_files(repo: &Repository, files: &[(&str, Option<&[u8]>)], parents: &[Oid]) -> Oid {
        let mut index = git2::Index::new().unwrap();
        for (path, content) in files {
            let (mode, data) = match content {
                Some(content) => (0o100644, *content),
                None => (0o120000, &b"/etc/passwd"[..]),
            };
            let entry = git2::IndexEntry {
                ctime: git2::IndexTime::new(0, 0),
                mtime: git2::IndexTime::new(0, 0),
                dev: 0,
                ino: 0,
                mode,
                uid: 0,
                gid: 0,
                file_size: data.len() as u32,
                id: repo.blob(data).unwrap(),
                flags: 0,
                flags_extended: 0,
                path: path.as_bytes().to_vec(),
            };
            index.add(&entry).unwrap();
        }
        let tree = repo.find_tree(index.write_tree_to(repo).unwrap()).unwrap();
        let parents: Vec<_> = parents
            .iter()
            .map(|p| repo.find_commit(*p).unwrap())
            .collect();
        let parents: Vec<_> = parents.iter().collect();
        let signature = CommitConfig::for_tests().signature().unwrap();
        repo.commit(None, &signature, &signature, "test", &tree, &parents)
            .unwrap()
    }

    #[test]
    fn only_safe_files_are_written() {
        let tmp = TempDir::new();
        let repo = Repository::init_bare(tmp.0.join("repo.git")).unwrap();
        let commit = commit_files(
            &repo,
            &[
                ("assets/style.css", Some(b"body{}")),
                ("template.json", Some(b"{}")),
                ("formats/pdf/template.json", Some(b"kept")),
            ],
            &[],
        );
        let tree = repo.find_commit(commit).unwrap().tree().unwrap();
        let out = tmp.0.join("out");
        stage_tree(&repo, &tree, &out, &["pdf", "epub"], limits(1 << 20)).unwrap();
        assert_eq!(
            std::fs::read(out.join("assets/style.css")).unwrap(),
            b"body{}"
        );
        assert_eq!(
            std::fs::read(out.join("formats/pdf/template.json")).unwrap(),
            b"kept"
        );
        assert!(!out.join("template.json").exists());
        // the folders git doesn't track
        assert!(out.join("formats/epub").is_dir());

        // limits
        assert!(matches!(
            stage_tree(&repo, &tree, &tmp.0.join("small"), &[], limits(3)),
            Err(RemoteError::Invalid(_))
        ));
        let mut budget = Budget {
            entries: 1,
            ..Budget::new(limits(1 << 20))
        };
        let out = tmp.0.join("few");
        std::fs::create_dir(&out).unwrap();
        assert!(matches!(
            write_tree(&repo, &repo.odb().unwrap(), &tree, &out, "", 0, &mut budget),
            Err(RemoteError::Invalid(_))
        ));
    }

    #[test]
    fn names_the_editor_cant_handle_fail_the_pull() {
        let tmp = TempDir::new();
        let repo = Repository::init_bare(tmp.0.join("repo.git")).unwrap();
        let commit = commit_files(
            &repo,
            &[
                ("assets/My Logo (v2).png", Some(b"png")),
                ("ok.css", Some(b"")),
            ],
            &[],
        );
        let tree = repo.find_commit(commit).unwrap().tree().unwrap();
        let Err(RemoteError::Invalid(message)) =
            stage_tree(&repo, &tree, &tmp.0.join("out"), &[], limits(1 << 20))
        else {
            panic!("accepted a name the editor can't handle");
        };
        assert!(message.contains("assets/My Logo (v2).png"), "{message}");
    }

    #[test]
    fn symlinks_and_submodules_fail_the_pull() {
        let tmp = TempDir::new();
        let repo = Repository::init_bare(tmp.0.join("repo.git")).unwrap();
        let commit = commit_files(&repo, &[("assets/link", None), ("ok.css", Some(b""))], &[]);
        let tree = repo.find_commit(commit).unwrap().tree().unwrap();
        let Err(RemoteError::Invalid(message)) =
            stage_tree(&repo, &tree, &tmp.0.join("out"), &[], limits(1 << 20))
        else {
            panic!("accepted a symlink, which the next push would delete");
        };
        assert!(message.contains("assets/link"), "{message}");

        let mut builder = repo.treebuilder(Some(&tree)).unwrap();
        builder.insert("vendor", commit, 0o160000).unwrap();
        let tree = repo.find_tree(builder.write().unwrap()).unwrap();
        let Err(RemoteError::Invalid(message)) =
            stage_tree(&repo, &tree, &tmp.0.join("out2"), &[], limits(1 << 20))
        else {
            panic!("accepted a submodule, which the next push would delete");
        };
        assert!(message.contains("vendor"), "{message}");
    }

    #[test]
    fn skipped_entries_count_against_the_limit() {
        // 200 folders, each the same tree of 200 symlinks: none of them is written, but each one
        // is looked at
        let tmp = TempDir::new();
        let repo = Repository::init_bare(tmp.0.join("repo.git")).unwrap();
        let blob = repo.blob(b"/etc/passwd").unwrap();
        let mut tree = None;
        for mode in [0o120000, 0o040000] {
            let mut builder = repo.treebuilder(None).unwrap();
            for i in 0..200 {
                builder
                    .insert(format!("e{i}"), tree.unwrap_or(blob), mode)
                    .unwrap();
            }
            tree = Some(builder.write().unwrap());
        }
        let tree = repo.find_tree(tree.unwrap()).unwrap();
        let Err(RemoteError::Invalid(message)) =
            stage_tree(&repo, &tree, &tmp.0.join("out"), &[], limits(usize::MAX))
        else {
            panic!("the limit didn't apply");
        };
        assert!(message.contains("too large"), "{message}");
    }

    #[test]
    fn https_connection_errors_tell_nothing_about_the_host() {
        let setup = Setup::new();
        let mut connection = setup.connection();
        connection.transport = Transport::Https;
        let generic = |e: git2::Error, connection: &Connection| {
            matches!(
                connection.network_error(e, None),
                RemoteError::Remote(message) if message.starts_with("Couldn't connect")
            )
        };
        for (class, code) in [
            (ErrorClass::Net, ErrorCode::GenericError),
            (ErrorClass::Os, ErrorCode::GenericError),
            (ErrorClass::Ssl, ErrorCode::GenericError),
            (ErrorClass::Http, ErrorCode::Certificate),
        ] {
            assert!(generic(
                git2::Error::new(code, class, "connection refused"),
                &connection
            ));
        }
        // the remote's own answer, past the handshake
        let not_found = git2::Error::new(ErrorCode::GenericError, ErrorClass::Http, "404");
        assert!(!generic(not_found, &connection));
        // a timeout too, whatever libgit2 reports
        connection.deadline = Instant::now() - Duration::from_secs(1);
        let not_found = git2::Error::new(ErrorCode::GenericError, ErrorClass::Http, "404");
        assert!(generic(not_found, &connection));
        // SSH connections are pinned, so their errors are shown
        connection.transport = Transport::Ssh;
        connection.deadline = Instant::now() + Duration::from_secs(30);
        let refused = git2::Error::new(ErrorCode::GenericError, ErrorClass::Net, "refused");
        assert!(!generic(refused, &connection));
    }

    #[test]
    fn folders_count_against_the_limit() {
        // 200 folders, each the same tree of 200 folders, each the same tree of 200 files: tiny
        // in git, 8 million paths on disk
        let tmp = TempDir::new();
        let repo = Repository::init_bare(tmp.0.join("repo.git")).unwrap();
        let blob = repo.blob(b"x").unwrap();
        let mut tree = None;
        for mode in [0o100644, 0o040000, 0o040000] {
            let mut builder = repo.treebuilder(None).unwrap();
            for i in 0..200 {
                builder
                    .insert(format!("e{i}"), tree.unwrap_or(blob), mode)
                    .unwrap();
            }
            tree = Some(builder.write().unwrap());
        }
        let tree = repo.find_tree(tree.unwrap()).unwrap();
        let started = Instant::now();
        assert!(matches!(
            stage_tree(&repo, &tree, &tmp.0.join("out"), &[], limits(usize::MAX)),
            Err(RemoteError::Invalid(_))
        ));
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    #[test]
    fn metadata_is_validated() {
        let tmp = TempDir::new();
        let repo = Repository::init_bare(tmp.0.join("repo.git")).unwrap();
        let read = |json: &[u8]| {
            let commit = commit_files(&repo, &[("template.json", Some(json))], &[]);
            let tree = repo.find_commit(commit).unwrap().tree().unwrap();
            read_metadata(&repo, &tree, 1024 * 1024)
        };
        let format = |slug: &str| {
            format!(
                r#"{{"slug":"{slug}","name":"PDF","export_steps":[{{"id":null,"name":"html","data":{{"Raw":{{"entry_point":"a.hbs","output_file":"a.html"}}}},"files_to_keep":[]}}],"output_files":[],"preview_pdf_path":null}}"#
            )
        };
        let metadata = read(
            format!(
                r#"{{"id":"3f1c8f0e-0000-0000-0000-000000000000","name":"Book","description":"d","export_formats":{{"pdf":{}}}}}"#,
                format("pdf")
            )
            .as_bytes(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(metadata.name, "Book");
        assert!(metadata.export_formats["pdf"].export_steps[0].id.is_some());
        assert!(metadata.layout.is_none());

        let layout = crate::templates_editor::legacy_template::legacy_layout();
        let json = serde_json::json!({"name": "Book", "layout": layout});
        let metadata = read(json.to_string().as_bytes()).unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(metadata.layout.unwrap()).unwrap(),
            serde_json::to_value(&layout).unwrap()
        );

        for json in [
            format!(
                r#"{{"name":"x","export_formats":{{"pdf":{}}}}}"#,
                format("other")
            ),
            format!(
                r#"{{"name":"x","export_formats":{{"../x":{}}}}}"#,
                format("../x")
            ),
            format!(
                r#"{{"name":"x","export_formats":{{".git":{}}}}}"#,
                format(".git")
            ),
            r#"{"name":" "}"#.to_string(),
            r#"{"name":"x","layout":{"root_views":["missing"],"views":[]}}"#.to_string(),
            r#"{"name":"x","layout":"not a layout"}"#.to_string(),
            "not json".to_string(),
        ] {
            assert!(
                matches!(read(json.as_bytes()), Err(RemoteError::Invalid(_))),
                "accepted {json}"
            );
        }

        let commit = commit_files(&repo, &[("a.txt", Some(b"a"))], &[]);
        let tree = repo.find_commit(commit).unwrap().tree().unwrap();
        assert!(read_metadata(&repo, &tree, 1024 * 1024).unwrap().is_none());
    }

    /// The metadata of the test templates.
    const SNAPSHOT: &str = r#"{"name":"T"}"#;

    /// A template repository (`work`, `repo.git`) with one commit, and a bare "remote" next to it.
    struct Setup {
        tmp: TempDir,
    }
    impl Setup {
        fn new() -> Setup {
            let tmp = TempDir::new();
            std::fs::create_dir(tmp.0.join("work")).unwrap();
            std::fs::write(tmp.0.join("work/a.txt"), "a").unwrap();
            git::commit_template_dir(
                &tmp.0.join("work"),
                &tmp.0.join("repo.git"),
                "init",
                SNAPSHOT,
                &CommitConfig::for_tests(),
            )
            .unwrap();
            Repository::init_bare(tmp.0.join("remote.git")).unwrap();
            Setup { tmp }
        }
        fn work(&self) -> PathBuf {
            self.tmp.0.join("work")
        }
        fn git(&self) -> PathBuf {
            self.tmp.0.join("repo.git")
        }
        /// A connection to the local "remote", which needs no credentials.
        fn connection(&self) -> Connection {
            Connection {
                url: self.tmp.0.join("remote.git").to_string_lossy().into_owned(),
                transport: Transport::Ssh,
                user: DEFAULT_SSH_USER.to_string(),
                public_key: String::new(),
                private_key: String::new(),
                known_host_key: None,
                deadline: Instant::now() + Duration::from_secs(30),
                max_bytes: 1 << 20,
            }
        }
        fn remote(&self) -> Repository {
            Repository::open(self.tmp.0.join("remote.git")).unwrap()
        }
        fn head(&self) -> Oid {
            Repository::open(self.git())
                .unwrap()
                .refname_to_id(git::BRANCH_REF)
                .unwrap()
        }
        fn pull(&self, replace_local: bool) -> PullOutcome {
            let (fetched, _) = fetch(&self.git(), &self.connection(), "main").unwrap();
            let staging = self.tmp.0.join(format!(".pull-{}", Uuid::new_v4()));
            match prepare_pull(
                &self.work(),
                &self.git(),
                SNAPSHOT,
                &[],
                fetched.unwrap(),
                replace_local,
                staging,
                limits(1 << 20),
                &CommitConfig::for_tests(),
            )
            .unwrap()
            {
                PreparedPull::Done(outcome) => outcome,
                PreparedPull::Apply {
                    outcome,
                    target,
                    staging,
                    ..
                } => {
                    let journal = PullJournal {
                        template_id: Uuid::new_v4(),
                        replaced: format!("{REPLACED_PREFIX}{}", Uuid::new_v4()),
                        local: self.head().to_string(),
                        target: target.to_string(),
                        version: Uuid::new_v4(),
                    };
                    let journal_path = self.tmp.0.join(format!("{JOURNAL_PREFIX}test"));
                    let replaced = finish_pull(
                        &self.work(),
                        &self.git(),
                        &staging,
                        target,
                        &journal,
                        &journal_path,
                    )
                    .unwrap();
                    assert!(journal_path.exists());
                    if let Some(replaced) = replaced {
                        std::fs::remove_dir_all(replaced).unwrap();
                    }
                    remove_journal(&journal_path);
                    outcome
                }
            }
        }
    }

    #[test]
    fn pushes_stop_at_the_deadline() {
        let setup = Setup::new();
        let mut connection = setup.connection();
        connection.deadline = Instant::now() - Duration::from_secs(1);
        assert!(matches!(
            push_to(&setup.git(), &connection, "main", false),
            Err(RemoteError::Remote(message)) if message.contains("took too long")
        ));
        assert!(setup.remote().refname_to_id(git::BRANCH_REF).is_err());
    }

    #[test]
    fn push_and_fetch_round_trip() {
        let setup = Setup::new();
        let (outcome, _) = push_to(&setup.git(), &setup.connection(), "main", false).unwrap();
        assert_eq!(outcome, PushOutcome::Pushed);
        assert_eq!(
            setup.remote().refname_to_id(git::BRANCH_REF).unwrap(),
            setup.head()
        );
        // what was pushed is tracked, and the ref it was pushed from is gone
        let repo = Repository::open(setup.git()).unwrap();
        assert_eq!(repo.refname_to_id(TRACKING_REF).unwrap(), setup.head());
        assert!(repo.find_reference(PUSHING_REF).is_err());
        assert_eq!(setup.pull(false), PullOutcome::UpToDate);

        // local change: ahead, pushed as fast-forward
        std::fs::write(setup.work().join("b.txt"), "b").unwrap();
        git::commit_template_dir(
            &setup.work(),
            &setup.git(),
            "b",
            SNAPSHOT,
            &CommitConfig::for_tests(),
        )
        .unwrap();
        assert_eq!(setup.pull(false), PullOutcome::LocalAhead);
        let (outcome, _) = push_to(&setup.git(), &setup.connection(), "main", false).unwrap();
        assert_eq!(outcome, PushOutcome::Pushed);
    }

    #[test]
    fn remote_changes_are_fast_forwarded() {
        let setup = Setup::new();
        push_to(&setup.git(), &setup.connection(), "main", false).unwrap();
        let remote = setup.remote();
        let base = remote.refname_to_id(git::BRANCH_REF).unwrap();
        let next = commit_files(
            &remote,
            &[
                ("a.txt", Some(b"changed")),
                ("new/c.txt", Some(b"c")),
                ("template.json", Some(SNAPSHOT.as_bytes())),
            ],
            &[base],
        );
        remote.reference(git::BRANCH_REF, next, true, "").unwrap();

        assert_eq!(setup.pull(false), PullOutcome::FastForwarded);
        assert_eq!(setup.head(), next);
        assert_eq!(
            std::fs::read(setup.work().join("a.txt")).unwrap(),
            b"changed"
        );
        assert_eq!(std::fs::read(setup.work().join("new/c.txt")).unwrap(), b"c");
        assert!(!setup.work().join("template.json").exists());
        // the state on disk is the pulled one: nothing to commit
        assert!(
            git::commit_template_dir(
                &setup.work(),
                &setup.git(),
                "x",
                SNAPSHOT,
                &CommitConfig::for_tests(),
            )
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn diverged_histories_need_replace_or_force() {
        let setup = Setup::new();
        // unrelated history in the remote, like a repository a fresh template is pulled from
        let remote = setup.remote();
        let theirs = commit_files(&remote, &[("theirs.txt", Some(b"t"))], &[]);
        remote.reference(git::BRANCH_REF, theirs, true, "").unwrap();

        let (outcome, _) = push_to(&setup.git(), &setup.connection(), "main", false).unwrap();
        assert!(
            matches!(outcome, PushOutcome::Rejected { .. }),
            "{outcome:?}"
        );
        assert_eq!(setup.pull(false), PullOutcome::Diverged);
        assert!(setup.work().join("a.txt").exists());

        let ours = setup.head();
        assert_eq!(setup.pull(true), PullOutcome::Replaced);
        assert!(!setup.work().join("a.txt").exists());
        assert_eq!(
            std::fs::read(setup.work().join("theirs.txt")).unwrap(),
            b"t"
        );
        // the local history is kept, and the next push is a fast-forward
        let repo = Repository::open(setup.git()).unwrap();
        let merge = repo.find_commit(setup.head()).unwrap();
        assert_eq!(merge.parent_ids().collect::<Vec<_>>(), vec![ours, theirs]);
        let (outcome, _) = push_to(&setup.git(), &setup.connection(), "main", false).unwrap();
        assert_eq!(outcome, PushOutcome::Pushed);
    }

    #[test]
    fn a_new_template_without_files_takes_the_remote_history() {
        let tmp = TempDir::new();
        let work = tmp.0.join("work");
        std::fs::create_dir(&work).unwrap();
        git::commit_template_dir(
            &work,
            &tmp.0.join("repo.git"),
            "Create template",
            SNAPSHOT,
            &CommitConfig::for_tests(),
        )
        .unwrap();
        Repository::init_bare(tmp.0.join("remote.git")).unwrap();
        let setup = Setup { tmp };
        let remote = setup.remote();
        let theirs = commit_files(&remote, &[("theirs.txt", Some(b"t"))], &[]);
        remote.reference(git::BRANCH_REF, theirs, true, "").unwrap();

        assert_eq!(setup.pull(false), PullOutcome::FastForwarded);
        assert_eq!(setup.head(), theirs);
        assert_eq!(
            std::fs::read(setup.work().join("theirs.txt")).unwrap(),
            b"t"
        );
    }

    #[test]
    fn a_failed_fetch_keeps_the_tracking_ref() {
        let setup = Setup::new();
        push_to(&setup.git(), &setup.connection(), "main", false).unwrap();
        let tracking = || {
            Repository::open(setup.git())
                .unwrap()
                .refname_to_id(TRACKING_REF)
                .ok()
        };
        assert_eq!(tracking(), Some(setup.head()));
        let mut broken = setup.connection();
        broken.url = setup
            .tmp
            .0
            .join("missing.git")
            .to_string_lossy()
            .into_owned();
        assert!(fetch(&setup.git(), &broken, "main").is_err());
        assert_eq!(tracking(), Some(setup.head()));
        // a branch that is gone is forgotten
        let (fetched, _) = fetch(&setup.git(), &setup.connection(), "gone").unwrap();
        assert!(fetched.is_none());
        assert_eq!(tracking(), None);
    }

    #[test]
    fn force_push_overwrites_the_remote() {
        let setup = Setup::new();
        let remote = setup.remote();
        let theirs = commit_files(&remote, &[("theirs.txt", Some(b"t"))], &[]);
        remote.reference(git::BRANCH_REF, theirs, true, "").unwrap();
        let (outcome, _) = push_to(&setup.git(), &setup.connection(), "main", true).unwrap();
        assert_eq!(outcome, PushOutcome::Pushed);
        assert_eq!(remote.refname_to_id(git::BRANCH_REF).unwrap(), setup.head());
    }

    #[test]
    fn a_missing_remote_branch_fetches_nothing() {
        let setup = Setup::new();
        let (fetched, _) = fetch(&setup.git(), &setup.connection(), "main").unwrap();
        assert!(fetched.is_none());
    }

    #[test]
    fn fetches_stop_at_the_size_and_time_limits() {
        for (max_bytes, timed_out, expected) in [
            (1, false, "larger than the limit"),
            (1 << 20, true, "took too long"),
        ] {
            let setup = Setup::new();
            let remote = setup.remote();
            let theirs = commit_files(&remote, &[("big.bin", Some(&[7u8; 4096]))], &[]);
            remote.reference(git::BRANCH_REF, theirs, true, "").unwrap();
            let mut connection = setup.connection();
            connection.max_bytes = max_bytes;
            if timed_out {
                connection.deadline = Instant::now() - Duration::from_secs(1);
            }
            assert!(matches!(
                fetch(&setup.git(), &connection, "main"),
                Err(RemoteError::Remote(message)) if message.contains(expected)
            ));
        }
    }

    #[tokio::test]
    async fn only_listed_private_hosts_are_allowed() {
        let mut settings = crate::settings::Settings::builder().unwrap();
        settings.git_remote_allowed_private_hosts = Vec::new();
        for url in ["ssh://git@10.0.0.5/repo.git", "git@10.0.0.5:repo.git"] {
            let url = parse_url(url).unwrap();
            assert_eq!(url.ip(), Some("10.0.0.5".parse().unwrap()));
            assert!(check_host(&url, &settings).await.is_err());
        }
        settings.git_remote_allowed_private_hosts = vec!["10.0.0.5".to_string()];
        let url = parse_url("ssh://git@10.0.0.5/repo.git").unwrap();
        assert_eq!(check_host(&url, &settings).await, Ok(None));
        let other = parse_url("ssh://git@10.0.0.6/repo.git").unwrap();
        assert!(check_host(&other, &settings).await.is_err());
    }
}
