use std::{
    io,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    Method, Request, StatusCode, Uri,
    body::Bytes,
    header::{self, HeaderValue},
    http::uri::Authority,
};
use hyper_util::rt::TokioIo;
use opentelemetry::trace::FutureExt;
use rustls::{ClientConfig, RootCertStore, pki_types::ServerName};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    time::timeout,
};
use tokio_rustls::TlsConnector;
use tokio_tungstenite::{
    WebSocketStream, client_async_with_config,
    tungstenite::{Message, client::IntoClientRequest, protocol::WebSocketConfig},
};
use url::{Host, Url};

use super::{
    CachedViewRequest, CachedViewResponse, IngestRequest, IngestResponse, PATH_FORMAT_HEADER,
    QueryRequest, QueryResult, ReconcileReply, ReconcileRequest, RefreshReply, RootRequest,
    SnapshotResponse, Status, StreamAck, StreamEvent,
    codec::path::FORMAT,
    listener::{certificates, read_token, tls_provider},
    server::MAX_STREAM_MESSAGE,
};
use crate::{
    index::Revision,
    operation_metrics::{Count, Distribution},
    telemetry::{self, Context, KeyValue, Outcome, SpanKind},
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const STREAM_TIMEOUT: Duration = Duration::from_secs(40);
const MAX_RESPONSE: usize = 512 * 1024 * 1024;
const MAX_SEMANTIC_RESPONSE: usize = 1024 * 1024;
const MAX_DIRECT_MFT_RESPONSE: usize = 32 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(
        "API endpoint must be an HTTP(S) origin without credentials, a path, query or fragment"
    )]
    InvalidEndpoint,
    #[error("plaintext API endpoints must use localhost or a loopback address")]
    PlaintextEndpoint,
    #[error("an API CA file requires an HTTPS endpoint")]
    CaRequiresTls,
    #[error("API transport: {0}")]
    Transport(#[from] io::Error),
    #[error("API operation timed out")]
    Timeout,
    #[error("direct MFT loading was cancelled")]
    Cancelled,
    #[error("direct MFT root is starting ({entries_inspected} index entries checked)")]
    DirectStarting { entries_inspected: u64 },
    #[error("direct MFT root is unavailable")]
    DirectUnavailable,
    #[error("direct MFT replacement failed: {0}")]
    DirectRestartFailed(String),
    #[error("direct MFT stream requires a fresh snapshot")]
    DirectResnapshot,
    #[error("direct MFT snapshot exceeds its memory limits")]
    DirectSnapshotLimit,
    #[error("post-mutation reconciliation: {0}")]
    Reconcile(String),
    #[error("post-mutation reconciliation is still running")]
    ReconcileStillRunning,
    #[error("API protocol: {0}")]
    Protocol(String),
    #[error("API returned {status}: {message}")]
    Response {
        status: u16,
        code: String,
        message: String,
    },
    #[error("API stream closed; reconnect from the last applied revision")]
    Disconnected,
    #[error("API stream expected revision {expected:?}, received {received:?}")]
    UnexpectedRevision {
        expected: Revision,
        received: Revision,
    },
}

impl Error {
    pub fn watermark_changed(&self) -> bool {
        matches!(self, Self::Response { status: 409, code, .. } if code == "watermark_changed")
    }
}

fn configured_refresh_scope(
    status: &Status,
    requested: &Path,
) -> Result<Option<(std::path::PathBuf, std::path::PathBuf)>, Error> {
    if !requested.is_absolute()
        || requested
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err(protocol("invalid refresh scope"));
    }
    let mut best: Option<(std::path::PathBuf, std::path::PathBuf, usize)> = None;
    for candidate in &status.roots {
        if candidate.configured != Some(true) {
            continue;
        }
        let root = &candidate.root;
        if !root.is_absolute()
            || root
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return Err(protocol("invalid configured refresh root"));
        }
        let Some(scope) = crate::query::scope_in_root(requested, root) else {
            continue;
        };
        let depth = root.components().count();
        if let Some((previous, _, previous_depth)) = &best {
            if *previous_depth > depth {
                continue;
            }
            if *previous_depth == depth && previous != root {
                return Err(protocol("ambiguous configured refresh roots"));
            }
        }
        best = Some((root.clone(), scope, depth));
    }
    Ok(best.map(|(root, scope, _)| (root, scope)))
}

trait Transport: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Transport for T {}
type Socket = Box<dyn Transport>;

#[derive(Clone)]
pub struct Client {
    identity: Arc<()>,
    in_process: Option<super::Api>,
    direct_stage_directory: Option<std::path::PathBuf>,
    authority: Authority,
    host: String,
    port: u16,
    tls: Option<TlsConnector>,
    token: Option<HeaderValue>,
}

/// Incremental direct-MFT directory paging. Every continuation is tied to the
/// instance returned by the first page; callers can render each page without
/// retaining the entire directory in memory.
pub struct DirectDirectoryPager {
    root: std::path::PathBuf,
    directory: Option<crate::snapshot::EntryId>,
    instance: Option<String>,
    cursor: Option<String>,
    limit: u32,
    done: bool,
    next_poll: Option<tokio::time::Instant>,
}

/// A directory identity is valid only for the reported service instance.
#[derive(Debug, Clone)]
pub struct DirectDirectoryHandle {
    pub root: std::path::PathBuf,
    pub path: std::path::PathBuf,
    pub instance: String,
    pub id: crate::snapshot::EntryId,
    pub continuity: super::direct::mft::DirectContinuity,
}

pub(super) fn validate_direct_entries(
    root: &Path,
    parent: crate::snapshot::EntryId,
    entries: &[crate::index::IndexedEntry],
) -> Result<(), Error> {
    use crate::snapshot::{Bytes, Coverage};
    let mut ids = std::collections::HashSet::with_capacity(entries.len());
    let mut paths = std::collections::HashSet::with_capacity(entries.len());
    for indexed in entries {
        let entry = &indexed.entry;
        let malformed = entry.id.0 == 0
            || entry.id == parent
            || entry.parent != Some(parent)
            || !entry.path.is_absolute()
            || !entry.path.starts_with(root)
            || entry.path == root
            || entry
                .path
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
            || (parent.0 == 1 && entry.path.parent() != Some(root))
            || entry.stale
            || entry.coverage == Coverage::Complete
            || indexed.direct_coverage == Coverage::Complete
            || matches!(entry.subtree_bytes.apparent, Bytes::Known(_))
            || matches!(entry.subtree_bytes.allocated, Bytes::Known(_))
            || !ids.insert(entry.id)
            || !paths.insert(&entry.path);
        if malformed {
            return Err(Error::Protocol("invalid direct MFT page entry".into()));
        }
    }
    Ok(())
}

