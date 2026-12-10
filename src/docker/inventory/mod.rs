use std::collections::BTreeMap;
use std::time::SystemTime;

use serde::{Deserialize, Deserializer};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::engine::{DockerError, DockerErrorKind, Engine, decode};
use super::{
    ContainerReference, DockerActivity, DockerContext, DockerDisposition, DockerInventory,
    DockerKind, DockerObject, DockerObjectRef, DockerReclaim,
};

#[derive(Deserialize)]
struct Version {
    #[serde(rename = "ApiVersion")]
    api: String,
    #[serde(rename = "MinAPIVersion")]
    min: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Info {
    #[serde(rename = "ID")]
    id: String,
    #[serde(default, deserialize_with = "null_list")]
    security_options: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Container {
    id: String,
    #[serde(default, deserialize_with = "null_list")]
    names: Vec<String>,
    state: String,
    #[serde(rename = "ImageID")]
    image_id: String,
    image_manifest_descriptor: Option<Descriptor>,
    #[serde(default, deserialize_with = "null_list")]
    mounts: Vec<Mount>,
    labels: Option<BTreeMap<String, String>>,
    size_rw: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Mount {
    #[serde(rename = "Type")]
    kind: String,
    name: Option<String>,
}

#[derive(Deserialize)]
struct Descriptor {
    digest: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Image {
    id: String,
    parent_id: Option<String>,
    #[serde(default, deserialize_with = "null_list")]
    repo_tags: Vec<String>,
    #[serde(default, deserialize_with = "null_list")]
    repo_digests: Vec<String>,
    #[serde(default, deserialize_with = "null_list")]
    manifests: Vec<Manifest>,
    size: Option<i64>,
    shared_size: Option<i64>,
    containers: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Manifest {
    #[serde(rename = "ID")]
    id: String,
    image_data: Option<ManifestImage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ManifestImage {
    #[serde(default, deserialize_with = "null_list")]
    containers: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct VolumeList {
    #[serde(deserialize_with = "null_list")]
    volumes: Vec<Volume>,
    #[serde(default, deserialize_with = "null_list")]
    warnings: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Volume {
    name: String,
    #[serde(flatten)]
    identity: VolumeIdentity,
    usage_data: Option<VolumeUsage>,
}

#[derive(Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct VolumeIdentity {
    driver: String,
    scope: String,
    created_at: Option<String>,
    mountpoint: String,
    options: Option<BTreeMap<String, String>>,
    labels: Option<BTreeMap<String, String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct VolumeUsage {
    size: Option<i64>,
    ref_count: Option<i64>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DiskUsage {
    #[serde(default, deserialize_with = "null_list")]
    images: Vec<Image>,
    #[serde(default, deserialize_with = "null_list")]
    volumes: Vec<Volume>,
}

fn null_list<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<T>, D::Error> {
    Ok(Option::<Vec<T>>::deserialize(deserializer)?.unwrap_or_default())
}

struct Session<'a, E> {
    engine: &'a E,
    name: String,
    api_minor: u16,
}

impl<E: Engine> Session<'_, E> {
    fn get<T: serde::de::DeserializeOwned>(
        &self,
        operation: &'static str,
        path: &str,
    ) -> Result<T, DockerError> {
        let path = format!("/v1.{}{path}", self.api_minor);
        decode(&self.engine.get(&self.name, operation, &path)?, operation)
    }

    fn identity(&self) -> Result<DockerContext, DockerError> {
        const OPERATION: &str = "identify Docker Engine";
        let endpoint = self.engine.endpoint(&self.name)?;
        let info: Info = self.get(OPERATION, "/info")?;
        if info.id.trim().is_empty() {
            return Err(DockerError::new(
                DockerErrorKind::InvalidResponse,
                OPERATION,
            ));
        }
        Ok(DockerContext {
            name: self.name.clone(),
            endpoint,
            daemon_id: info.id,
            rootless: info
                .security_options
                .iter()
                .any(|option| option == "name=rootless"),
        })
    }
}

fn api_minor(version: &Version) -> Option<u16> {
    let minor = |source: &str| source.strip_prefix("1.")?.parse::<u16>().ok();
    // 1.49 provides the original /system/df response plus manifest evidence
    // where supported. Negotiate down to match older Engines.
    let chosen = minor(&version.api)?.min(49);
    (chosen >= 40 && chosen >= minor(&version.min)?).then_some(chosen)
}

pub(super) fn read(
    engine: &impl Engine,
    context: Option<&str>,
    selected: Option<&DockerObjectRef>,
) -> Result<Option<DockerInventory>, DockerError> {
    const VERSION: &str = "negotiate Docker Engine API";
    let name = match context {
        Some(name) if !name.is_empty() => name.to_owned(),
        Some(_) => {
            return Err(DockerError::new(
                DockerErrorKind::ContextUnavailable,
                "resolve Docker context",
            ));
        }
        None => engine.context_name()?,
    };
    // Detect a redirected context before reading the replacement daemon.
    if let Some(selected) = selected
        && engine.endpoint(&name)? != selected.context.endpoint
    {
        return Ok(None);
    }
    let version = decode(&engine.get(&name, VERSION, "/version")?, VERSION)?;
    let api_minor = api_minor(&version)
        .ok_or_else(|| DockerError::new(DockerErrorKind::UnsupportedApi, VERSION))?;
    let session = Session {
        engine,
        name,
        api_minor,
    };
    let context = session.identity()?;
    if selected.is_some_and(|object| object.context != context) {
        return Ok(None);
    }

    let containers: Vec<Container> = session.get(
        "list Docker containers",
        if selected.is_none() {
            "/containers/json?all=1&size=1"
        } else {
            "/containers/json?all=1"
        },
    )?;
    let images: Vec<Image> = session.get(
        "list Docker images",
        "/images/json?all=1&digests=1&manifests=1",
    )?;
    let volumes: VolumeList = session.get("list Docker volumes", "/volumes")?;

    let usage_path = match selected.map(|object| object.kind) {
        None => Some("/system/df?type=image&type=volume"),
        Some(DockerKind::Image) => Some("/system/df?type=image"),
        Some(DockerKind::Volume) => Some("/system/df?type=volume"),
        Some(DockerKind::Container) => None,
    };
    let (usage, disk_usage_error) =
        match usage_path.map(|path| session.get("measure Docker disk usage", path)) {
            Some(Ok(usage)) => (usage, None),
            Some(Err(error)) => (DiskUsage::default(), Some(error)),
            None => (DiskUsage::default(), None),
        };
    let checked_context = session.identity()?;
    if checked_context != context {
        if selected.is_some() {
            return Ok(None);
        }
        return Err(DockerError::new(
            DockerErrorKind::ContextUnavailable,
            "Docker context changed during inventory",
        ));
    }

    let volume_warnings = !volumes.warnings.is_empty();
    let rows = rows(
        &context,
        containers,
        images,
        volumes.volumes,
        usage,
        volume_warnings,
    )?;
    Ok(Some(DockerInventory {
        api_minor,
        context,
        observed_at: SystemTime::now(),
        objects: rows,
        disk_usage_error,
        volume_warnings,
    }))
}

fn bytes(value: Option<i64>) -> Option<u64> {
    u64::try_from(value?).ok()
}

fn activity(state: &str) -> DockerActivity {
    match state {
        "running" | "paused" | "restarting" => DockerActivity::Active,
        "created" | "exited" | "dead" => DockerActivity::Stopped,
        _ => DockerActivity::Unknown,
    }
}

fn container_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn image_id(id: &str) -> bool {
    id.strip_prefix("sha256:").is_some_and(container_id)
}

fn index_unique<T>(
    rows: Vec<T>,
    id: impl Fn(&T) -> &str,
) -> Result<BTreeMap<String, T>, DockerError> {
    let mut indexed = BTreeMap::new();
    for row in rows {
        let id = id(&row);
        if id.is_empty() || indexed.insert(id.to_owned(), row).is_some() {
            return Err(DockerError::new(
                DockerErrorKind::InvalidResponse,
                "index Docker objects",
            ));
        }
    }
    Ok(indexed)
}

fn rows(
    context: &DockerContext,
    containers: Vec<Container>,
    images: Vec<Image>,
    volumes: Vec<Volume>,
    usage: DiskUsage,
    volume_warnings: bool,
) -> Result<Vec<DockerObject>, DockerError> {
    let containers = index_unique(containers, |row| &row.id)?;
    let images = index_unique(images, |row| &row.id)?;
    let volumes = index_unique(volumes, |row| &row.name)?;
    let disk_images = index_unique(usage.images, |row| &row.id)?;
    let disk_volumes = index_unique(usage.volumes, |row| &row.name)?;
    if containers.keys().any(|id| !container_id(id)) || images.keys().any(|id| !image_id(id)) {
        return Err(DockerError::new(
            DockerErrorKind::InvalidResponse,
            "validate Docker object IDs",
        ));
    }

    let mut by_image = BTreeMap::<&str, Vec<&Container>>::new();
    let mut by_volume = BTreeMap::<&str, Vec<&Container>>::new();
    for row in containers.values() {
        by_image.entry(&row.image_id).or_default().push(row);
        if let Some(manifest) = &row.image_manifest_descriptor
            && manifest.digest != row.image_id
        {
            by_image.entry(&manifest.digest).or_default().push(row);
        }
        for mount in row
            .mounts
            .iter()
            .filter(|mount| mount.kind == "volume" || mount.kind == "cluster")
        {
            if let Some(name) = &mount.name {
                by_volume.entry(name).or_default().push(row);
            }
        }
    }

    let mut children = BTreeMap::<&str, Vec<String>>::new();
    for image in images.values() {
        if let Some(parent) = &image.parent_id {
            children.entry(parent).or_default().push(image.id.clone());
        }
    }

    let object_ref = |kind, id: &str, volume, image_names| DockerObjectRef {
        context: context.clone(),
        kind,
        id: id.to_owned(),
        volume,
        image_names,
    };
    let mut out = Vec::with_capacity(containers.len() + images.len() + volumes.len());
    for row in containers.values() {
        let activity = activity(&row.state);
        let swarm_task = row
            .labels
            .as_ref()
            .is_some_and(|labels| labels.contains_key("com.docker.swarm.task.id"));
        let disposition = match activity {
            DockerActivity::Active => DockerDisposition::InUse,
            DockerActivity::Stopped if swarm_task => DockerDisposition::InUse,
            DockerActivity::Stopped => DockerDisposition::StoppedContainer,
            DockerActivity::Unknown => DockerDisposition::Unknown,
        };
        let size = bytes(row.size_rw);
        out.push(DockerObject {
            object_ref: object_ref(DockerKind::Container, &row.id, None, Vec::new()),
            names: row.names.clone(),
            disposition,
            activity: Some(activity),
            containers: Vec::new(),
            dependent_images: Vec::new(),
            daemon_references: None,
            size,
            shared_image_bytes: None,
            reclaim: reclaim(disposition, size),
        });
    }
    for row in images.values() {
        let disk = disk_images.get(&row.id);
        let mut references = Vec::new();
        references.extend(by_image.get(row.id.as_str()).into_iter().flatten().copied());
        for manifest in &row.manifests {
            references.extend(
                by_image
                    .get(manifest.id.as_str())
                    .into_iter()
                    .flatten()
                    .copied(),
            );
            if let Some(data) = &manifest.image_data {
                references.extend(data.containers.iter().filter_map(|id| containers.get(id)));
            }
        }
        let references = container_refs(references);
        let daemon_references =
            bytes(disk.and_then(|image| image.containers)).or(bytes(row.containers));
        let dependent_images = children.remove(row.id.as_str()).unwrap_or_default();
        let mut names: Vec<_> = row
            .repo_tags
            .iter()
            .chain(&row.repo_digests)
            .filter(|name| {
                !matches!(
                    name.as_str(),
                    "<none>:<none>" | "<none>@<none>" | "<none>" | ""
                )
            })
            .cloned()
            .collect();
        names.sort_unstable();
        names.dedup();
        let disposition = if !references.is_empty()
            || daemon_references.is_some_and(|count| count > 0)
            || !dependent_images.is_empty()
        {
            DockerDisposition::InUse
        } else if daemon_references.is_none() && !containers.is_empty() {
            // Some backends report container IDs for the platform image while
            // image inventory IDs address a multi-platform index.
            DockerDisposition::Unknown
        } else if names.is_empty() {
            DockerDisposition::DanglingImage
        } else {
            DockerDisposition::UnusedImage
        };
        let size = bytes(disk.and_then(|image| image.size)).or(bytes(row.size));
        let shared = bytes(disk.and_then(|image| image.shared_size))
            .or(bytes(row.shared_size))
            .filter(|&shared| size.is_some_and(|size| shared <= size));
        let unique = size
            .zip(shared)
            .and_then(|(size, shared)| size.checked_sub(shared));
        out.push(DockerObject {
            object_ref: object_ref(DockerKind::Image, &row.id, None, names.clone()),
            names,
            disposition,
            activity: None,
            containers: references,
            dependent_images,
            daemon_references,
            size,
            shared_image_bytes: shared,
            reclaim: reclaim(disposition, unique),
        });
    }
    for row in volumes.values() {
        let disk = disk_volumes
            .get(&row.name)
            .filter(|disk| disk.identity == row.identity);
        let usage = disk
            .and_then(|disk| disk.usage_data.as_ref())
            .or(row.usage_data.as_ref());
        let references = container_refs(by_volume.remove(row.name.as_str()).unwrap_or_default());
        let daemon_references = bytes(usage.and_then(|usage| usage.ref_count));
        let creation_known = row
            .identity
            .created_at
            .as_deref()
            .is_some_and(|timestamp| OffsetDateTime::parse(timestamp, &Rfc3339).is_ok());
        let disposition =
            if !references.is_empty() || daemon_references.is_some_and(|count| count > 0) {
                DockerDisposition::InUse
            } else if !volume_warnings
                && creation_known
                && daemon_references == Some(0)
                && row.identity.scope == "local"
                && row.identity.driver == "local"
                && row.identity.options.as_ref().is_none_or(BTreeMap::is_empty)
            {
                DockerDisposition::UnusedVolume
            } else {
                DockerDisposition::Unknown
            };
        let size = bytes(usage.and_then(|usage| usage.size));
        out.push(DockerObject {
            object_ref: object_ref(
                DockerKind::Volume,
                &row.name,
                Some(row.identity.clone()),
                Vec::new(),
            ),
            names: Vec::new(),
            disposition,
            activity: None,
            containers: references,
            dependent_images: Vec::new(),
            daemon_references,
            size,
            shared_image_bytes: None,
            reclaim: reclaim(disposition, size),
        });
    }
    Ok(out)
}

fn container_refs(mut rows: Vec<&Container>) -> Vec<ContainerReference> {
    rows.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    rows.dedup_by(|a, b| a.id == b.id);
    rows.into_iter()
        .map(|container| ContainerReference {
            id: container.id.clone(),
            names: container.names.clone(),
            activity: activity(&container.state),
        })
        .collect()
}

fn reclaim(disposition: DockerDisposition, estimate: Option<u64>) -> DockerReclaim {
    if disposition.is_candidate() {
        estimate.map_or(DockerReclaim::Unknown, DockerReclaim::Estimated)
    } else {
        DockerReclaim::Ineligible
    }
}

#[cfg(test)]
mod tests;
