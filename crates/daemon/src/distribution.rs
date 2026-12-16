//! Bounded official Release fetching, candidate verification, and install metadata.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use flate2::read::GzDecoder;
use semver::Version;
use serde::{Deserialize, Serialize};
use tar::Archive;
use tempfile::TempDir;
use voytty_core::release::{
    MAX_RELEASE_MANIFEST_BYTES, RELEASE_ORIGIN, RELEASE_SIGNATURE_BYTES, ReleaseArtifact,
    ReleaseClassification, ReleaseError, ReleaseManifest, ReleaseSelfCheck,
    official_release_public_key, require_official_distribution_build, sha256_hex,
    verify_release_manifest,
};
use voytty_core::{BuildIdentity, DomainErrorKind};
use voytty_platform::user_state::{UserPaths, atomic_write};

use crate::error::DaemonError;

const MANIFEST_ASSET: &str = "voytty-release.json";
const SIGNATURE_ASSET: &str = "voytty-release.json.sig";
const MAX_CANDIDATE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_SELF_CHECK_BYTES: u64 = 16 * 1024;
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HTTP_METADATA_BUDGET: Duration = Duration::from_secs(60);
const HTTP_ARCHIVE_BUDGET: Duration = Duration::from_secs(600);
const HTTP_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const HTTP_MINIMUM_BYTES_PER_SECOND: u64 = 1024;
const CANDIDATE_CHECK_TIMEOUT: Duration = Duration::from_secs(5);
const INSTALL_METADATA_SCHEMA: u32 = 1;

/// Stable or exact immutable Release selection from a public update command.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReleaseSelection {
    /// GitHub's latest non-draft, non-prerelease Release.
    LatestStable,
    /// One canonical `v` plus SemVer tag, including explicit prereleases.
    Exact(String),
}

impl ReleaseSelection {
    /// Parses an optional exact tag without accepting a branch, commit, or URL.
    pub fn parse(tag: Option<&str>) -> Result<Self, DistributionError> {
        let Some(tag) = tag else {
            return Ok(Self::LatestStable);
        };
        let version = tag
            .strip_prefix('v')
            .ok_or(DistributionError::InvalidSelection)
            .and_then(|value| {
                Version::parse(value).map_err(|_| DistributionError::InvalidSelection)
            })?;
        if tag != format!("v{version}") || !version.build.is_empty() {
            return Err(DistributionError::InvalidSelection);
        }
        Ok(Self::Exact(tag.to_owned()))
    }

    fn asset_url(&self, asset: &str) -> String {
        match self {
            Self::LatestStable => format!("{RELEASE_ORIGIN}/latest/download/{asset}"),
            Self::Exact(tag) => format!("{RELEASE_ORIGIN}/download/{tag}/{asset}"),
        }
    }
}

/// Prepared candidate whose bytes and identity are authenticated before daemon contact.
pub struct PreparedRelease {
    _temporary: TempDir,
    #[cfg(any(unix, windows))]
    candidate: PathBuf,
    manifest: ReleaseManifest,
    artifact: ReleaseArtifact,
}

impl fmt::Debug for PreparedRelease {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PreparedRelease")
            .field("version", &self.manifest.version)
            .field("target", &self.artifact.target)
            .field("temporary", &"[REDACTED]")
            .finish_non_exhaustive()
    }
}

impl PreparedRelease {
    /// Authenticated candidate version.
    #[must_use]
    pub fn version(&self) -> &str {
        &self.manifest.version
    }

    /// Authenticated candidate target.
    #[must_use]
    pub fn target(&self) -> &str {
        &self.artifact.target
    }

    /// Candidate file retained by this owner until activation completes.
    #[cfg(any(unix, windows))]
    #[must_use]
    pub(crate) fn candidate(&self) -> &Path {
        &self.candidate
    }

    /// Authenticated manifest retained for post-activation metadata.
    #[cfg(any(unix, windows))]
    #[must_use]
    pub(crate) const fn manifest(&self) -> &ReleaseManifest {
        &self.manifest
    }
}

/// Content-free failure from the download/candidate boundary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DistributionError {
    /// Exact version selection was not canonical `v` plus SemVer.
    InvalidSelection,
    /// Production release public key has not been configured.
    PublicKeyUnavailable,
    /// Fixed HTTPS fetch failed, redirected excessively, or crossed a bound.
    Fetch,
    /// Signed manifest failed schema or identity validation.
    Manifest,
    /// Detached manifest signature failed authentication.
    Signature,
    /// Downloaded archive did not match its authenticated length or SHA-256.
    Artifact,
    /// Archive inventory, type, or decompressed bound was invalid.
    Archive,
    /// Candidate process failed its side-effect-free self-check.
    Candidate,
    /// Candidate cannot execute on the selected filesystem.
    CandidateExecution,
    /// Candidate is not newer than the running CLI.
    NotNewer,
    /// This release has no supported artifact for the current platform.
    UnsupportedTarget,
    /// A local private staging operation failed.
    Staging,
}