impl DirectDirectoryPager {
    pub fn new(
        root: std::path::PathBuf,
        directory: Option<crate::snapshot::EntryId>,
        instance: Option<String>,
        limit: u32,
    ) -> Result<Self, Error> {
        if !root.is_absolute()
            || !(1..=super::MAX_QUERY_PAGE).contains(&limit)
            || (directory.is_some() && instance.is_none())
            || instance.as_ref().is_some_and(|value| {
                value.len() != 32 || !value.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
        {
            return Err(Error::Protocol(
                "invalid direct MFT paging parameters".into(),
            ));
        }
        Ok(Self {
            root,
            directory,
            instance,
            cursor: None,
            limit,
            done: false,
            next_poll: None,
        })
    }

    pub fn instance(&self) -> Option<&str> {
        self.instance.as_deref()
    }

    pub fn is_finished(&self) -> bool {
        self.done
    }

    pub async fn next_page(
        &mut self,
        client: &Client,
    ) -> Result<Option<super::direct::mft::QueryPage>, Error> {
        if self.done {
            return Ok(None);
        }
        if let Some(deadline) = self.next_poll {
            tokio::time::sleep_until(deadline).await;
            self.next_poll = None;
        }
        let request = super::direct::mft::DirectDirectoryRequest {
            root: self.root.clone(),
            instance: self.instance.clone(),
            directory: self.directory,
            cursor: self.cursor.clone(),
            limit: self.limit,
        };
        let response = loop {
            match client.direct_mft_directory(&request).await {
                Err(Error::Response {
                    status: 429,
                    ref code,
                    ..
                }) if code == "direct_mft_busy" => {
                    // Do not advance the cursor on contention. Dropping this
                    // future cancels the wait without changing pager state.
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                }
                result => break result?,
            }
        };
        if !response.provisional
            || response.instance.len() != 32
            || !response
                .instance
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
            || self
                .instance
                .as_ref()
                .is_some_and(|instance| instance != &response.instance)
            || response.page.entries.len() > self.limit as usize
            || response.page.next.as_ref().is_some_and(|next| {
                next.len() != 48
                    || !next.bytes().all(|byte| byte.is_ascii_hexdigit())
                    || self.cursor.as_ref() == Some(next)
            })
        {
            return Err(Error::Protocol("invalid or stale direct MFT page".into()));
        }
        validate_direct_entries(
            &self.root,
            self.directory.unwrap_or(crate::snapshot::EntryId(1)),
            &response.page.entries,
        )?;
        self.instance = Some(response.instance);
        self.cursor = response.page.next.clone();
        self.done = self.cursor.is_none();
        if !self.done && response.page.entries.is_empty() {
            self.next_poll =
                Some(tokio::time::Instant::now() + std::time::Duration::from_millis(50));
        }
        Ok(Some(response.page))
    }
}

impl Client {
    /// Connect to an API in this process without opening a network socket.
    pub fn in_process(api: super::Api) -> Self {
        let mut client = Self::new("http://127.0.0.1:8118", None, None)
            .expect("the built-in loopback origin is valid");
        client.in_process = Some(api);
        client
    }

    pub fn new(
        endpoint: &str,
        token_file: Option<&Path>,
        ca_file: Option<&Path>,
    ) -> Result<Self, Error> {
        let endpoint = Url::parse(endpoint).map_err(|_| Error::InvalidEndpoint)?;
        let secure = match endpoint.scheme() {
            "http" => false,
            "https" => true,
            _ => return Err(Error::InvalidEndpoint),
        };
        if !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.path() != "/"
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err(Error::InvalidEndpoint);
        }
        let port = endpoint
            .port_or_known_default()
            .ok_or(Error::InvalidEndpoint)?;
        let host = match endpoint.host().ok_or(Error::InvalidEndpoint)? {
            Host::Domain(host) if secure || host.eq_ignore_ascii_case("localhost") => {
                host.to_owned()
            }
            Host::Ipv4(host) if secure || host.is_loopback() => host.to_string(),
            Host::Ipv6(host) if secure || host.is_loopback() => host.to_string(),
            _ => return Err(Error::PlaintextEndpoint),
        };
        if !secure && ca_file.is_some() {
            return Err(Error::CaRequiresTls);
        }
        let authority = endpoint[url::Position::BeforeHost..url::Position::AfterPort]
            .parse()
            .map_err(|_| Error::InvalidEndpoint)?;
        let token = token_file.map(read_token).transpose()?.map(|token| {
            let bearer = zeroize::Zeroizing::new(format!("Bearer {}", token.as_str()));
            let mut header = HeaderValue::from_str(&bearer).expect("ASCII token");
            header.set_sensitive(true);
            header
        });
        let tls = secure.then(|| build_tls(ca_file)).transpose()?;
        Ok(Self {
            identity: Arc::new(()),
            in_process: None,
            direct_stage_directory: None,
            authority,
            host,
            port,
            tls,
            token,
        })
    }

    pub async fn status(&self) -> Result<Status, Error> {
        self.request(Method::GET, "/v1/status", Bytes::new(), false)
            .await
    }

    /// Resolve a committed indexed directory without admitting a refresh.
    pub async fn existing_index_directory(
        &self,
        requested: &Path,
        canonical: &Path,
        require_existing: bool,
        include_root: bool,
    ) -> Result<Option<super::LocalDirectory>, Error> {
        for attempt in 0..3 {
            match self
                .existing_index_directory_once(requested, canonical, require_existing, include_root)
                .await
            {
                Err(error) if error.watermark_changed() && attempt < 2 => continue,
                result => return result,
            }
        }
        unreachable!("the final attempt returns its result")
    }

    async fn existing_index_directory_once(
        &self,
        requested: &Path,
        canonical: &Path,
        require_existing: bool,
        include_root: bool,
    ) -> Result<Option<super::LocalDirectory>, Error> {
        let status = self.status().await?;
        let selected = status
            .roots
            .iter()
            .filter(|root| {
                [requested, canonical]
                    .into_iter()
                    .any(|path| path.starts_with(&root.root))
            })
            .max_by_key(|root| root.root.components().count());
        let Some(source) = selected else {
            return if require_existing {
                Err(protocol(format!(
                    "{} is outside the service's indexed roots",
                    requested.display()
                )))
            } else {
                Ok(None)
            };
        };
        if source.revision == Revision(0) {
            return if require_existing {
                Err(protocol(format!(
                    "no committed index exists yet for {}",
                    source.root.display()
                )))
            } else {
                Ok(None)
            };
        }
        if !include_root && (requested == source.root || canonical == source.root) {
            return Ok(None);
        }
        let mut id = None;
        for path in [requested, canonical] {
            if path.starts_with(&source.root) {
                id = self
                    .resolve_directory_scope(&source.root, path, status.watermark, 1_000_000)
                    .await?;
                if id.is_some() {
                    break;
                }
            }
        }
        let id = id.ok_or_else(|| {
            protocol(format!(
                "indexed directory {} was not found",
                requested.display()
            ))
        })?;
        let mut request = super::DirectoryRequest {
            root: source.root.clone(),
            directory: None,
            after: None,
            before: None,
            limit: 1,
            watermark: Some(status.watermark),
        };
        let root_entry = self.directory(&request).await?.directory.entry;
        request.directory = Some(id);
        let directory = self.directory(&request).await?.directory.entry;
        Ok(Some(super::LocalDirectory {
            source: root_entry,
            directory,
            revision: status.watermark,
            require_exact_revision: false,
        }))
    }

    /// Resolve a committed indexed directory pinned to its root's committed
    /// revision rather than the global watermark.
    pub async fn existing_root_directory(
        &self,
        requested: &Path,
        canonical: &Path,
        require_existing: bool,
        include_root: bool,
    ) -> Result<Option<super::RootDirectory>, Error> {
        for attempt in 0..3 {
            match self
                .existing_root_directory_once(requested, canonical, require_existing, include_root)
                .await
            {
                Err(error) if error.watermark_changed() && attempt < 2 => continue,
                result => return result,
            }
        }
        unreachable!("the final attempt returns its result")
    }

    async fn existing_root_directory_once(
        &self,
        requested: &Path,
        canonical: &Path,
        require_existing: bool,
        include_root: bool,
    ) -> Result<Option<super::RootDirectory>, Error> {
        let status = self.status().await?;
        let selected = status
            .roots
            .iter()
            .filter(|root| {
                [requested, canonical]
                    .into_iter()
                    .any(|path| path.starts_with(&root.root))
            })
            .max_by_key(|root| root.root.components().count());
        let Some(source) = selected else {
            return if require_existing {
                Err(protocol(format!(
                    "{} is outside the service's indexed roots",
                    requested.display()
                )))
            } else {
                Ok(None)
            };
        };
        if source.revision == Revision(0) {
            return if require_existing {
                Err(protocol(format!(
                    "no committed index exists yet for {}",
                    source.root.display()
                )))
            } else {
                Ok(None)
            };
        }
        if !include_root && (requested == source.root || canonical == source.root) {
            return Ok(None);
        }
        let root_result = self
            .root_query(&super::RootQueryRequest {
                root: source.root.clone(),
                revision: source.revision,
                query: super::Query::ByPath {
                    path: source.root.clone(),
                },
            })
            .await?;
        if root_result.watermark < source.revision {
            return Err(Error::Response {
                status: 409,
                code: "watermark_changed".to_owned(),
                message: format!(
                    "root query watermark {} precedes pinned root revision {}",
                    root_result.watermark.0, source.revision.0
                ),
            });
        }
        let Some(root_entry) = root_result
            .entries
            .into_iter()
            .next()
            .map(|row| row.entry)
            .filter(|entry| {
                entry.kind == crate::snapshot::EntryKind::Directory
                    && entry.parent.is_none()
                    && entry.path == source.root
            })
        else {
            return Err(protocol(format!(
                "indexed root {} was not found",
                source.root.display()
            )));
        };

        let directory = if requested == source.root || canonical == source.root {
            root_entry.clone()
        } else {
            let mut found = None;
            for path in [requested, canonical] {
                if path.starts_with(&source.root) {
                    let result = self
                        .root_query(&super::RootQueryRequest {
                            root: source.root.clone(),
                            revision: source.revision,
                            query: super::Query::ByPath {
                                path: path.to_path_buf(),
                            },
                        })
                        .await?;
                    if result.watermark < source.revision {
                        return Err(Error::Response {
                            status: 409,
                            code: "watermark_changed".to_owned(),
                            message: format!(
                                "root query watermark {} precedes pinned root revision {}",
                                result.watermark.0, source.revision.0
                            ),
                        });
                    }
                    if let Some(entry) = result
                        .entries
                        .into_iter()
                        .next()
                        .map(|row| row.entry)
                        .filter(|entry| entry.kind == crate::snapshot::EntryKind::Directory)
                    {
                        found = Some(entry);
                        break;
                    }
                }
            }
            found.ok_or_else(|| {
                protocol(format!(
                    "indexed directory {} was not found",
                    requested.display()
                ))
            })?
        };

        Ok(Some(super::RootDirectory {
            source: root_entry,
            directory,
            revision: source.revision,
        }))
    }

    /// Find the most specific configured walk root containing a requested
    /// directory, retaining the service's native path spelling.
    pub async fn configured_refresh_scope(
        &self,
        requested: &Path,
    ) -> Result<Option<(std::path::PathBuf, std::path::PathBuf)>, Error> {
        configured_refresh_scope(&self.status().await?, requested)
    }

    /// List direct-MFT scopes registered by this service process.
    pub async fn direct_mft_roots(&self) -> Result<Vec<super::direct::mft::DirectRoot>, Error> {
        let roots: Vec<super::direct::mft::DirectRoot> = self
            .request(Method::GET, "/v2/mft/roots", Bytes::new(), false)
            .await?;
        if roots.len() > super::direct::mft::MAX_DIRECT_ROOTS
            || roots.iter().any(|root| {
                !root.root.is_absolute()
                    || root.root.as_os_str().len() > super::direct::mft::MAX_DIRECT_ROOT_BYTES
                    || root
                        .root
                        .components()
                        .any(|part| matches!(part, std::path::Component::ParentDir))
                    || !root.provisional
                    || root.instance.len() != 32
                    || !root.instance.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
        {
            return Err(Error::Protocol(
                "invalid direct MFT root advertisement".into(),
            ));
        }
        Ok(roots)
    }

    /// Check advertisements only; this does not scan or resolve a directory.
    pub async fn has_direct_mft_scope(&self, path: &Path) -> Result<bool, Error> {
        if !path.is_absolute()
            || path
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return Err(protocol("invalid direct MFT scope"));
        }
        Ok(self
            .direct_mft_roots()
            .await?
            .iter()
            .any(|root| crate::query::scope_in_root(path, &root.root).is_some()))
    }

    /// Resolve a native path within a registered direct-MFT root without
    /// consulting the client's filesystem. Each directory page is bounded;
    /// `max_pages` bounds the whole operation and returns an explicit error
    /// if the caller's work budget is exhausted.
    pub async fn resolve_direct_mft_directory(
        &self,
        path: &Path,
        max_pages: usize,
    ) -> Result<Option<DirectDirectoryHandle>, Error> {
        use std::path::Component;
        if !path.is_absolute()
            || path
                .components()
                .any(|part| matches!(part, Component::ParentDir))
            || !(1..=1_000_000).contains(&max_pages)
        {
            return Err(Error::Protocol(
                "invalid direct MFT path or work budget".into(),
            ));
        }
        let mut selected: Option<(super::direct::mft::DirectRoot, std::path::PathBuf, usize)> =
            None;
        for root in self.direct_mft_roots().await? {
            if !root.root.is_absolute()
                || root
                    .root
                    .components()
                    .any(|part| matches!(part, Component::ParentDir))
            {
                return Err(Error::Protocol(
                    "invalid direct MFT root advertisement".into(),
                ));
            }
            let Some(mapped) = crate::query::scope_in_root(path, &root.root) else {
                continue;
            };
            if !root.provisional
                || root.instance.len() != 32
                || !root.instance.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                return Err(Error::Protocol(
                    "invalid direct MFT root advertisement".into(),
                ));
            }
            let depth = root.root.components().count();
            if let Some((previous, _, previous_depth)) = &selected {
                if *previous_depth > depth {
                    continue;
                }
                if *previous_depth == depth && previous.root != root.root {
                    return Err(Error::Protocol("ambiguous direct MFT roots".into()));
                }
            }
            selected = Some((root, mapped, depth));
        }
        let Some((root, mapped, _)) = selected else {
            return Ok(None);
        };
        match root.startup.phase {
            super::direct::mft::DirectStartupPhase::Starting => {
                return Err(Error::DirectStarting {
                    entries_inspected: root.startup.entries_inspected,
                });
            }
            super::direct::mft::DirectStartupPhase::Failed
            | super::direct::mft::DirectStartupPhase::Stopped => {
                return Err(Error::DirectUnavailable);
            }
            super::direct::mft::DirectStartupPhase::Ready => {}
        }
        let relative = mapped
            .strip_prefix(&root.root)
            .map_err(|_| Error::Protocol("invalid direct MFT scope".into()))?;
        let mut current = root.root.clone();
        let mut id = crate::snapshot::EntryId(1);
        let mut remaining_pages = max_pages;
        for part in relative.components() {
            let Component::Normal(name) = part else {
                return Err(Error::Protocol("invalid direct MFT path component".into()));
            };
            current.push(name);
            let mut pager = DirectDirectoryPager::new(
                root.root.clone(),
                Some(id),
                Some(root.instance.clone()),
                256,
            )?;
            let mut found = None;
            loop {
                if remaining_pages == 0 {
                    return Err(Error::Protocol(
                        "direct MFT path lookup exceeded its page budget".into(),
                    ));
                }
                remaining_pages -= 1;
                let Some(page) = pager.next_page(self).await? else {
                    break;
                };
                for entry in page.entries {
                    if entry.entry.path == current
                        && (entry.entry.kind != crate::snapshot::EntryKind::Directory
                            || found.replace(entry.entry.id).is_some())
                    {
                        return Err(Error::Protocol(
                            "direct MFT path is ambiguous or not a directory".into(),
                        ));
                    }
                }
                if pager.done {
                    break;
                }
            }
            let Some(next) = found else {
                return Ok(None);
            };
            id = next;
        }
        Ok(Some(DirectDirectoryHandle {
            root: root.root,
            path: current,
            instance: root.instance,
            id,
            continuity: root.startup.continuity,
        }))
    }

    /// Wait for a starting direct-MFT root while reporting its measured
    /// verification work. Cancelling drops an in-flight request; no refresh
    /// or server-side scan is started by this read-only operation.
    pub async fn wait_for_direct_mft_directory(
        &self,
        path: &Path,
        max_pages: usize,
        reporter: &dyn crate::loading::LoadingProgressReporter,
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<Option<DirectDirectoryHandle>, Error> {
        async fn wait_for_cancellation(cancelled: &mut impl FnMut() -> bool) {
            loop {
                if cancelled() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        loop {
            let result = tokio::select! {
                biased;
                _ = wait_for_cancellation(&mut cancelled) => return Err(Error::Cancelled),
                result = self.resolve_direct_mft_directory(path, max_pages) => result,
            };
            match result {
                Err(Error::DirectStarting { entries_inspected }) => {
                    reporter.report(crate::loading::LoadingProgress {
                        kind: crate::loading::LoadingKind::RemoteMftRoot,
                        completed: entries_inspected,
                        total: None,
                    });
                    tokio::select! {
                        biased;
                        _ = wait_for_cancellation(&mut cancelled) => return Err(Error::Cancelled),
                        _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                    }
                }
                result => return result,
            }
        }
    }

    pub(crate) fn same_source(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.identity, &other.identity)
    }

    pub fn endpoint(&self) -> String {
        let scheme = if self.tls.is_some() { "https" } else { "http" };
        format!("{scheme}://{}", self.authority)
    }

    /// Whether requests use an in-process transport instead of a network socket.
    pub fn is_in_process(&self) -> bool {
        self.in_process.is_some()
    }

    /// Whether requests target the local host (in-process, `localhost`, or a loopback IP).
    pub fn is_loopback(&self) -> bool {
        self.in_process.is_some()
            || self.host.eq_ignore_ascii_case("localhost")
            || self
                .host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    }

    pub(crate) fn with_direct_stage_directory(mut self, directory: std::path::PathBuf) -> Self {
        self.direct_stage_directory = Some(directory);
        self
    }

    pub(crate) fn direct_stage_directory(&self) -> Option<&Path> {
        self.direct_stage_directory.as_deref()
    }

    pub async fn snapshot(&self, root: &Path) -> Result<SnapshotResponse, Error> {
        self.post("/v1/snapshot", &RootRequest { root: root.into() }, false)
            .await
    }

    pub async fn cached_view(
        &self,
        request: &CachedViewRequest,
    ) -> Result<CachedViewResponse, Error> {
        self.post("/v1/cached-view", request, false).await
    }

    pub async fn ingest(&self, request: &IngestRequest) -> Result<IngestResponse, Error> {
        self.post("/v1/ingest", request, false).await
    }

    /// Download a root snapshot while reporting received bytes.
    /// The callback follows the same bounded cadence as scoped downloads.
    pub async fn snapshot_with_progress(
        &self,
        root: &Path,
        progress: &(dyn Fn(u64, Option<u64>) + Send + Sync),
    ) -> Result<SnapshotResponse, Error> {
        let body = serde_json::to_vec(&RootRequest { root: root.into() }).map_err(protocol)?;
        self.request_with_progress(
            Method::POST,
            "/v1/snapshot",
            body.into(),
            false,
            Some(progress),
        )
        .await
    }

    pub async fn scoped_snapshot(
        &self,
        root: &Path,
        scope: &Path,
    ) -> Result<SnapshotResponse, Error> {
        self.scoped_snapshot_at(root, scope, None).await
    }

    /// Fetch a scope at an expected committed revision, if supplied.
    pub async fn scoped_snapshot_at(
        &self,
        root: &Path,
        scope: &Path,
        watermark: Option<Revision>,
    ) -> Result<SnapshotResponse, Error> {
        self.post(
            "/v1/scoped-snapshot",
            &super::ScopedSnapshotAtRequest {
                root: root.into(),
                scope: scope.into(),
                watermark,
            },
            false,
        )
        .await
    }

    /// Report bytes received while downloading a scoped snapshot response.
    /// The synchronous callback must not block; intermediate reports are
    /// coalesced to at most two per second, with an initial and final report.
    pub async fn scoped_snapshot_at_with_progress(
        &self,
        root: &Path,
        scope: &Path,
        watermark: Option<Revision>,
        progress: &(dyn Fn(u64, Option<u64>) + Send + Sync),
    ) -> Result<SnapshotResponse, Error> {
        let request = super::ScopedSnapshotAtRequest {
            root: root.into(),
            scope: scope.into(),
            watermark,
        };
        let body = serde_json::to_vec(&request).map_err(protocol)?;
        self.request_with_progress(
            Method::POST,
            "/v1/scoped-snapshot",
            body.into(),
            false,
            Some(progress),
        )
        .await
    }

    pub async fn query(&self, query: &QueryRequest) -> Result<QueryResult, Error> {
        self.post("/v1/query", query, false).await
    }

    pub async fn root_query(&self, query: &super::RootQueryRequest) -> Result<QueryResult, Error> {
        self.post("/v1/root-query", query, false).await
    }

    pub async fn index_report(
        &self,
        request: &super::IndexReportRequest,
    ) -> Result<super::IndexReport, Error> {
        self.post("/v1/index-report", request, false).await
    }

    pub(super) async fn freshness_start(
        &self,
        request: &super::freshness_session::Start,
    ) -> Result<super::freshness_session::Started, Error> {
        self.post("/v2/freshness/start", request, false).await
    }

    pub(super) async fn freshness_step(
        &self,
        request: &super::freshness_session::Step,
    ) -> Result<super::freshness_session::FreshnessProgress, Error> {
        self.post("/v2/freshness/step", request, false).await
    }

    pub(super) async fn freshness_close(
        &self,
        request: &super::freshness_session::Close,
    ) -> Result<bool, Error> {
        self.post("/v2/freshness/close", request, false).await
    }

    pub async fn directory(
        &self,
        request: &super::DirectoryRequest,
    ) -> Result<super::DirectoryPage, Error> {
        self.post("/v1/directory", request, false).await
    }

    /// Resolve a directory at one committed watermark, without materializing
    /// the surrounding indexed tree.
    pub async fn resolve_directory_scope(
        &self,
        root: &Path,
        scope: &Path,
        watermark: Revision,
        max_pages: usize,
    ) -> Result<Option<crate::snapshot::EntryId>, Error> {
        use std::path::Component;
        if !root.is_absolute()
            || !(1..=1_000_000).contains(&max_pages)
            || scope
                .components()
                .any(|part| matches!(part, Component::ParentDir))
        {
            return Err(protocol("invalid indexed scope or page budget"));
        }
        let relative = scope
            .strip_prefix(root)
            .map_err(|_| protocol("indexed scope is outside its root"))?;
        if relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
        {
            return Err(protocol("invalid indexed scope"));
        }
        let mut parent = root.to_owned();
        let mut parent_id = None;
        let mut remaining = max_pages;
        let mut components = relative.components();
        loop {
            let child = components.next().map(|part| parent.join(part.as_os_str()));
            if child.is_none() && parent_id.is_some() {
                return Ok(parent_id);
            }
            let mut after = None;
            let found = loop {
                if remaining == 0 {
                    return Err(protocol("indexed scope page budget exhausted"));
                }
                remaining -= 1;
                let request = super::DirectoryRequest {
                    root: root.to_owned(),
                    directory: parent_id,
                    after,
                    before: None,
                    limit: super::MAX_QUERY_PAGE,
                    watermark: Some(watermark),
                };
                let page = self.directory(&request).await?;
                let dir = &page.directory.entry;
                if page.watermark != watermark
                    || dir.path != parent
                    || dir.kind != crate::snapshot::EntryKind::Directory
                    || parent_id.is_some_and(|id| dir.id != id)
                    || (parent_id.is_none() && dir.parent.is_some())
                    || page.children.len() > request.limit as usize
                    || !page
                        .children
                        .windows(2)
                        .all(|pair| pair[0].entry.id < pair[1].entry.id)
                    || page.children.iter().any(|entry| {
                        entry.entry.parent != Some(dir.id)
                            || entry.entry.path.parent() != Some(parent.as_path())
                            || after.is_some_and(|id| entry.entry.id <= id)
                    })
                    || page.next.is_some_and(|id| {
                        page.children.last().map(|entry| entry.entry.id) != Some(id)
                    })
                {
                    return Err(protocol("invalid indexed scope page"));
                }
                let Some(child) = &child else {
                    return Ok(Some(dir.id));
                };
                if let Some(entry) = page
                    .children
                    .iter()
                    .find(|entry| &entry.entry.path == child)
                {
                    if entry.entry.kind != crate::snapshot::EntryKind::Directory {
                        return Ok(None);
                    }
                    break Some(entry.entry.id);
                }
                match page.next {
                    Some(next) if after.is_none_or(|old| next > old) => after = Some(next),
                    Some(_) => return Err(protocol("indexed scope cursor did not advance")),
                    None => break None,
                }
            };
            let Some(id) = found else { return Ok(None) };
            parent_id = Some(id);
            parent = child.expect("a child was selected");
        }
    }

    /// Read one non-authoritative page from the current scan attempt.
    pub async fn preview_directory(
        &self,
        request: &super::PreviewDirectoryRequest,
    ) -> Result<super::PreviewDirectoryPage, Error> {
        self.post("/v2/preview/directory", request, false).await
    }

    /// Resolve a directory inside one provisional publication with bounded
    /// paging. `None` means it has not been observed in this publication.
    pub async fn resolve_preview_scope(
        &self,
        request: &super::PreviewDirectoryRequest,
        scope: &Path,
        max_pages: usize,
    ) -> Result<Option<crate::snapshot::EntryId>, Error> {
        use std::path::Component;
        if !request.root.is_absolute()
            || !(1..=1_000_000).contains(&max_pages)
            || scope
                .components()
                .any(|part| matches!(part, Component::ParentDir))
        {
            return Err(protocol("invalid preview scope or page budget"));
        }
        let relative = scope
            .strip_prefix(&request.root)
            .map_err(|_| protocol("preview scope is outside its root"))?;
        if relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
        {
            return Err(protocol("invalid preview scope"));
        }
        let mut page_request = request.clone();
        page_request.directory = None;
        page_request.after = None;
        page_request.before = None;
        page_request.limit = super::MAX_QUERY_PAGE;
        let mut remaining = max_pages;
        let mut parent_path = request.root.clone();
        let mut parent_id = None;
        let mut components = relative.components().peekable();
        loop {
            let Some(component) = components.next() else {
                if let Some(id) = parent_id {
                    return Ok(Some(id));
                }
                if remaining == 0 {
                    return Err(protocol("preview scope page budget exhausted"));
                }
                let page = self.preview_directory(&page_request).await?;
                if !super::bridge::proxy::valid_preview_page(&page_request, &page) {
                    return Err(protocol("invalid preview scope page"));
                }
                return Ok(Some(page.page.directory.entry.id));
            };
            let child_path = parent_path.join(component.as_os_str());
            let mut after = None;
            let found = loop {
                if remaining == 0 {
                    return Err(protocol("preview scope page budget exhausted"));
                }
                remaining -= 1;
                page_request.directory = parent_id;
                page_request.after = after;
                let page = self.preview_directory(&page_request).await?;
                if !super::bridge::proxy::valid_preview_page(&page_request, &page)
                    || page.page.directory.entry.path != parent_path
                {
                    return Err(protocol("invalid preview scope page"));
                }
                if let Some(child) = page
                    .page
                    .children
                    .iter()
                    .find(|child| child.entry.path == child_path)
                {
                    if child.entry.kind != crate::snapshot::EntryKind::Directory {
                        return Ok(None);
                    }
                    break Some(child.entry.id);
                }
                match page.page.next {
                    Some(next) if after.is_none_or(|old| next > old) => after = Some(next),
                    Some(_) => return Err(protocol("preview scope cursor did not advance")),
                    None => break None,
                }
            };
            let Some(id) = found else {
                return Ok(None);
            };
            parent_id = Some(id);
            parent_path = child_path;
        }
    }

    /// Read a provisional direct-MFT directory page with an opaque cursor.
    pub async fn direct_mft_directory(
        &self,
        request: &super::direct::mft::DirectDirectoryRequest,
    ) -> Result<super::direct::mft::DirectDirectoryReply, Error> {
        self.post("/v2/mft/directory", request, false).await
    }

    /// Revalidate the direct root's established instance and checkpoint.
    pub async fn verify_direct_mft_root(&self, root: &Path, instance: &str) -> Result<(), Error> {
        if !root.is_absolute()
            || instance.len() != 32
            || !instance.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(Error::Protocol(
                "invalid direct MFT verification request".into(),
            ));
        }
        let reply: super::direct::mft::DirectVerifyReply = self
            .post(
                "/v2/mft/verify",
                &super::direct::mft::DirectVerifyRequest {
                    root: root.to_owned(),
                    instance: instance.to_owned(),
                },
                false,
            )
            .await?;
        if reply.instance != instance {
            return Err(Error::Protocol("direct MFT instance changed".into()));
        }
        Ok(())
    }

    pub async fn commit_chunk(
        &self,
        request: super::CommitChunkRequest,
    ) -> Result<super::CommitChunk, Error> {
        self.post("/v1/commit-chunk", &request, false).await
    }

    pub async fn semantic_replay(
        &self,
        request: &super::SemanticReplayRequest,
    ) -> Result<super::SemanticReplayPage, Error> {
        self.post("/v1/semantic-replay", request, false).await
    }

    pub async fn semantic_replay_v2(
        &self,
        request: &super::SemanticReplayRequest,
    ) -> Result<super::SemanticReplayPage, Error> {
        self.post("/v2/semantic-replay", request, false).await
    }

    pub async fn selection_start(
        &self,
        request: &super::SelectionStart,
    ) -> Result<super::SelectionSession, Error> {
        self.post("/v1/selection/start", request, false).await
    }
    pub async fn selection_append(
        &self,
        request: &super::SelectionAppend,
    ) -> Result<super::SelectionOffset, Error> {
        self.post("/v1/selection/append", request, false).await
    }
    pub async fn selection_finish(
        &self,
        request: &super::SelectionSession,
    ) -> Result<crate::index::selection::SelectionResult, Error> {
        self.post("/v1/selection/finish", request, false).await
    }
    pub async fn selection_finish_page(
        &self,
        request: &super::SelectionPageRequest,
    ) -> Result<crate::index::selection::SelectionFinishPage, Error> {
        self.post("/v1/selection/finish-page", request, false).await
    }

    pub async fn selection_page(
        &self,
        request: &super::SelectionPageRequest,
    ) -> Result<crate::index::selection::SelectionPage, Error> {
        self.post("/v1/selection/page", request, false).await
    }
    pub async fn selection_summary_inventory(
        &self,
        request: &super::SelectionInventoryRequest,
    ) -> Result<crate::index::selection::InventoryPage, Error> {
        self.post("/v1/selection/summary-inventory", request, false)
            .await
    }

    pub async fn selection_inventory(
        &self,
        request: &super::SelectionInventoryRequest,
    ) -> Result<crate::index::selection::InventoryPage, Error> {
        self.post("/v1/selection/inventory", request, false).await
    }

    pub async fn selection_measured_inventory(
        &self,
        request: &super::SelectionInventoryRequest,
    ) -> Result<super::SelectionMeasuredInventory, Error> {
        self.post("/v1/selection/measured-inventory", request, false)
            .await
    }

    pub async fn selection_close(&self, request: &super::SelectionSession) -> Result<bool, Error> {
        self.post("/v1/selection/close", request, false).await
    }

    pub async fn scoped_search(
        &self,
        request: &super::ScopedSearchRequest,
    ) -> Result<super::ScopedSearchPage, Error> {
        self.post("/v1/scoped-search", request, false).await
    }

    pub async fn sorted_directory(
        &self,
        request: &super::SortedDirectoryRequest,
    ) -> Result<super::SortedDirectoryPage, Error> {
        self.post("/v1/sorted-directory", request, false).await
    }

    pub async fn root_sorted_directory(
        &self,
        request: &super::RootSortedDirectoryRequest,
    ) -> Result<super::SortedDirectoryPage, Error> {
        self.post("/v1/root-sorted-directory", request, false).await
    }

    pub async fn candidate_session_start(
        &self,
        request: &super::CandidateSessionStart,
    ) -> Result<super::CandidateSession, Error> {
        self.post("/v1/candidate-session/start", request, false)
            .await
    }
    pub async fn candidate_session_build(
        &self,
        request: &super::CandidateBuildRequest,
    ) -> Result<crate::index::candidate_stage::CandidateBuildPage, Error> {
        self.post("/v1/candidate-session/build", request, false)
            .await
    }
    pub async fn candidate_rank_start(
        &self,
        request: &super::CandidateRankStart,
    ) -> Result<super::CandidateRankToken, Error> {
        self.post("/v1/candidate-session/rank-start", request, false)
            .await
    }
    pub async fn candidate_rank(
        &self,
        request: &super::CandidateRankRequest,
    ) -> Result<crate::index::candidate_stage::CandidateRankPage, Error> {
        self.post("/v1/candidate-session/rank", request, false)
            .await
    }
    pub async fn candidate_lookup(
        &self,
        request: &super::CandidateLookupRequest,
    ) -> Result<super::CandidateLookup, Error> {
        self.post("/v1/candidate-session/lookup", request, false)
            .await
    }
    pub async fn candidate_estimate_start(
        &self,
        request: &super::CandidateEstimateStart,
    ) -> Result<super::CandidateEstimateToken, Error> {
        self.post("/v1/candidate-session/estimate-start", request, false)
            .await
    }
    pub async fn candidate_estimate_append(
        &self,
        request: &super::CandidateEstimateAppend,
    ) -> Result<super::CandidateEstimateOffset, Error> {
        self.post("/v1/candidate-session/estimate-append", request, false)
            .await
    }
    pub async fn candidate_estimate(
        &self,
        request: &super::CandidateEstimateRequest,
    ) -> Result<crate::index::candidate_stage::CandidateEstimatePage, Error> {
        self.post("/v1/candidate-session/estimate", request, false)
            .await
    }

    pub async fn candidate_search_start(
        &self,
        request: &super::CandidateSearchStart,
    ) -> Result<super::CandidateSearchToken, Error> {
        self.post("/v1/candidate-session/search-start", request, false)
            .await
    }
    pub async fn candidate_search(
        &self,
        request: &super::CandidateSearchRequest,
    ) -> Result<crate::index::candidate_stage::CandidateSearchPage, Error> {
        self.post("/v1/candidate-session/search", request, false)
            .await
    }

    pub async fn candidate_session_close(
        &self,
        request: &super::CandidateSessionRef,
    ) -> Result<super::CandidateClosed, Error> {
        self.post("/v1/candidate-session/close", request, false)
            .await
    }

    pub async fn type_session_start(
        &self,
        request: &super::TypeSessionStart,
    ) -> Result<super::TypeSession, Error> {
        self.post("/v1/type-session/start", request, false).await
    }
    pub async fn type_session_build(
        &self,
        request: &super::TypeBuildRequest,
    ) -> Result<crate::index::type_stage::TypeBuildPage, Error> {
        self.post("/v1/type-session/build", request, false).await
    }
    pub async fn type_rank_start(
        &self,
        request: &super::TypeRankStart,
    ) -> Result<super::TypeRankToken, Error> {
        self.post("/v1/type-session/rank-start", request, false)
            .await
    }
    pub async fn type_rank(
        &self,
        request: &super::TypeRankRequest,
    ) -> Result<crate::index::type_stage::TypeRankPage, Error> {
        self.post("/v1/type-session/rank", request, false).await
    }
    pub async fn type_lookup(
        &self,
        request: &super::TypeLookupRequest,
    ) -> Result<super::TypeLookup, Error> {
        self.post("/v1/type-session/lookup", request, false).await
    }
    pub async fn type_session_close(
        &self,
        request: &super::TypeSessionRef,
    ) -> Result<super::TypeClosed, Error> {
        self.post("/v1/type-session/close", request, false).await
    }

    pub async fn type_summary(
        &self,
        request: &super::TypeSummaryRequest,
    ) -> Result<super::TypeSummary, Error> {
        self.post("/v1/type-summary", request, false).await
    }

    pub async fn type_members(
        &self,
        request: &super::TypeMembersRequest,
    ) -> Result<super::TypeMembers, Error> {
        self.post("/v1/type-members", request, false).await
    }

    pub async fn refresh(&self, root: &Path) -> Result<RefreshReply, Error> {
        self.post("/v1/refresh", &RootRequest { root: root.into() }, true)
            .await
    }

    /// Admit a new scan, even when the committed root is currently fresh.
    pub async fn force_refresh(&self, root: &Path) -> Result<super::ForceRefreshTicket, Error> {
        self.post(
            "/v1/refresh/force",
            &RootRequest { root: root.into() },
            false,
        )
        .await
    }

    /// Query a forced scan's terminal outcome. Unknown tickets must be treated
    /// as invalid after service restart or bounded-history eviction.
    pub async fn force_refresh_status(
        &self,
        ticket: &super::ForceRefreshTicket,
    ) -> Result<super::ForceRefreshStatus, Error> {
        self.post("/v1/refresh/force-status", ticket, false).await
    }

    /// Request a new direct-source instance. Its ticket reports readiness of
    /// the source, not completion of a scan or a committed index revision.
    pub async fn restart_direct_mft(
        &self,
        root: &Path,
        instance: &str,
    ) -> Result<super::direct::mft::DirectRestartTicket, Error> {
        self.post(
            "/v2/mft/restart",
            &super::direct::mft::DirectVerifyRequest {
                root: root.into(),
                instance: instance.into(),
            },
            false,
        )
        .await
    }

    pub async fn direct_mft_restart_status(
        &self,
        ticket: &super::direct::mft::DirectRestartTicket,
    ) -> Result<super::direct::mft::DirectRestartStatus, Error> {
        self.post("/v2/mft/restart/status", ticket, false).await
    }

    /// Restart the selected direct source and claim its first fresh stream.
    /// This does not page or load any observations from the previous instance.
    pub async fn start_fresh_direct_mft(
        &self,
        requested: &Path,
        reporter: &dyn crate::loading::LoadingProgressReporter,
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<(std::path::PathBuf, std::path::PathBuf, DirectSubscription), Error> {
        use super::direct::mft::{DirectRestartState, DirectStartupPhase};
        if !requested.is_absolute()
            || requested
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return Err(protocol("invalid direct MFT refresh scope"));
        }
        let (root, scope, previous) = loop {
            if cancelled() {
                return Err(Error::Cancelled);
            }
            let roots = self.direct_mft_roots().await?;
            let mut candidates = roots
                .into_iter()
                .filter_map(|candidate| {
                    crate::query::scope_in_root(requested, &candidate.root)
                        .map(|scope| (candidate, scope))
                })
                .collect::<Vec<_>>();
            candidates.sort_by_key(|(candidate, _)| {
                std::cmp::Reverse(candidate.root.components().count())
            });
            let Some((candidate, scope)) = candidates.first() else {
                return Err(Error::DirectUnavailable);
            };
            if candidates.get(1).is_some_and(|(other, _)| {
                other.root != candidate.root
                    && other.root.components().count() == candidate.root.components().count()
            }) {
                return Err(protocol("ambiguous direct MFT refresh roots"));
            }
            match candidate.startup.phase {
                DirectStartupPhase::Ready => {
                    break (
                        candidate.root.clone(),
                        scope.clone(),
                        candidate.instance.clone(),
                    );
                }
                DirectStartupPhase::Starting if candidate.startup.waiting_for_changes => {
                    break (
                        candidate.root.clone(),
                        scope.clone(),
                        candidate.instance.clone(),
                    );
                }
                DirectStartupPhase::Starting => reporter.report(crate::loading::LoadingProgress {
                    kind: crate::loading::LoadingKind::RemoteMftRoot,
                    completed: candidate.startup.entries_inspected,
                    total: None,
                }),
                DirectStartupPhase::Failed | DirectStartupPhase::Stopped => {
                    return Err(Error::DirectUnavailable);
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        let ticket = self.restart_direct_mft(&root, &previous).await?;
        loop {
            if cancelled() {
                return Err(Error::Cancelled);
            }
            let status = self.direct_mft_restart_status(&ticket).await?;
            if status.root != root || status.previous != previous {
                return Err(Error::DirectResnapshot);
            }
            match status.state {
                DirectRestartState::Pending => tokio::time::sleep(Duration::from_millis(100)).await,
                DirectRestartState::Failed { message } => {
                    return Err(Error::DirectRestartFailed(message));
                }
                DirectRestartState::Ready { instance } => {
                    if instance == previous {
                        return Err(Error::DirectResnapshot);
                    }
                    let subscription = self
                        .subscribe_restarted_direct_mft(&root, &instance, &ticket)
                        .await?;
                    return Ok((root, scope, subscription));
                }
            }
        }
    }

    /// Request a full scan after a local mutation and wait for its committed
    /// completion. On a long scan, the server keeps working after reporting
    /// `Error::ReconcileStillRunning`. A live host can keep applying revisions
    /// and verify the affected paths against a later committed snapshot.
    pub async fn reconcile_after_mutation(&self, root: &Path) -> Result<(), Error> {
        self.reconcile_mutation(root, None, false).await
    }

    /// Reconcile a local scan using its configured root spelling.
    pub async fn reconcile_after_local_mutation(&self, root: &Path) -> Result<(), Error> {
        self.reconcile_mutation(root, None, true).await
    }

    /// Force observation after editing or deleting one path.
    pub async fn reconcile_path_after_mutation(
        &self,
        root: &Path,
        path: &Path,
    ) -> Result<(), Error> {
        let relative = dunce::simplified(path)
            .strip_prefix(dunce::simplified(root))
            .map_err(|_| Error::Reconcile("path is outside the selected root".into()))?;
        self.reconcile_mutation(root, Some(relative), false).await
    }

    pub(crate) fn local_endpoint(&self) -> bool {
        self.host.eq_ignore_ascii_case("localhost")
            || self
                .host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    }

    async fn reconcile_mutation(
        &self,
        root: &Path,
        relative: Option<&Path>,
        local_spelling: bool,
    ) -> Result<(), Error> {
        if !telemetry::enabled() {
            return self
                .request_reconciliation(root, relative, local_spelling)
                .await;
        }
        static COUNT: Count = Count::new("zdirstat.reconcile.count", "{request}");
        static DURATION: Distribution = Distribution::seconds("zdirstat.reconcile.duration");
        let start = Instant::now();
        let operation = telemetry::operation("refresh.reconcile");
        let result = self
            .request_reconciliation(root, relative, local_spelling)
            .with_context(operation.context().clone())
            .await;
        let (label, outcome) = match &result {
            Ok(()) => ("committed", Outcome::Success),
            Err(Error::ReconcileStillRunning) => ("in_progress", Outcome::Deferred),
            Err(_) => ("failed", Outcome::Error),
        };
        let attributes = [KeyValue::new("refresh.outcome", label)];
        COUNT.add(1, &attributes);
        DURATION.record(start.elapsed().as_secs_f64(), &attributes);
        operation.finish(outcome);
        result
    }

    async fn request_reconciliation(
        &self,
        root: &Path,
        relative: Option<&Path>,
        local_spelling: bool,
    ) -> Result<(), Error> {
        let status = self.status().await?;
        let exact = status
            .roots
            .iter()
            .find(|entry| entry.configured == Some(true) && entry.root == root);
        let candidate = exact.or_else(|| {
            if !local_spelling {
                return None;
            }
            let mut equivalent = status.roots.iter().filter(|entry| {
                entry.configured == Some(true)
                    && dunce::simplified(&entry.root) == dunce::simplified(root)
            });
            let first = equivalent.next()?;
            equivalent.next().is_none().then_some(first)
        });
        let Some(root) = candidate else {
            return Err(Error::Reconcile(
                "cleanup root is outside the server's configured scope".into(),
            ));
        };
        let path = relative.map(|path| root.root.join(path));
        let request = ReconcileRequest {
            root: root.root.clone(),
            path,
        };
        let admission_deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        loop {
            match self.post("/v1/reconcile", &request, false).await? {
                ReconcileReply::Complete => return Ok(()),
                ReconcileReply::Failed(error) => return Err(Error::Reconcile(error)),
                ReconcileReply::StillRunning => return Err(Error::ReconcileStillRunning),
                ReconcileReply::Busy if tokio::time::Instant::now() < admission_deadline => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                ReconcileReply::Busy => {
                    return Err(Error::Reconcile("refresh queue stayed busy".into()));
                }
            }
        }
    }

    pub async fn search(
        &self,
        request: &super::SearchRequest,
    ) -> Result<crate::query::Page, Error> {
        self.post("/v1/search", request, false).await
    }

    /// Reconnect by passing the last revision the consumer successfully applied.
    pub async fn subscribe(&self, after: Revision) -> Result<Subscription, Error> {
        self.subscribe_mode(after, false, false, None).await
    }

    /// Also receive explicitly provisional scan frames.
    pub async fn subscribe_preview(&self, after: Revision) -> Result<Subscription, Error> {
        self.subscribe_mode(after, false, true, None).await
    }

    /// Preview consumers without a committed replica can acknowledge large
    /// revisions without materializing their contents.
    pub(crate) async fn subscribe_preview_semantic(
        &self,
        after: Revision,
    ) -> Result<Subscription, Error> {
        self.subscribe_mode(after, true, true, None).await
    }

    /// Subscribe with oversized commits announced for bounded semantic replay.
    /// Use `recv_deferred` and acknowledge only after applying each revision.
    pub async fn subscribe_semantic(&self, after: Revision) -> Result<Subscription, Error> {
        self.subscribe_mode(after, true, false, None).await
    }

    /// Subscribe only if the stream belongs to the expected service instance.
    pub async fn subscribe_semantic_bound(
        &self,
        after: Revision,
        instance: &str,
    ) -> Result<Subscription, Error> {
        if instance.len() != 32 || !instance.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(Error::Protocol("invalid stream instance".into()));
        }
        self.subscribe_mode(after, true, false, Some(instance))
            .await
    }

    /// Subscribe before fetching direct-MFT pages; buffer events while the
    /// initial snapshot loads and discard it on any stream error or gap.
    pub async fn subscribe_direct_mft(
        &self,
        root: &Path,
        instance: &str,
    ) -> Result<DirectSubscription, Error> {
        self.subscribe_direct_mft_mode(root, instance, None).await
    }

    /// Claim the first events from a restarted source. The ticket is
    /// single-use and must be claimed before its reservation expires.
    pub async fn subscribe_restarted_direct_mft(
        &self,
        root: &Path,
        instance: &str,
        ticket: &super::direct::mft::DirectRestartTicket,
    ) -> Result<DirectSubscription, Error> {
        if ticket.id.len() != 32 || !ticket.id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(protocol("invalid direct MFT restart ticket"));
        }
        self.subscribe_direct_mft_mode(root, instance, Some(ticket.id.clone()))
            .await
    }

    async fn subscribe_direct_mft_mode(
        &self,
        root: &Path,
        instance: &str,
        restart_ticket: Option<String>,
    ) -> Result<DirectSubscription, Error> {
        let from_start = restart_ticket.is_some();
        if !root.is_absolute()
            || root
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
            || instance.len() != 32
            || !instance.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(protocol("invalid direct MFT stream scope"));
        }
        timeout(CONNECT_TIMEOUT, async {
            let scheme = if self.tls.is_some() { "wss" } else { "ws" };
            let mut request = format!("{scheme}://{}/v2/mft/stream", self.authority)
                .into_client_request()
                .map_err(protocol)?;
            request
                .headers_mut()
                .insert(PATH_FORMAT_HEADER, HeaderValue::from_static(FORMAT));
            if let Some(token) = &self.token {
                request
                    .headers_mut()
                    .insert(header::AUTHORIZATION, token.clone());
            }
            let config = WebSocketConfig::default()
                .max_message_size(Some(MAX_STREAM_MESSAGE))
                .max_frame_size(Some(MAX_STREAM_MESSAGE))
                .max_write_buffer_size(256 * 1024);
            let (mut stream, _) =
                client_async_with_config(request, self.connect().await?, Some(config))
                    .await
                    .map_err(websocket_error)?;
            let open = super::direct::mft::DirectStreamRequest {
                root: root.to_owned(),
                instance: instance.to_owned(),
                restart_ticket,
            };
            stream
                .send(Message::Text(
                    serde_json::to_string(&open).map_err(protocol)?.into(),
                ))
                .await
                .map_err(websocket_error)?;
            let ready = stream.next().await.transpose().map_err(websocket_error)?;
            let Some(Message::Text(ready)) = ready else {
                return Err(Error::DirectResnapshot);
            };
            let ready: DirectReady = serde_json::from_str(&ready).map_err(protocol)?;
            if ready.kind != "ready"
                || ready.instance != instance
                || !ready.resnapshot
                || !ready.provisional
            {
                return Err(Error::DirectResnapshot);
            }
            Ok(DirectSubscription {
                stream,
                root: root.to_owned(),
                instance: instance.to_owned(),
                continuity: ready.continuity,
                sequence: from_start.then_some(0),
                finished: false,
                scan_finished: false,
            })
        })
        .await
        .unwrap_or(Err(Error::Timeout))
    }

    async fn subscribe_mode(
        &self,
        after: Revision,
        semantic: bool,
        preview: bool,
        expected_instance: Option<&str>,
    ) -> Result<Subscription, Error> {
        let operation = telemetry::operation_with_kind(
            "http.client.upgrade",
            &Context::current(),
            SpanKind::Client,
        );
        operation.attribute("http.route", "/v1/stream");
        let result = timeout(CONNECT_TIMEOUT, async {
            let scheme = if self.tls.is_some() { "wss" } else { "ws" };
            let mut request = format!(
                "{scheme}://{}/v1/stream?after={}&semantic={semantic}&preview={preview}",
                self.authority, after.0
            )
            .into_client_request()
            .map_err(protocol)?;
            request
                .headers_mut()
                .insert(PATH_FORMAT_HEADER, HeaderValue::from_static(FORMAT));
            telemetry::inject_trace_context(operation.context(), request.headers_mut());
            if let Some(token) = &self.token {
                request
                    .headers_mut()
                    .insert(header::AUTHORIZATION, token.clone());
            }
            let config = WebSocketConfig::default()
                .max_message_size(Some(MAX_STREAM_MESSAGE))
                .max_frame_size(Some(MAX_STREAM_MESSAGE))
                .max_write_buffer_size(256 * 1024);
            let (stream, response) =
                client_async_with_config(request, self.connect().await?, Some(config))
                    .await
                    .map_err(websocket_error)?;
            if let Some(expected) = expected_instance
                && response
                    .headers()
                    .get(super::STREAM_INSTANCE_HEADER)
                    .and_then(|value| value.to_str().ok())
                    != Some(expected)
            {
                return Err(Error::Protocol("stream service instance changed".into()));
            }
            Ok(Subscription {
                stream,
                received: after,
                pending: None,
                finished: false,
            })
        })
        .await
        .unwrap_or(Err(Error::Timeout));
        operation.finish_result(&result);
        result
    }

    async fn connect(&self) -> Result<Socket, Error> {
        if let Some(api) = &self.in_process {
            if api.stopped() {
                return Err(Error::Disconnected);
            }
            let (client, server) = tokio::io::duplex(64 * 1024);
            let routes = api.routes(None);
            tokio::spawn(super::listener::serve_connection(server, routes));
            return Ok(Box::new(client));
        }
        let stream = timeout(
            CONNECT_TIMEOUT,
            TcpStream::connect((self.host.as_str(), self.port)),
        )
        .await
        .map_err(|_| Error::Timeout)??;
        if self.local_endpoint() && !stream.peer_addr()?.ip().is_loopback() {
            return Err(Error::PlaintextEndpoint);
        }
        stream.set_nodelay(true)?;
        if let Some(tls) = &self.tls {
            let name =
                ServerName::try_from(self.host.clone()).map_err(|_| Error::InvalidEndpoint)?;
            let stream = timeout(CONNECT_TIMEOUT, tls.connect(name, stream))
                .await
                .map_err(|_| Error::Timeout)??;
            return Ok(Box::new(stream));
        }
        Ok(Box::new(stream))
    }

    async fn post<Q: Serialize, R: DeserializeOwned>(
        &self,
        path: &'static str,
        query: &Q,
        allow_busy: bool,
    ) -> Result<R, Error> {
        let bytes = serde_json::to_vec(query).map_err(protocol)?;
        self.request(Method::POST, path, bytes.into(), allow_busy)
            .await
    }

    async fn request<R: DeserializeOwned>(
        &self,
        method: Method,
        path: &'static str,
        body: Bytes,
        allow_busy: bool,
    ) -> Result<R, Error> {
        self.request_with_progress(method, path, body, allow_busy, None)
            .await
    }

    async fn request_with_progress<R: DeserializeOwned>(
        &self,
        method: Method,
        path: &'static str,
        body: Bytes,
        allow_busy: bool,
        progress: Option<&(dyn Fn(u64, Option<u64>) + Send + Sync)>,
    ) -> Result<R, Error> {
        let operation = telemetry::operation_with_kind(
            "http.client.request",
            &Context::current(),
            SpanKind::Client,
        );
        operation.attribute("http.route", path);
        operation.attribute(
            "http.request.method",
            if method == Method::POST {
                "POST"
            } else {
                "GET"
            },
        );
        let result = self
            .send_request(
                method,
                path,
                body,
                allow_busy,
                operation.context(),
                progress,
            )
            .await;
        operation.finish_result(&result);
        result
    }

    async fn send_request<R: DeserializeOwned>(
        &self,
        method: Method,
        path: &'static str,
        body: Bytes,
        allow_busy: bool,
        context: &Context,
        progress: Option<&(dyn Fn(u64, Option<u64>) + Send + Sync)>,
    ) -> Result<R, Error> {
        static RESPONSES: Count = Count::new("zdirstat.http.client.responses", "{response}");
        let (activity, activity_rx) = tokio::sync::watch::channel(0_u64);
        let request = async {
            let uri: Uri = path.parse().map_err(protocol)?;
            let mut request = Request::builder()
                .method(method)
                .uri(uri)
                .header(header::HOST, self.authority.as_str())
                .header(header::ACCEPT, "application/json")
                .header(header::CONTENT_TYPE, "application/json");
            request = request.header(PATH_FORMAT_HEADER, FORMAT);
            if let Some(token) = &self.token {
                request = request.header(header::AUTHORIZATION, token.clone());
            }
            let mut request = request.body(Full::new(body)).map_err(protocol)?;
            telemetry::inject_trace_context(context, request.headers_mut());
            let (mut sender, connection) =
                hyper::client::conn::http1::handshake(TokioIo::new(self.connect().await?))
                    .await
                    .map_err(protocol)?;
            let result = async {
                let response = sender.send_request(request).await.map_err(http_error)?;
                let status = response.status();
                let response_limit = match path {
                    "/v1/semantic-replay" | "/v2/semantic-replay" => MAX_SEMANTIC_RESPONSE,
                    "/v2/mft/roots" | "/v2/mft/directory" | "/v2/mft/verify" => {
                        MAX_DIRECT_MFT_RESPONSE
                    }
                    _ => MAX_RESPONSE,
                };
                let length = response
                    .headers()
                    .get(header::CONTENT_LENGTH)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.parse::<u64>().ok());
                if progress.is_some()
                    && status.is_success()
                    && length.is_some_and(|length| length > response_limit as u64)
                {
                    return Err(protocol("response length limit exceeded"));
                }
                let mut body = Limited::new(response.into_body(), response_limit);
                let bytes = if let Some(progress) = progress.filter(|_| status.is_success()) {
                    use crate::flow::{InputFlowThrottle, TimedGate};
                    let mut bytes = Vec::new();
                    let now = Instant::now();
                    let mut gate = TimedGate::new(Duration::from_millis(500), now);
                    gate.changed();
                    let _ = gate.take_ready(now);
                    let mut last_reported = 0;
                    progress(0, length);
                    while let Some(frame) = body.frame().await {
                        let frame = frame.map_err(protocol)?;
                        if let Ok(data) = frame.into_data() {
                            bytes.try_reserve(data.len()).map_err(protocol)?;
                            bytes.extend_from_slice(&data);
                            let completed = bytes.len() as u64;
                            activity.send_replace(completed);
                            gate.changed();
                            if gate.take_ready(Instant::now()) {
                                progress(completed, length.filter(|total| completed <= *total));
                                last_reported = completed;
                            }
                        }
                    }
                    let completed = bytes.len() as u64;
                    if completed != last_reported {
                        progress(completed, length.filter(|total| completed <= *total));
                    }
                    Bytes::from(bytes)
                } else {
                    body.collect().await.map_err(protocol)?.to_bytes()
                };
                Ok::<_, Error>((status, bytes))
            };
            tokio::pin!(connection, result);
            tokio::select! {
                response = &mut result => response,
                done = &mut connection => {
                    done.map_err(http_error)?;
                    result.await
                }
            }
        };
        let response = if progress.is_some() {
            crate::loading::timeout_on_inactivity(
                REQUEST_TIMEOUT,
                REQUEST_TIMEOUT,
                activity_rx,
                request,
            )
            .await
            .map_err(|_| Error::Timeout)??
        } else {
            timeout(REQUEST_TIMEOUT, request)
                .await
                .map_err(|_| Error::Timeout)??
        };
        let (status, bytes) = response;
        RESPONSES.add(
            1,
            &[
                KeyValue::new("http.route", path),
                KeyValue::new("http.response.status_code", i64::from(status.as_u16())),
            ],
        );
        if status.is_success() || (allow_busy && status == StatusCode::TOO_MANY_REQUESTS) {
            return serde_json::from_slice(&bytes).map_err(protocol);
        }
        #[derive(Deserialize)]
        struct ApiFailure {
            code: String,
            message: String,
        }
        let failure = serde_json::from_slice(&bytes).unwrap_or_else(|_| ApiFailure {
            code: "http_error".into(),
            message: status.canonical_reason().unwrap_or("request failed").into(),
        });
        Err(Error::Response {
            status: status.as_u16(),
            code: failure.code,
            message: failure.message,
        })
    }
}

fn build_tls(ca_file: Option<&Path>) -> Result<TlsConnector, Error> {
    let mut trust = RootCertStore::empty();
    if let Some(path) = ca_file {
        for cert in certificates(path)? {
            trust.add(cert).map_err(protocol)?;
        }
    } else {
        trust.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    }
    let config = ClientConfig::builder_with_provider(tls_provider())
        .with_safe_default_protocol_versions()
        .map_err(protocol)?
        .with_root_certificates(trust)
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

fn protocol(error: impl std::fmt::Display) -> Error {
    Error::Protocol(error.to_string())
}

fn http_error(error: hyper::Error) -> Error {
    if error.is_closed() || error.is_canceled() || error.is_incomplete_message() {
        Error::Disconnected
    } else {
        protocol(error)
    }
}

fn websocket_error(error: tokio_tungstenite::tungstenite::Error) -> Error {
    use tokio_tungstenite::tungstenite::Error as WsError;
    match error {
        WsError::Http(response) => Error::Response {
            status: response.status().as_u16(),
            code: "websocket_upgrade".into(),
            message: response
                .status()
                .canonical_reason()
                .unwrap_or("WebSocket upgrade failed")
                .into(),
        },
        WsError::ConnectionClosed
        | WsError::AlreadyClosed
        | WsError::Io(_)
        | WsError::Protocol(
            tokio_tungstenite::tungstenite::error::ProtocolError::ResetWithoutClosingHandshake,
        ) => Error::Disconnected,
        other => protocol(other),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DirectReady {
    #[serde(rename = "type")]
    kind: String,
    instance: String,
    resnapshot: bool,
    provisional: bool,
    #[serde(default)]
    continuity: super::direct::mft::DirectContinuity,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DirectFrame {
    instance: String,
    event: super::direct::live::DirectLiveEvent,
}

pub struct DirectSubscription {
    stream: WebSocketStream<Socket>,
    root: std::path::PathBuf,
    instance: String,
    continuity: super::direct::mft::DirectContinuity,
    sequence: Option<u64>,
    finished: bool,
    scan_finished: bool,
}

impl DirectSubscription {
    pub fn instance(&self) -> &str {
        &self.instance
    }
    pub fn continuity(&self) -> super::direct::mft::DirectContinuity {
        self.continuity
    }
    /// A returned batch is provisional. `Finished` marks the end of initial
    /// discovery; keep receiving to detect later invalidation. Any error
    /// requires reopening both the stream and directory snapshot.
    pub async fn recv(&mut self) -> Result<super::direct::live::DirectLiveEvent, Error> {
        if self.finished {
            return Err(Error::DirectResnapshot);
        }
        let result = self.receive().await;
        if result.is_err() {
            self.finished = true;
        }
        result
    }

    async fn receive(&mut self) -> Result<super::direct::live::DirectLiveEvent, Error> {
        loop {
            match timeout(STREAM_TIMEOUT, self.stream.next())
                .await
                .map_err(|_| Error::Timeout)?
                .transpose()
                .map_err(websocket_error)?
            {
                Some(Message::Text(text)) => {
                    let value: serde_json::Value = serde_json::from_str(&text).map_err(protocol)?;
                    if value.get("type").and_then(|kind| kind.as_str()) == Some("resnapshot") {
                        return Err(Error::DirectResnapshot);
                    }
                    let frame: DirectFrame = serde_json::from_value(value).map_err(protocol)?;
                    if frame.instance != self.instance {
                        return Err(Error::DirectResnapshot);
                    }
                    validate_direct_live_event(&self.root, &mut self.sequence, &frame.event)?;
                    if self.scan_finished
                        && matches!(
                            frame.event,
                            super::direct::live::DirectLiveEvent::Finished { .. }
                        )
                    {
                        return Err(Error::DirectResnapshot);
                    }
                    if matches!(
                        frame.event,
                        super::direct::live::DirectLiveEvent::Finished { .. }
                    ) {
                        self.scan_finished = true;
                    }
                    return Ok(frame.event);
                }
                Some(Message::Ping(_)) => self.stream.flush().await.map_err(websocket_error)?,
                Some(Message::Pong(_)) => {}
                // Older services close normally after their Finished frame.
                // Let callers retain periodic verification for those peers.
                Some(Message::Close(_)) if self.scan_finished => return Err(Error::Disconnected),
                _ => return Err(Error::DirectResnapshot),
            }
        }
    }
}

fn validate_direct_live_event(
    root: &Path,
    last: &mut Option<u64>,
    event: &super::direct::live::DirectLiveEvent,
) -> Result<(), Error> {
    use super::direct::live::DirectLiveEvent;
    use crate::snapshot::{Bytes, Coverage};
    match event {
        DirectLiveEvent::Invalidated { .. } => Err(Error::DirectResnapshot),
        DirectLiveEvent::Finished { sequence } => {
            if last.is_some_and(|last| last != *sequence) {
                return Err(Error::DirectResnapshot);
            }
            *last = Some(*sequence);
            Ok(())
        }
        DirectLiveEvent::Batch {
            sequence,
            entries,
            directories,
        } => {
            if *sequence == 0
                || (entries.is_empty() && directories.is_empty())
                || entries.len() > super::direct::live::MAX_BATCH_ITEMS
                || directories.len() > super::direct::live::MAX_DIRECTORY_UPDATES
                || super::direct::live::validate_entry_bytes(entries).is_err()
                || last.is_some_and(|last| last.checked_add(1) != Some(*sequence))
            {
                return Err(Error::DirectResnapshot);
            }
            let mut ids = std::collections::HashSet::with_capacity(entries.len());
            let mut paths = std::collections::HashSet::with_capacity(entries.len());
            for indexed in entries {
                let entry = &indexed.entry;
                if entry.id.0 == 0
                    || entry
                        .parent
                        .is_none_or(|parent| parent.0 == 0 || parent == entry.id)
                    || !entry.path.is_absolute()
                    || !entry.path.starts_with(root)
                    || entry.path == root
                    || entry
                        .path
                        .components()
                        .any(|part| matches!(part, std::path::Component::ParentDir))
                    || entry.stale
                    || entry.coverage == Coverage::Complete
                    || indexed.direct_coverage == Coverage::Complete
                    || matches!(entry.subtree_bytes.apparent, Bytes::Known(_))
                    || matches!(entry.subtree_bytes.allocated, Bytes::Known(_))
                    || !ids.insert(entry.id)
                    || !paths.insert(&entry.path)
                {
                    return Err(Error::DirectResnapshot);
                }
            }
            let mut directory_ids = std::collections::HashSet::with_capacity(directories.len());
            for directory in directories {
                if directory.id.0 == 0
                    || !directory_ids.insert(directory.id)
                    || matches!(directory.subtree_bytes.apparent, Bytes::Known(_))
                    || matches!(directory.subtree_bytes.allocated, Bytes::Known(_))
                {
                    return Err(Error::DirectResnapshot);
                }
            }
            *last = Some(*sequence);
            Ok(())
        }
    }
}

pub struct Subscription {
    stream: WebSocketStream<Socket>,
    received: Revision,
    pending: Option<Revision>,
    finished: bool,
}

impl Subscription {
    /// Receive in wire order. The consumer persists its own watermark after applying a commit.
    pub async fn recv(&mut self) -> Result<StreamEvent, Error> {
        let event = self.recv_deferred().await?;
        if let StreamEvent::Commit { commit } = &event {
            self.acknowledge(commit.revision).await?;
        }
        Ok(event)
    }

    /// Receive a revision without acknowledging it. A caller must apply the
    /// complete commit and acknowledge it before receiving another event.
    pub async fn recv_deferred(&mut self) -> Result<StreamEvent, Error> {
        if self.finished {
            return Err(Error::Disconnected);
        }
        if self.pending.is_some() {
            return Err(protocol("a committed revision is awaiting acknowledgement"));
        }
        timeout(STREAM_TIMEOUT, self.receive())
            .await
            .map_err(|_| Error::Timeout)?
    }

    /// Acknowledge exactly the pending revision after successful application.
    pub async fn acknowledge(&mut self, revision: Revision) -> Result<(), Error> {
        if self.pending != Some(revision) {
            return Err(protocol(
                "acknowledgement does not match the pending revision",
            ));
        }
        let ack = serde_json::to_string(&StreamAck { ack: revision }).map_err(protocol)?;
        timeout(STREAM_TIMEOUT, self.stream.send(Message::Text(ack.into())))
            .await
            .map_err(|_| Error::Timeout)?
            .map_err(websocket_error)?;
        self.received = revision;
        self.pending = None;
        Ok(())
    }

    /// Renew a paged revision's delivery deadline without acknowledging it.
    pub async fn replay_progress(&mut self, revision: Revision, ordinal: u64) -> Result<(), Error> {
        if self.pending != Some(revision) {
            return Err(protocol(
                "replay progress does not match the pending revision",
            ));
        }
        let message = serde_json::to_string(&super::StreamReplayProgress {
            progress: revision,
            ordinal,
        })
        .map_err(protocol)?;
        timeout(
            STREAM_TIMEOUT,
            self.stream.send(Message::Text(message.into())),
        )
        .await
        .map_err(|_| Error::Timeout)?
        .map_err(websocket_error)
    }

    async fn receive(&mut self) -> Result<StreamEvent, Error> {
        loop {
            match self
                .stream
                .next()
                .await
                .transpose()
                .map_err(websocket_error)?
            {
                Some(Message::Text(text)) => {
                    let event: StreamEvent =
                        serde_json::from_str(text.as_str()).map_err(protocol)?;
                    match &event {
                        StreamEvent::Commit { commit } => {
                            let expected = Revision(self.received.0.saturating_add(1));
                            if commit.revision != expected {
                                self.finished = true;
                                return Err(Error::UnexpectedRevision {
                                    expected,
                                    received: commit.revision,
                                });
                            }
                            self.pending = Some(commit.revision);
                        }
                        StreamEvent::CommitPaged { revision } => {
                            let expected = Revision(self.received.0.saturating_add(1));
                            if *revision != expected {
                                self.finished = true;
                                return Err(Error::UnexpectedRevision {
                                    expected,
                                    received: *revision,
                                });
                            }
                            self.pending = Some(*revision);
                        }
                        StreamEvent::Resnapshot { .. } => self.finished = true,
                        _ => {}
                    }
                    return Ok(event);
                }
                Some(Message::Ping(_)) => self.stream.flush().await.map_err(websocket_error)?,
                Some(Message::Pong(_)) => {}
                Some(Message::Close(_)) | None => return Err(Error::Disconnected),
                Some(_) => return Err(protocol("expected a JSON text frame")),
            }
        }
    }
}

#[cfg(test)]
mod direct_page_validation_tests {
    use super::*;
    use crate::{
        api::direct::mft::{LinkIdentity, ObservedLink},
        scan::Observation,
        snapshot::{ByteSizes, Bytes, Coverage, EntryId, EntryKind},
    };

    #[tokio::test]
    async fn direct_subscription_accepts_ordered_updates_after_discovery_and_rejects_gaps() {
        use super::super::direct::live::DirectLiveEvent;
        let fixture_dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture_dir.path()).unwrap();
        let observation = fixture(&root);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let instance = "a".repeat(32);
        let server_instance = instance.clone();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
            assert!(matches!(socket.next().await, Some(Ok(Message::Text(_)))));
            let ready = serde_json::json!({"type":"ready", "instance":server_instance,
                "resnapshot":true, "provisional":true, "continuity":"observed"});
            socket
                .send(Message::Text(ready.to_string().into()))
                .await
                .unwrap();
            for event in [
                DirectLiveEvent::Finished { sequence: 5 },
                DirectLiveEvent::Batch {
                    sequence: 6,
                    entries: vec![observation.clone()],
                    directories: Vec::new(),
                },
                DirectLiveEvent::Batch {
                    sequence: 8,
                    entries: vec![observation],
                    directories: Vec::new(),
                },
            ] {
                let frame = serde_json::json!({"instance":server_instance, "event":event});
                socket
                    .send(Message::Text(frame.to_string().into()))
                    .await
                    .unwrap();
            }
        });
        let client = Client::new(&format!("http://{address}"), None, None).unwrap();
        let mut stream = client.subscribe_direct_mft(&root, &instance).await.unwrap();
        assert!(matches!(
            stream.recv().await.unwrap(),
            DirectLiveEvent::Finished { sequence: 5 }
        ));
        assert!(matches!(
            stream.recv().await.unwrap(),
            DirectLiveEvent::Batch { sequence: 6, .. }
        ));
        assert!(matches!(stream.recv().await, Err(Error::DirectResnapshot)));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn legacy_direct_server_close_after_finished_is_distinct_from_invalidation() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let instance = "a".repeat(32);
        let server_instance = instance.clone();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
            assert!(matches!(socket.next().await, Some(Ok(Message::Text(_)))));
            let ready = serde_json::json!({"type":"ready", "instance":server_instance,
                "resnapshot":true, "provisional":true, "continuity":"unknown"});
            socket
                .send(Message::Text(ready.to_string().into()))
                .await
                .unwrap();
            let finished = serde_json::json!({"instance":server_instance, "event":{"type":"finished", "sequence":0}});
            socket
                .send(Message::Text(finished.to_string().into()))
                .await
                .unwrap();
            socket.close(None).await.unwrap();
        });
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let client = Client::new(&format!("http://{address}"), None, None).unwrap();
        let mut stream = client.subscribe_direct_mft(&root, &instance).await.unwrap();
        assert!(matches!(
            stream.recv().await.unwrap(),
            super::super::direct::live::DirectLiveEvent::Finished { sequence: 0 }
        ));
        assert!(matches!(stream.recv().await, Err(Error::Disconnected)));
        server.await.unwrap();
    }

