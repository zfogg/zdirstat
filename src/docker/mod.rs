//! Docker cleanup discovery and checked removal.

mod context;
mod engine;
mod inventory;
mod ssh;
mod tls;
mod transport;

use std::fmt;
use std::time::SystemTime;

use engine::Engine;
pub use engine::{DockerEngine, DockerError, DockerErrorKind};

/// The effective Docker context and Engine at observation time.
#[derive(Clone, PartialEq, Eq)]
pub struct DockerContext {
    name: String,
    endpoint: context::Endpoint,
    daemon_id: String,
    rootless: bool,
}

impl DockerContext {
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The endpoint scheme, for example `ssh`, `tcp`, `unix` or `npipe`.
    pub fn transport(&self) -> Option<&str> {
        let (scheme, _) = self.endpoint.host.split_once("://")?;
        matches!(scheme, "ssh" | "tcp" | "http" | "https" | "unix" | "npipe").then_some(scheme)
    }

    pub fn rootless(&self) -> bool {
        self.rootless
    }
}

impl fmt::Debug for DockerContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DockerContext")
            .field("name", &self.name)
            .field("transport", &self.transport())
            .field("rootless", &self.rootless)
            .finish_non_exhaustive()
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum DockerKind {
    Container,
    Image,
    Volume,
}

/// A selection token scoped to one context, endpoint and daemon. Volume names
/// are reusable, so the token also retains Docker's creation evidence.
#[derive(Clone, PartialEq, Eq)]
pub struct DockerObjectRef {
    context: DockerContext,
    kind: DockerKind,
    id: String,
    volume: Option<inventory::VolumeIdentity>,
    image_names: Vec<String>,
}

impl DockerObjectRef {
    pub fn context(&self) -> &DockerContext {
        &self.context
    }

    pub fn kind(&self) -> DockerKind {
        self.kind
    }

    /// Full container/image ID or exact volume name, as reported by Docker.
    pub fn id(&self) -> &str {
        &self.id
    }
}

// Private on-disk representation for a frozen cleanup selection. Unlike the
// Docker context configuration format, this retains the native TLS path.
#[derive(serde::Serialize, serde::Deserialize)]
struct StoredObjectRef {
    context_name: String,
    host: String,
    skip_tls_verify: bool,
    #[serde(with = "crate::api::codec::optional_path")]
    tls_dir: Option<std::path::PathBuf>,
    daemon_id: String,
    rootless: bool,
    kind: DockerKind,
    id: String,
    volume: Option<inventory::VolumeIdentity>,
    image_names: Vec<String>,
}

impl DockerObjectRef {
    pub(crate) fn encode_frozen(&self) -> Result<Vec<u8>, serde_json::Error> {
        serde_json::to_vec(&StoredObjectRef {
            context_name: self.context.name.clone(),
            host: self.context.endpoint.host.clone(),
            skip_tls_verify: self.context.endpoint.skip_tls_verify,
            tls_dir: self.context.endpoint.tls_dir.clone(),
            daemon_id: self.context.daemon_id.clone(),
            rootless: self.context.rootless,
            kind: self.kind,
            id: self.id.clone(),
            volume: self.volume.clone(),
            image_names: self.image_names.clone(),
        })
    }

    pub(crate) fn decode_frozen(bytes: &[u8]) -> Result<Self, serde_json::Error> {
        let stored: StoredObjectRef = serde_json::from_slice(bytes)?;
        Ok(Self {
            context: DockerContext {
                name: stored.context_name,
                endpoint: context::Endpoint {
                    host: stored.host,
                    skip_tls_verify: stored.skip_tls_verify,
                    tls_dir: stored.tls_dir,
                },
                daemon_id: stored.daemon_id,
                rootless: stored.rootless,
            },
            kind: stored.kind,
            id: stored.id,
            volume: stored.volume,
            image_names: stored.image_names,
        })
    }
}