impl fmt::Display for DistributionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::InvalidSelection => "release selection must be a canonical v-prefixed SemVer tag",
            Self::PublicKeyUnavailable => "official release verification key is not configured",
            Self::Fetch => "unable to download bounded bytes from the official Release endpoint",
            Self::Manifest => "signed release manifest is invalid",
            Self::Signature => "release manifest signature is invalid",
            Self::Artifact => "release archive does not match authenticated metadata",
            Self::Archive => "release archive inventory is invalid",
            Self::Candidate => "release candidate self-check failed",
            Self::CandidateExecution => {
                "unable to execute release candidate; check execute permissions and whether the install filesystem is mounted noexec"
            }
            Self::NotNewer => "release candidate is not newer than this voytty binary",
            Self::UnsupportedTarget => {
                "this release has no supported update package for this platform"
            }
            Self::Staging => "unable to stage the verified release candidate",
        })
    }
}

impl std::error::Error for DistributionError {}

impl From<DistributionError> for DaemonError {
    fn from(error: DistributionError) -> Self {
        let kind = match error {
            DistributionError::PublicKeyUnavailable => DomainErrorKind::ReleaseSignatureInvalid,
            DistributionError::Signature => DomainErrorKind::ReleaseSignatureInvalid,
            DistributionError::Manifest | DistributionError::InvalidSelection => {
                DomainErrorKind::ReleaseManifestInvalid
            }
            DistributionError::Artifact
            | DistributionError::Archive
            | DistributionError::Candidate => DomainErrorKind::ReleaseArtifactInvalid,
            DistributionError::Fetch => DomainErrorKind::ReleaseUnavailable,
            DistributionError::NotNewer => DomainErrorKind::UpdateRejected,
            DistributionError::UnsupportedTarget => DomainErrorKind::UnsupportedPlatform,
            DistributionError::Staging | DistributionError::CandidateExecution => {
                DomainErrorKind::PathUnsafe
            }
        };
        Self::new(kind, error.to_string())
    }
}

trait ReleaseFetcher {
    fn fetch(&self, url: &str, maximum: u64) -> Result<Vec<u8>, DistributionError>;
}

#[derive(Clone, Copy)]
struct DownloadPolicy {
    metadata_budget: Duration,
    archive_budget: Duration,
    idle_timeout: Duration,
    retry_delay: Duration,
}

impl Default for DownloadPolicy {
    fn default() -> Self {
        Self {
            metadata_budget: HTTP_METADATA_BUDGET,
            archive_budget: HTTP_ARCHIVE_BUDGET,
            idle_timeout: HTTP_IDLE_TIMEOUT,
            retry_delay: Duration::from_secs(1),
        }
    }
}

enum FetchRuntime {
    Handle(tokio::runtime::Handle),
    Owned(tokio::runtime::Runtime),
}

impl FetchRuntime {
    fn current_or_new() -> Result<Self, DistributionError> {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            return Ok(Self::Handle(handle));
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| DistributionError::Fetch)?;
        Ok(Self::Owned(runtime))
    }

    fn block_on<F: std::future::Future>(&self, future: F) -> F::Output {
        match self {
            Self::Handle(handle) => handle.block_on(future),
            Self::Owned(runtime) => runtime.block_on(future),
        }
    }
}

struct HttpReleaseFetcher {
    client: reqwest::Client,
    runtime: FetchRuntime,
    policy: DownloadPolicy,
}

#[derive(Debug)]
enum FetchFailure {
    Transient,
    Permanent,
}

// Use the same TLS provider for release downloads and the transport.
fn install_tls_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = std::sync::Arc::unwrap_or_clone(iroh::tls::default_provider()).install_default();
    }
}