    #[test]
    fn refresh_scope_uses_the_deepest_configured_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let nested = root.join("nested");
        let requested = nested.join("child");
        let root_status = |path, configured| super::super::RootStatus {
            root: path,
            configured,
            revision: Revision(0),
            reference_at: None,
        };
        let status = Status {
            pid: 1,
            watermark: Revision(0),
            progress: Vec::new(),
            roots: vec![
                root_status(root.clone(), Some(true)),
                root_status(nested.clone(), Some(true)),
                root_status(requested.clone(), Some(false)),
            ],
        };
        assert_eq!(
            configured_refresh_scope(&status, &requested).unwrap(),
            Some((nested, requested))
        );
        assert!(
            configured_refresh_scope(&status, &temp.path().join("outside"))
                .unwrap()
                .is_none()
        );
        assert!(configured_refresh_scope(&status, &root.join("..").join("outside")).is_err());
    }

    fn fixture(root: &Path) -> crate::index::IndexedEntry {
        ObservedLink {
            id: 2,
            parent_id: 1,
            link: LinkIdentity {
                parent: 1,
                reference: 2,
                name: "child".into(),
            },
            observation: Observation {
                path: root.join("child"),
                kind: EntryKind::File,
                object: None,
                links: None,
                bytes: ByteSizes {
                    apparent: Bytes::Known(3),
                    allocated: Bytes::Known(4),
                },
                observed_at: std::time::SystemTime::UNIX_EPOCH,
                modified_at: None,
                created_at: None,
            },
        }
        .into_provisional_indexed()
    }

    #[test]
    fn rejects_out_of_scope_duplicate_and_falsely_complete_entries() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let valid = fixture(&root);
        assert!(validate_direct_entries(&root, EntryId(1), std::slice::from_ref(&valid)).is_ok());
        let mut bad = valid.clone();
        bad.entry.path = root.join("..").join("outside");
        assert!(validate_direct_entries(&root, EntryId(1), &[bad]).is_err());
        let mut bad = valid.clone();
        bad.entry.parent = Some(EntryId(7));
        assert!(validate_direct_entries(&root, EntryId(1), &[bad]).is_err());
        let mut bad = valid.clone();
        bad.entry.coverage = Coverage::Complete;
        assert!(validate_direct_entries(&root, EntryId(1), &[bad]).is_err());
        let mut bad = valid.clone();
        bad.entry.subtree_bytes.apparent = Bytes::Known(3);
        assert!(validate_direct_entries(&root, EntryId(1), &[bad]).is_err());
        assert!(validate_direct_entries(&root, EntryId(1), &[valid.clone(), valid]).is_err());
    }

    #[test]
    fn direct_live_rejects_gaps_invalidations_and_out_of_scope_entries() {
        use super::super::direct::live::DirectLiveEvent;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let entry = fixture(&root);
        let mut from_start = Some(0);
        assert!(matches!(
            validate_direct_live_event(
                &root,
                &mut from_start,
                &DirectLiveEvent::Batch {
                    sequence: 2,
                    entries: vec![entry.clone()],
                    directories: Vec::new(),
                },
            ),
            Err(Error::DirectResnapshot)
        ));
        let mut sequence = None;
        assert!(
            validate_direct_live_event(
                &root,
                &mut sequence,
                &DirectLiveEvent::Batch {
                    sequence: 12,
                    entries: vec![entry.clone()],
                    directories: Vec::new(),
                }
            )
            .is_ok()
        );
        assert!(matches!(
            validate_direct_live_event(
                &root,
                &mut sequence,
                &DirectLiveEvent::Batch {
                    sequence: 14,
                    entries: vec![entry.clone()],
                    directories: Vec::new(),
                }
            ),
            Err(Error::DirectResnapshot)
        ));
        assert!(matches!(
            validate_direct_live_event(
                &root,
                &mut sequence,
                &DirectLiveEvent::Finished { sequence: 13 }
            ),
            Err(Error::DirectResnapshot)
        ));
        assert!(matches!(
            validate_direct_live_event(
                &root,
                &mut sequence,
                &DirectLiveEvent::Invalidated { sequence: 12 }
            ),
            Err(Error::DirectResnapshot)
        ));
        let mut bad = entry;
        bad.entry.path = root.join("..").join("outside");
        assert!(matches!(
            validate_direct_live_event(
                &root,
                &mut sequence,
                &DirectLiveEvent::Batch {
                    sequence: 13,
                    entries: vec![bad],
                    directories: Vec::new(),
                }
            ),
            Err(Error::DirectResnapshot)
        ));
        assert_eq!(sequence, Some(12));
        let mut directory = super::super::direct::mft::DirectoryProgress {
            id: EntryId(1),
            descendants: Default::default(),
            subtree_bytes: ByteSizes {
                apparent: Bytes::Partial(3),
                allocated: Bytes::Unknown,
            },
        };
        assert!(
            validate_direct_live_event(
                &root,
                &mut sequence,
                &DirectLiveEvent::Batch {
                    sequence: 13,
                    entries: Vec::new(),
                    directories: vec![directory.clone()],
                }
            )
            .is_ok()
        );
        directory.subtree_bytes.apparent = Bytes::Known(3);
        assert!(matches!(
            validate_direct_live_event(
                &root,
                &mut sequence,
                &DirectLiveEvent::Batch {
                    sequence: 14,
                    entries: Vec::new(),
                    directories: vec![directory],
                }
            ),
            Err(Error::DirectResnapshot)
        ));
    }

    #[test]
    fn direct_live_accepts_large_bounded_batches_and_rejects_oversized_batches() {
        use super::super::direct::live::{DirectLiveEvent, MAX_BATCH_ITEMS};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let entries: Vec<_> = (2..1026)
            .map(|id| {
                let mut entry = fixture(&root);
                entry.entry.id = EntryId(id);
                entry.entry.path = root.join(format!("child-{id}"));
                entry
            })
            .collect();
        let mut sequence = Some(0);
        assert!(
            validate_direct_live_event(
                &root,
                &mut sequence,
                &DirectLiveEvent::Batch {
                    sequence: 1,
                    entries: entries.clone(),
                    directories: Vec::new(),
                }
            )
            .is_ok()
        );
        let oversized = vec![entries[0].clone(); MAX_BATCH_ITEMS + 1];
        assert!(
            validate_direct_live_event(
                &root,
                &mut sequence,
                &DirectLiveEvent::Batch {
                    sequence: 2,
                    entries: oversized,
                    directories: Vec::new(),
                }
            )
            .is_err()
        );
        assert_eq!(sequence, Some(1));

        let mut long_entry = fixture(&root);
        long_entry.entry.path = root.join("x".repeat(4 * 1024 * 1024));
        assert!(
            validate_direct_live_event(
                &root,
                &mut sequence,
                &DirectLiveEvent::Batch {
                    sequence: 2,
                    entries: vec![long_entry],
                    directories: Vec::new(),
                }
            )
            .is_err()
        );
        assert_eq!(sequence, Some(1));
    }

    #[test]
    fn client_is_loopback_detects_local_and_remote_endpoints() {
        assert!(
            Client::new("http://127.0.0.1:8118", None, None)
                .unwrap()
                .is_loopback()
        );
        assert!(
            Client::new("http://[::1]:8118", None, None)
                .unwrap()
                .is_loopback()
        );
        assert!(
            Client::new("http://localhost:8118", None, None)
                .unwrap()
                .is_loopback()
        );
        assert!(
            Client::new("https://LOCALHOST:8118", None, None)
                .unwrap()
                .is_loopback()
        );
        assert!(
            !Client::new("https://example.com:8118", None, None)
                .unwrap()
                .is_loopback()
        );
        assert!(
            !Client::new("https://192.0.2.10:8118", None, None)
                .unwrap()
                .is_loopback()
        );
    }
}