impl fmt::Debug for DockerObjectRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DockerObjectRef")
            .field("context", &self.context)
            .field("kind", &self.kind)
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockerActivity {
    Active,
    Stopped,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerReference {
    pub id: String,
    pub names: Vec<String>,
    pub activity: DockerActivity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockerDisposition {
    StoppedContainer,
    DanglingImage,
    UnusedImage,
    UnusedVolume,
    InUse,
    Unknown,
}

impl DockerDisposition {
    pub fn is_candidate(self) -> bool {
        matches!(
            self,
            Self::StoppedContainer | Self::DanglingImage | Self::UnusedImage | Self::UnusedVolume
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockerReclaim {
    /// Standalone Docker accounting estimate in bytes. Shared image storage
    /// and host allocation are not included in the estimate.
    Estimated(u64),
    Unknown,
    Ineligible,
}

#[derive(Debug, Clone)]
pub struct DockerObject {
    pub object_ref: DockerObjectRef,
    /// Container names, or image tags and repository digests.
    pub names: Vec<String>,
    pub disposition: DockerDisposition,
    pub activity: Option<DockerActivity>,
    pub containers: Vec<ContainerReference>,
    pub dependent_images: Vec<String>,
    /// Docker may report additional references beyond the listed containers.
    pub daemon_references: Option<u64>,
    /// Docker's writable-layer, image, or volume size in bytes.
    pub size: Option<u64>,
    pub shared_image_bytes: Option<u64>,
    pub reclaim: DockerReclaim,
}

#[derive(Debug, Clone)]
pub struct DockerInventory {
    pub context: DockerContext,
    pub observed_at: SystemTime,
    pub objects: Vec<DockerObject>,
    /// Size accounting can fail independently of object discovery.
    pub disk_usage_error: Option<DockerError>,
    /// Docker warned about incomplete volume discovery.
    pub volume_warnings: bool,
    api_minor: u16,
}

impl DockerInventory {
    pub fn candidates(&self) -> impl Iterator<Item = &DockerObject> {
        self.objects
            .iter()
            .filter(|row| row.disposition.is_candidate())
    }
}

#[derive(Debug, Clone)]
pub enum DockerRevalidation {
    Eligible(Box<DockerObject>),
    Blocked(Box<DockerObject>),
    ContextChanged,
    ObjectChanged,
    Gone,
}

impl DockerEngine {
    /// Inventory the selected context, or Docker's effective context with `None`.
    pub fn inventory(&self, context: Option<&str>) -> Result<DockerInventory, DockerError> {
        crate::operation_metrics::measured("docker.inventory", || {
            let inventory = self
                .run(|engine| inventory::read(engine, context, None))?
                .expect("context cannot mismatch without an expected identity");
            if crate::telemetry::enabled() {
                use crate::operation_metrics::Size;
                use crate::telemetry::KeyValue;

                static OBJECTS: Size = Size::new("zdirstat.docker.objects", "{object}");
                static WARNINGS: Size = Size::new("zdirstat.docker.inventory.issues", "{issue}");
                OBJECTS.record(
                    inventory.objects.len() as u64,
                    &[KeyValue::new("inventory.kind", "all")],
                );
                OBJECTS.record(
                    inventory.candidates().count() as u64,
                    &[KeyValue::new("inventory.kind", "candidate")],
                );
                WARNINGS.record(
                    u64::from(inventory.disk_usage_error.is_some())
                        + u64::from(inventory.volume_warnings),
                    &[],
                );
            }
            Ok(inventory)
        })
    }

    /// Refresh dependencies and compare identity immediately before a selected
    /// operation. This check has no side effects and does not reserve the object.
    pub fn revalidate(
        &self,
        selected: &DockerObjectRef,
    ) -> Result<DockerRevalidation, DockerError> {
        crate::operation_metrics::measured("docker.revalidate", || {
            self.run(|engine| revalidate(engine, selected))
        })
    }

    pub(crate) fn remove_for_cleanup(
        &self,
        selected: &DockerObjectRef,
    ) -> crate::cleanup::CleanupOutcome {
        use crate::cleanup::CleanupOutcome;
        self.run(|engine| {
            let (status, minor) = revalidate_with_version(engine, selected)?;
            Ok(match status {
                DockerRevalidation::Eligible(_) => match engine.remove(selected, minor) {
                    Ok(()) => CleanupOutcome::Removed,
                    Err(error) if error.http_status == Some(404) => CleanupOutcome::Gone,
                    Err(error) if error.http_status == Some(409) => CleanupOutcome::Blocked(
                        "Docker rejected removal due to current dependencies or activity".into(),
                    ),
                    Err(error) => CleanupOutcome::Failed(error.to_string()),
                },
                DockerRevalidation::Blocked(_) => CleanupOutcome::Blocked(
                    "Docker object is in use or eligibility could not be verified".into(),
                ),
                DockerRevalidation::ContextChanged => {
                    CleanupOutcome::Changed("Docker context or daemon changed".into())
                }
                DockerRevalidation::ObjectChanged => {
                    CleanupOutcome::Changed("Docker object identity changed".into())
                }
                DockerRevalidation::Gone => CleanupOutcome::Gone,
            })
        })
        .unwrap_or_else(|error| CleanupOutcome::Failed(error.to_string()))
    }
}

fn revalidate(
    engine: &impl Engine,
    selected: &DockerObjectRef,
) -> Result<DockerRevalidation, DockerError> {
    revalidate_with_version(engine, selected).map(|(status, _)| status)
}

fn revalidate_with_version(
    engine: &impl Engine,
    selected: &DockerObjectRef,
) -> Result<(DockerRevalidation, u16), DockerError> {
    let Some(now) = inventory::read(engine, Some(selected.context.name()), Some(selected))? else {
        return Ok((DockerRevalidation::ContextChanged, 0));
    };
    let Some(row) = now
        .objects
        .into_iter()
        .find(|row| row.object_ref.kind == selected.kind && row.object_ref.id == selected.id)
    else {
        if selected.kind == DockerKind::Volume && now.volume_warnings {
            return Err(DockerError::new(
                DockerErrorKind::Incomplete,
                "find selected volume",
            ));
        }
        return Ok((DockerRevalidation::Gone, now.api_minor));
    };
    if &row.object_ref != selected {
        return Ok((DockerRevalidation::ObjectChanged, now.api_minor));
    }
    let result = if row.disposition.is_candidate() {
        DockerRevalidation::Eligible(Box::new(row))
    } else {
        DockerRevalidation::Blocked(Box::new(row))
    };
    Ok((result, now.api_minor))
}

#[cfg(test)]
impl DockerObject {
    pub(crate) fn dangling_test_image(id: &str) -> Self {
        Self {
            object_ref: DockerObjectRef {
                context: DockerContext {
                    name: "test".into(),
                    endpoint: context::Endpoint {
                        host: "tcp://127.0.0.1:1".into(),
                        skip_tls_verify: false,
                        tls_dir: None,
                    },
                    daemon_id: "test".into(),
                    rootless: false,
                },
                kind: DockerKind::Image,
                id: id.into(),
                volume: None,
                image_names: Vec::new(),
            },
            names: Vec::new(),
            disposition: DockerDisposition::DanglingImage,
            activity: None,
            containers: Vec::new(),
            dependent_images: Vec::new(),
            daemon_references: None,
            size: None,
            shared_image_bytes: None,
            reclaim: DockerReclaim::Unknown,
        }
    }
}

#[cfg(test)]
mod frozen_token_tests {
    use super::*;

    #[test]
    fn frozen_token_retains_context_and_tls_path() {
        let mut object = DockerObject::dangling_test_image("sha256:test").object_ref;
        object.context.endpoint.tls_dir = Some(std::path::PathBuf::from("local tls directory"));
        object.context.endpoint.skip_tls_verify = true;
        object.image_names = vec!["test:tag".into(), "test@sha256:digest".into()];
        let bytes = object.encode_frozen().unwrap();
        assert_eq!(DockerObjectRef::decode_frozen(&bytes).unwrap(), object);
    }
}