impl HttpReleaseFetcher {
    fn new() -> Result<Self, DistributionError> {
        install_tls_provider();
        let policy = DownloadPolicy::default();
        let client = reqwest::Client::builder()
            .connect_timeout(HTTP_CONNECT_TIMEOUT)
            .read_timeout(policy.idle_timeout)
            .https_only(true)
            .retry(reqwest::retry::never())
            .redirect(reqwest::redirect::Policy::limited(5))
            .user_agent(concat!("voytty/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| DistributionError::Fetch)?;
        Self::with_client(client, policy)
    }

    fn with_client(
        client: reqwest::Client,
        policy: DownloadPolicy,
    ) -> Result<Self, DistributionError> {
        Ok(Self {
            client,
            runtime: FetchRuntime::current_or_new()?,
            policy,
        })
    }

    async fn attempt(
        &self,
        url: &str,
        maximum: u64,
        remaining: Duration,
    ) -> Result<Vec<u8>, FetchFailure> {
        let mut response = self
            .client
            .get(url)
            .timeout(remaining)
            .send()
            .await
            .map_err(classify_fetch_error)?;
        match response.status().as_u16() {
            200..=299 => {}
            408 | 429 | 500 | 502 | 503 | 504 => return Err(FetchFailure::Transient),
            _ => return Err(FetchFailure::Permanent),
        }
        if response
            .content_length()
            .is_some_and(|length| length > maximum)
        {
            return Err(FetchFailure::Permanent);
        }
        let capacity = usize::try_from(maximum.min(1024 * 1024)).unwrap_or(0);
        let mut bytes = Vec::with_capacity(capacity);
        let mut window = Instant::now();
        let mut window_bytes = 0_u64;
        while let Some(chunk) = response.chunk().await.map_err(|error| {
            if error.is_body() {
                FetchFailure::Transient
            } else {
                classify_fetch_error(error)
            }
        })? {
            if (bytes.len() as u64).saturating_add(chunk.len() as u64) > maximum {
                return Err(FetchFailure::Permanent);
            }
            bytes.extend_from_slice(&chunk);
            window_bytes = window_bytes.saturating_add(chunk.len() as u64);
            let elapsed = window.elapsed();
            if elapsed >= self.policy.idle_timeout {
                if window_bytes as f64 / elapsed.as_secs_f64()
                    < HTTP_MINIMUM_BYTES_PER_SECOND as f64
                {
                    return Err(FetchFailure::Transient);
                }
                window = Instant::now();
                window_bytes = 0;
            }
        }
        Ok(bytes)
    }
}

// Retry network interruption, not certificate failures, invalid URLs or protocol
// restrictions. reqwest's is_connect() alone also includes TLS validation errors.
fn classify_fetch_error(error: reqwest::Error) -> FetchFailure {
    if error.is_timeout() {
        return FetchFailure::Transient;
    }
    // A peer can close before reqwest exposes a response body (IncompleteMessage).
    // Retrying request transport errors is safe for these bounded GETs. Connect
    // failures still need the narrower IO classification below to exclude TLS.
    if error.is_request() && !error.is_connect() {
        return FetchFailure::Transient;
    }
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(&error);
    while let Some(cause) = source {
        if cause.downcast_ref::<io::Error>().is_some_and(|error| {
            matches!(
                error.kind(),
                io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::TimedOut
                    | io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::NotConnected
            )
        }) {
            return FetchFailure::Transient;
        }
        source = cause.source();
    }
    FetchFailure::Permanent
}

async fn fetch_with_retry<F, A>(
    budget: Duration,
    mut delay: Duration,
    mut request: F,
) -> Result<Vec<u8>, DistributionError>
where
    F: FnMut(Duration) -> A,
    A: std::future::Future<Output = Result<Vec<u8>, FetchFailure>>,
{
    // Use the async runtime's clock for both the overall budget and backoff.
    // This is monotonic in production and can be paused in scheduling tests.
    let deadline = tokio::time::Instant::now() + budget;
    for attempt in 0..4 {
        let Some(remaining) = deadline.checked_duration_since(tokio::time::Instant::now()) else {
            break;
        };
        match request(remaining).await {
            Ok(bytes) => return Ok(bytes),
            Err(FetchFailure::Permanent) => break,
            Err(FetchFailure::Transient) => {}
        }
        if attempt == 3 || deadline.saturating_duration_since(tokio::time::Instant::now()) <= delay
        {
            break;
        }
        tokio::time::sleep(delay).await;
        delay *= 2;
    }
    Err(DistributionError::Fetch)
}

impl ReleaseFetcher for HttpReleaseFetcher {
    fn fetch(&self, url: &str, maximum: u64) -> Result<Vec<u8>, DistributionError> {
        let budget = if maximum > 1024 * 1024 {
            self.policy.archive_budget
        } else {
            self.policy.metadata_budget
        };
        self.runtime.block_on(fetch_with_retry(
            budget,
            self.policy.retry_delay,
            |remaining| self.attempt(url, maximum, remaining),
        ))
    }
}

/// Downloads and authenticates a release candidate on a blocking worker.
pub async fn prepare_update(
    selection: ReleaseSelection,
    executable: PathBuf,
    uid: u32,
) -> Result<PreparedRelease, DaemonError> {
    validate_managed_executable(&executable, uid)?;
    let directory = executable
        .parent()
        .ok_or_else(|| DaemonError::from(DistributionError::Staging))?
        .to_path_buf();
    tokio::task::spawn_blocking(move || {
        let fetcher = HttpReleaseFetcher::new()?;
        let public_key = official_release_public_key().map_err(map_release_error)?;
        prepare_with(
            &fetcher,
            &selection,
            &public_key,
            BuildIdentity::current(),
            &directory,
        )
    })
    .await
    .map_err(|_| DaemonError::from(DistributionError::Staging))?
    .map_err(Into::into)
}

/// Produces the current side-effect-free self-check JSON.
pub fn self_check_json() -> Result<String, DaemonError> {
    serde_json::to_string(&ReleaseSelfCheck::current())
        .map(|json| format!("{json}\n"))
        .map_err(|_| DaemonError::from(DistributionError::Candidate))
}

/// Verifies exact manifest/signature files against this binary's embedded identity.
pub fn verify_candidate_files(manifest: &Path, signature: &Path) -> Result<(), DaemonError> {
    let manifest = read_bounded_file(
        manifest,
        u64::try_from(MAX_RELEASE_MANIFEST_BYTES).unwrap_or(u64::MAX),
    )?;
    let signature = read_bounded_file(
        signature,
        u64::try_from(RELEASE_SIGNATURE_BYTES).unwrap_or(u64::MAX),
    )?;
    let verified = voytty_core::release::verify_official_release_manifest(&manifest, &signature)
        .map_err(map_release_error)
        .map_err(DaemonError::from)?;
    verified
        .require_build_identity(&BuildIdentity::current())
        .map(|_| ())
        .map_err(map_release_error)
        .map_err(Into::into)
}

/// Installs this already verified candidate without creating product state.
pub fn install_current_executable(destination: &Path) -> Result<(), DaemonError> {
    require_official_distribution_build(&BuildIdentity::current()).map_err(|_| {
        DaemonError::new(
            DomainErrorKind::PathUnsafe,
            "installation requires an official managed voytty Release build",
        )
    })?;
    let source = std::env::current_exe().map_err(|_| {
        DaemonError::new(
            DomainErrorKind::PathUnsafe,
            "unable to locate verified installer candidate",
        )
    })?;
    let paths = crate::lifecycle::production_user_paths()?;
    voytty_platform::user_state::install_executable(&source, destination, paths.uid())
        .map_err(|error| DaemonError::new(DomainErrorKind::PathUnsafe, error.to_string()))
}

/// Proves the exact executable is both locally safe and an official managed build.
pub(crate) fn validate_managed_executable(path: &Path, uid: u32) -> Result<(), DaemonError> {
    voytty_platform::user_state::validate_owned_executable(path, uid)
        .map_err(|error| DaemonError::new(DomainErrorKind::PathUnsafe, error.to_string()))?;
    require_official_distribution_build(&BuildIdentity::current()).map_err(|_| {
        DaemonError::new(
            DomainErrorKind::PathUnsafe,
            "destructive distribution operations require an official managed voytty Release build",
        )
    })
}

/// Checks an executable against the selected release before or after activation.
#[cfg(any(unix, windows))]
pub(crate) fn verify_update_candidate(
    candidate: &Path,
    manifest: &ReleaseManifest,
) -> Result<(), DaemonError> {
    let artifact = manifest
        .artifact_for_target(BuildIdentity::current().target)
        .map_err(map_release_error)?;
    run_candidate_self_check(candidate)
        .and_then(|self_check| {
            self_check
                .require_artifact(artifact)
                .map_err(map_release_error)
        })
        .map_err(Into::into)
}

/// Refuses an invocation superseded by another executable activation.
#[cfg(any(unix, windows))]
pub(crate) fn verify_updater_executable(executable: &Path) -> Result<(), DaemonError> {
    let observed = run_candidate_self_check(executable).map_err(DaemonError::from)?;
    if observed != ReleaseSelfCheck::current() {
        return Err(DaemonError::new(
            DomainErrorKind::UpdateRejected,
            "installed executable changed while this update was waiting; run update again",
        ));
    }
    Ok(())
}

/// Writes managed install metadata after setup or a successful activation.
pub fn write_install_metadata(
    paths: &UserPaths,
    executable: &Path,
    manifest: Option<&ReleaseManifest>,
) -> Result<(), DaemonError> {
    let build = BuildIdentity::current();
    let (version, target, source_commit, wire_major, state_schema, release_key_id, classification) =
        manifest.map_or_else(
            || {
                (
                    build.version.to_owned(),
                    build.target.to_owned(),
                    build.source_commit.to_owned(),
                    build.wire_major,
                    build.state_schema,
                    build.release_key_id.to_owned(),
                    build.release_classification.to_owned(),
                )
            },
            |manifest| {
                (
                    manifest.version.clone(),
                    build.target.to_owned(),
                    manifest.source_commit.clone(),
                    manifest.wire_major,
                    manifest.state_schema,
                    manifest.public_key_id.clone(),
                    manifest.classification.as_str().to_owned(),
                )
            },
        );
    let metadata = InstallMetadata {
        schema: INSTALL_METADATA_SCHEMA,
        version,
        target,
        source_commit,
        wire_major,
        state_schema,
        release_key_id,
        classification,
        executable: executable.to_string_lossy().into_owned(),
    };
    let raw =
        serde_json::to_vec(&metadata).map_err(|_| DaemonError::from(DistributionError::Staging))?;
    atomic_write(paths.install_metadata(), paths.uid(), |file| {
        file.write_all(&raw)
    })
    .map_err(|error| DaemonError::new(DomainErrorKind::PathUnsafe, error.to_string()))
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct InstallMetadata {
    schema: u32,
    version: String,
    target: String,
    source_commit: String,
    wire_major: u32,
    state_schema: u32,
    release_key_id: String,
    classification: String,
    executable: String,
}

fn prepare_with(
    fetcher: &impl ReleaseFetcher,
    selection: &ReleaseSelection,
    public_key: &[u8; 32],
    current: BuildIdentity,
    staging_directory: &Path,
) -> Result<PreparedRelease, DistributionError> {
    let raw_manifest = fetcher.fetch(
        &selection.asset_url(MANIFEST_ASSET),
        u64::try_from(MAX_RELEASE_MANIFEST_BYTES).unwrap_or(u64::MAX),
    )?;
    let signature = fetcher.fetch(
        &selection.asset_url(SIGNATURE_ASSET),
        u64::try_from(RELEASE_SIGNATURE_BYTES).unwrap_or(u64::MAX),
    )?;
    let manifest = verify_release_manifest(&raw_manifest, &signature, public_key)
        .map_err(map_release_error)?;
    match selection {
        ReleaseSelection::LatestStable
            if manifest.classification != ReleaseClassification::Stable =>
        {
            return Err(DistributionError::Manifest);
        }
        ReleaseSelection::Exact(tag) if tag != &manifest.tag => {
            return Err(DistributionError::Manifest);
        }
        ReleaseSelection::LatestStable | ReleaseSelection::Exact(_) => {}
    }
    manifest
        .require_newer_than(current.version)
        .map_err(map_release_error)?;
    let artifact = manifest
        .artifact_for_target(current.target)
        .map_err(map_release_error)?
        .clone();
    let archive = fetcher.fetch(&artifact.url, artifact.length)?;
    if u64::try_from(archive.len()).ok() != Some(artifact.length)
        || sha256_hex(&archive) != artifact.sha256
    {
        return Err(DistributionError::Artifact);
    }

    // Execute on the same filesystem as the validated installed executable,
    // rather than depending on an executable system temporary directory.
    let mut builder = tempfile::Builder::new();
    builder.prefix(".voytty-update-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let temporary = builder
        .tempdir_in(staging_directory)
        .map_err(|_| DistributionError::Staging)?;
    let candidate = extract_candidate(&archive, temporary.path())?;
    let manifest_path = temporary.path().join(MANIFEST_ASSET);
    let signature_path = temporary.path().join(SIGNATURE_ASSET);
    write_private(&manifest_path, &raw_manifest)?;
    write_private(&signature_path, &signature)?;
    let self_check = run_candidate_self_check(&candidate)?;
    self_check
        .require_artifact(&artifact)
        .map_err(map_release_error)?;
    run_candidate_verification(&candidate, &manifest_path, &signature_path)?;

    Ok(PreparedRelease {
        _temporary: temporary,
        #[cfg(any(unix, windows))]
        candidate,
        manifest,
        artifact,
    })
}

fn extract_candidate(archive: &[u8], directory: &Path) -> Result<PathBuf, DistributionError> {
    let decoder = GzDecoder::new(Cursor::new(archive));
    let mut archive = Archive::new(decoder);
    let entries = archive.entries().map_err(|_| DistributionError::Archive)?;
    let binary_name = if cfg!(windows) {
        "voytty.exe"
    } else {
        "voytty"
    };
    let candidate = directory.join(binary_name);
    let mut found = false;
    for entry in entries {
        let mut entry = entry.map_err(|_| DistributionError::Archive)?;
        if found
            || entry
                .path()
                .map_err(|_| DistributionError::Archive)?
                .as_ref()
                != Path::new(binary_name)
            || !entry.header().entry_type().is_file()
        {
            return Err(DistributionError::Archive);
        }
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o700);
        }
        let mut output = options
            .open(&candidate)
            .map_err(|_| DistributionError::Staging)?;
        let copied = io::copy(
            &mut entry.by_ref().take(MAX_CANDIDATE_BYTES + 1),
            &mut output,
        )
        .map_err(|_| DistributionError::Archive)?;
        if copied == 0 || copied > MAX_CANDIDATE_BYTES {
            return Err(DistributionError::Archive);
        }
        output.sync_all().map_err(|_| DistributionError::Staging)?;
        found = true;
    }
    if !found {
        return Err(DistributionError::Archive);
    }
    Ok(candidate)
}

fn run_candidate_self_check(candidate: &Path) -> Result<ReleaseSelfCheck, DistributionError> {
    let output = run_candidate(candidate, &["--internal-release-self-check"], true)?;
    serde_json::from_slice(&output).map_err(|_| DistributionError::Candidate)
}

fn run_candidate_verification(
    candidate: &Path,
    manifest: &Path,
    signature: &Path,
) -> Result<(), DistributionError> {
    let manifest = manifest.to_str().ok_or(DistributionError::Staging)?;
    let signature = signature.to_str().ok_or(DistributionError::Staging)?;
    run_candidate(
        candidate,
        &["--internal-release-verify", manifest, signature],
        false,
    )
    .map(|_| ())
}

fn run_candidate(
    candidate: &Path,
    arguments: &[&str],
    capture_stdout: bool,
) -> Result<Vec<u8>, DistributionError> {
    let mut output = tempfile::tempfile().map_err(|_| DistributionError::Staging)?;
    let stdout = if capture_stdout {
        Stdio::from(output.try_clone().map_err(|_| DistributionError::Staging)?)
    } else {
        Stdio::null()
    };
    let mut child = Command::new(candidate)
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| {
            if error.kind() == io::ErrorKind::PermissionDenied {
                DistributionError::CandidateExecution
            } else {
                DistributionError::Candidate
            }
        })?;
    let deadline = Instant::now() + CANDIDATE_CHECK_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|_| DistributionError::Candidate)? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(DistributionError::Candidate);
        }
        thread::sleep(Duration::from_millis(10));
    };
    if !status.success() {
        return Err(DistributionError::Candidate);
    }
    if !capture_stdout {
        return Ok(Vec::new());
    }
    output
        .seek(SeekFrom::Start(0))
        .map_err(|_| DistributionError::Candidate)?;
    let mut bytes = Vec::new();
    output
        .take(MAX_SELF_CHECK_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| DistributionError::Candidate)?;
    if u64::try_from(bytes.len()).map_or(true, |length| length > MAX_SELF_CHECK_BYTES) {
        return Err(DistributionError::Candidate);
    }
    Ok(bytes)
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), DistributionError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|_| DistributionError::Staging)?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|_| DistributionError::Staging)
}

fn read_bounded_file(path: &Path, maximum: u64) -> Result<Vec<u8>, DaemonError> {
    let metadata =
        fs::symlink_metadata(path).map_err(|_| DaemonError::from(DistributionError::Staging))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() > maximum {
        return Err(DaemonError::from(DistributionError::Staging));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(metadata.len()).unwrap_or(0));
    File::open(path)
        .and_then(|file| file.take(maximum + 1).read_to_end(&mut bytes))
        .map_err(|_| DaemonError::from(DistributionError::Staging))?;
    if u64::try_from(bytes.len()).map_or(true, |length| length > maximum) {
        return Err(DaemonError::from(DistributionError::Staging));
    }
    Ok(bytes)
}

fn map_release_error(error: ReleaseError) -> DistributionError {
    match error {
        ReleaseError::PublicKeyUnavailable => DistributionError::PublicKeyUnavailable,
        ReleaseError::SignatureInvalid | ReleaseError::SignatureSize => {
            DistributionError::Signature
        }
        ReleaseError::ArtifactSize
        | ReleaseError::ArtifactDigest
        | ReleaseError::ArtifactLocation => DistributionError::Artifact,
        ReleaseError::NotNewer => DistributionError::NotNewer,
        ReleaseError::UnsupportedTarget => DistributionError::UnsupportedTarget,
        ReleaseError::DigestRead => DistributionError::Artifact,
        ReleaseError::ManifestSize
        | ReleaseError::ManifestSyntax
        | ReleaseError::Schema
        | ReleaseError::ReleaseIdentity
        | ReleaseError::InvalidVersion
        | ReleaseError::SourceIdentity
        | ReleaseError::KeyIdentifier
        | ReleaseError::ArtifactInventory
        | ReleaseError::PlatformFloor
        | ReleaseError::BuildIdentityMismatch => DistributionError::Manifest,
    }
}

#[cfg(all(test, unix))]
mod http_tests;

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use std::collections::BTreeMap;

    use ring::signature::{Ed25519KeyPair, KeyPair};
    use voytty_core::release::{
        MINIMUM_GLIBC, MINIMUM_MACOS, RELEASE_BOOTSTRAP_SCHEMA, RELEASE_KEY_ID,
        RELEASE_MANIFEST_SCHEMA, ReleaseBuildIdentity, artifact_filename, immutable_asset_url,
    };

    use super::*;

    struct MapFetcher(BTreeMap<String, Vec<u8>>);

    impl ReleaseFetcher for MapFetcher {
        fn fetch(&self, url: &str, maximum: u64) -> Result<Vec<u8>, DistributionError> {
            let value = self.0.get(url).ok_or(DistributionError::Fetch)?.clone();
            if u64::try_from(value.len()).map_or(true, |length| length > maximum) {
                return Err(DistributionError::Fetch);
            }
            Ok(value)
        }
    }

    fn build_identity(version: &str, target: &str, source_commit: &str) -> ReleaseBuildIdentity {
        ReleaseBuildIdentity {
            version: version.to_owned(),
            target: target.to_owned(),
            source_commit: source_commit.to_owned(),
            wire_major: voytty_core::WIRE_MAJOR,
            state_schema: voytty_core::STATE_SCHEMA_VERSION,
            release_key_id: RELEASE_KEY_ID.to_owned(),
            classification: ReleaseClassification::Stable,
        }
    }

    fn archive_for(self_check: &ReleaseSelfCheck, marker: &Path) -> Vec<u8> {
        let json = serde_json::to_string(self_check).expect("self-check JSON");
        let script = format!(
            "#!/bin/sh\nset -eu\ncase \"$1\" in\n  --internal-release-self-check) printf '%s\\n' '{json}' ;;\n  --internal-release-verify) exit 0 ;;\n  *) exit 2 ;;\nesac\nprintf touched > '{}'\n",
            marker.display()
        );
        let mut compressed = Vec::new();
        {
            let encoder =
                flate2::write::GzEncoder::new(&mut compressed, flate2::Compression::default());
            let mut archive = tar::Builder::new(encoder);
            let mut header = tar::Header::new_gnu();
            header.set_size(u64::try_from(script.len()).expect("script length"));
            header.set_mode(0o700);
            header.set_mtime(0);
            header.set_cksum();
            archive
                .append_data(&mut header, "voytty", script.as_bytes())
                .expect("candidate archive");
            archive
                .into_inner()
                .expect("gzip encoder")
                .finish()
                .expect("gzip finish");
        }
        compressed
    }

    fn fixture() -> (
        MapFetcher,
        ReleaseSelection,
        [u8; 32],
        BuildIdentity,
        tempfile::TempDir,
    ) {
        let temporary = tempfile::tempdir().expect("fixture root");
        let target = BuildIdentity::current().target;
        let version = "9.1.0";
        let tag = "v9.1.0";
        let source_commit = "0123456789abcdef0123456789abcdef01234567";
        let selected_build = build_identity(version, target, source_commit);
        let self_check = ReleaseSelfCheck {
            schema: RELEASE_MANIFEST_SCHEMA,
            product: "voytty".to_owned(),
            build: selected_build.clone(),
        };
        let archive = archive_for(&self_check, &temporary.path().join("candidate-ran"));
        let filename = artifact_filename(target).expect("host target");
        let artifacts = vec![ReleaseArtifact {
            filename: filename.clone(),
            target: target.to_owned(),
            url: immutable_asset_url(tag, &filename),
            length: u64::try_from(archive.len()).expect("archive length"),
            sha256: sha256_hex(&archive),
            minimum_macos: target
                .ends_with("apple-darwin")
                .then(|| MINIMUM_MACOS.to_owned()),
            minimum_glibc: target
                .ends_with("unknown-linux-gnu")
                .then(|| MINIMUM_GLIBC.to_owned()),
            build: selected_build,
        }];
        let manifest = ReleaseManifest {
            schema: RELEASE_MANIFEST_SCHEMA,
            product: "voytty".to_owned(),
            version: version.to_owned(),
            tag: tag.to_owned(),
            classification: ReleaseClassification::Stable,
            source_commit: source_commit.to_owned(),
            released_at: "2026-08-24T12:00:00Z".to_owned(),
            wire_major: voytty_core::WIRE_MAJOR,
            state_schema: voytty_core::STATE_SCHEMA_VERSION,
            bootstrap_schema: RELEASE_BOOTSTRAP_SCHEMA,
            public_key_id: RELEASE_KEY_ID.to_owned(),
            artifacts,
        };
        let pair = Ed25519KeyPair::from_seed_unchecked(&[8; 32]).expect("test key");
        let raw = serde_json::to_vec(&manifest).expect("manifest JSON");
        let signature = pair.sign(&raw).as_ref().to_vec();
        let public_key = pair
            .public_key()
            .as_ref()
            .try_into()
            .expect("public key length");
        let selection = ReleaseSelection::Exact(tag.to_owned());
        let mut values = BTreeMap::new();
        values.insert(selection.asset_url(MANIFEST_ASSET), raw);
        values.insert(selection.asset_url(SIGNATURE_ASSET), signature);
        values.insert(
            manifest
                .artifact_for_target(target)
                .expect("selected artifact")
                .url
                .clone(),
            archive,
        );
        let current = BuildIdentity {
            version: "9.0.0",
            phase: "test",
            target,
            source_commit: "development",
            wire_major: voytty_core::WIRE_MAJOR,
            state_schema: voytty_core::STATE_SCHEMA_VERSION,
            release_key_id: RELEASE_KEY_ID,
            release_classification: "stable",
        };
        (
            MapFetcher(values),
            selection,
            public_key,
            current,
            temporary,
        )
    }

    pub(crate) fn prepare_update_fixture(script: &str) -> PreparedRelease {
        let (mut fetcher, selection, key, current, _temporary) = fixture();
        let manifest_url = selection.asset_url(MANIFEST_ASSET);
        let mut manifest: ReleaseManifest =
            serde_json::from_slice(&fetcher.0[&manifest_url]).expect("fixture manifest");
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        {
            let mut archive = tar::Builder::new(&mut encoder);
            let mut header = tar::Header::new_gnu();
            header.set_size(script.len() as u64);
            header.set_mode(0o700);
            header.set_cksum();
            archive
                .append_data(&mut header, "voytty", script.as_bytes())
                .expect("fixture archive");
            archive.finish().expect("archive finish");
        }
        let archive = encoder.finish().expect("gzip finish");
        let artifact = &mut manifest.artifacts[0];
        artifact.length = archive.len() as u64;
        artifact.sha256 = sha256_hex(&archive);
        fetcher.0.insert(artifact.url.clone(), archive);
        let raw = serde_json::to_vec(&manifest).expect("manifest bytes");
        let signer = Ed25519KeyPair::from_seed_unchecked(&[8; 32]).expect("fixture signer");
        fetcher.0.insert(
            selection.asset_url(SIGNATURE_ASSET),
            signer.sign(&raw).as_ref().to_vec(),
        );
        fetcher.0.insert(manifest_url, raw);
        prepare_with(&fetcher, &selection, &key, current, &std::env::temp_dir())
            .expect("authenticated update fixture")
    }

    pub(crate) fn update_fixture_self_check() -> ReleaseSelfCheck {
        ReleaseSelfCheck {
            schema: RELEASE_MANIFEST_SCHEMA,
            product: "voytty".into(),
            build: build_identity(
                "9.1.0",
                BuildIdentity::current().target,
                "0123456789abcdef0123456789abcdef01234567",
            ),
        }
    }

    #[test]
    fn authenticated_candidate_runs_only_after_manifest_and_archive_match() {
        let (fetcher, selection, public_key, current, temporary) = fixture();

        let prepared = prepare_with(&fetcher, &selection, &public_key, current, temporary.path())
            .expect("prepared release");

        assert_eq!(prepared.version(), "9.1.0");
        assert_eq!(prepared.target(), BuildIdentity::current().target);
        assert!(temporary.path().join("candidate-ran").exists());
    }

    #[test]
    fn candidate_staging_uses_the_selected_directory_and_is_private_and_cleaned() {
        use std::os::unix::fs::PermissionsExt;
        let (fetcher, selection, key, current, temporary) = fixture();
        let prepared = prepare_with(&fetcher, &selection, &key, current, temporary.path())
            .expect("prepared candidate");
        let staging = prepared._temporary.path().to_path_buf();
        assert_eq!(staging.parent(), Some(temporary.path()));
        assert_eq!(
            fs::metadata(&staging)
                .expect("staging metadata")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert!(prepared.candidate.starts_with(&staging));
        drop(prepared);
        assert!(!staging.exists());
    }

    #[test]
    fn denied_candidate_execution_has_an_actionable_diagnostic() {
        use std::os::unix::fs::PermissionsExt;
        let temporary = tempfile::tempdir().expect("fixture");
        let candidate = temporary.path().join("candidate");
        fs::write(&candidate, "#!/bin/sh\nexit 0\n").expect("candidate");
        fs::set_permissions(&candidate, fs::Permissions::from_mode(0o600)).expect("mode");
        let error = run_candidate_self_check(&candidate).expect_err("nonexecutable candidate");
        assert_eq!(error, DistributionError::CandidateExecution);
        assert!(error.to_string().contains("noexec"));
    }

    #[test]
    fn unrelated_targets_do_not_block_update_but_missing_host_target_does() {
        for include_host in [true, false] {
            let (mut fetcher, selection, public_key, current, temporary) = fixture();
            let manifest_url = selection.asset_url(MANIFEST_ASSET);
            let mut manifest: ReleaseManifest =
                serde_json::from_slice(&fetcher.0[&manifest_url]).expect("fixture manifest");
            let mut unrelated = manifest.artifacts[0].clone();
            unrelated.target = "unknown-future-platform".to_owned();
            unrelated.url = "https://example.invalid/unavailable".to_owned();
            unrelated.length = 0;
            if !include_host {
                manifest.artifacts.clear();
            }
            manifest.artifacts.push(unrelated);
            let raw = serde_json::to_vec(&manifest).expect("manifest JSON");
            let pair = Ed25519KeyPair::from_seed_unchecked(&[8; 32]).expect("fixture key");
            let signature = pair.sign(&raw).as_ref().to_vec();
            fetcher.0.insert(manifest_url, raw);
            fetcher
                .0
                .insert(selection.asset_url(SIGNATURE_ASSET), signature);

            let result = prepare_with(&fetcher, &selection, &public_key, current, temporary.path());
            if include_host {
                assert_eq!(result.expect("host-only update").version(), "9.1.0");
                assert!(temporary.path().join("candidate-ran").exists());
            } else {
                assert!(matches!(result, Err(DistributionError::UnsupportedTarget)));
                assert!(!temporary.path().join("candidate-ran").exists());
            }
        }
    }

    #[test]
    fn bad_archive_digest_is_rejected_before_candidate_execution() {
        let (mut fetcher, selection, public_key, current, temporary) = fixture();
        let archive_url = fetcher
            .0
            .keys()
            .find(|url| url.ends_with(".tar.gz"))
            .expect("archive URL")
            .clone();
        fetcher
            .0
            .get_mut(&archive_url)
            .expect("archive bytes")
            .push(0);

        assert!(matches!(
            prepare_with(&fetcher, &selection, &public_key, current, temporary.path()),
            Err(DistributionError::Fetch | DistributionError::Artifact)
        ));
        assert!(!temporary.path().join("candidate-ran").exists());
    }

    #[test]
    fn exact_selection_rejects_branches_urls_and_noncanonical_tags() {
        for invalid in [
            "0.1.2",
            "main",
            "https://example.com/v0.1.2",
            "v01.2.3",
            "v1.2.3+build",
        ] {
            assert_eq!(
                ReleaseSelection::parse(Some(invalid)),
                Err(DistributionError::InvalidSelection)
            );
        }
        assert_eq!(
            ReleaseSelection::parse(None),
            Ok(ReleaseSelection::LatestStable)
        );
        assert_eq!(
            ReleaseSelection::parse(Some("v0.2.0-dev.1")),
            Ok(ReleaseSelection::Exact("v0.2.0-dev.1".to_owned()))
        );
    }
}
