use std::cell::{Cell, RefCell};

use serde_json::{Value, json};

use super::*;
use crate::docker::{DockerRevalidation, revalidate};

fn id(digit: char) -> String {
    digit.to_string().repeat(64)
}

fn image(digit: char) -> String {
    format!("sha256:{}", id(digit))
}

fn volume(name: &str, created: Option<&str>, usage: Option<(i64, i64)>) -> Value {
    json!({
        "Name": name, "Driver": "local", "Scope": "local", "Mountpoint": format!("/docker/{name}"),
        "CreatedAt": created, "Labels": null, "Options": null,
        "UsageData": usage.map(|(size, refs)| json!({"Size": size, "RefCount": refs})),
    })
}

fn container(digit: char, image_id: &str, state: &str, mounts: Value, size: i64) -> Value {
    json!({
        "Id": id(digit), "ImageID": image_id, "Names": [format!("/container-{digit}")], "State": state,
        "Mounts": mounts, "SizeRw": size,
    })
}

fn image_row(digit: char, tags: Value) -> Value {
    json!({"Id": image(digit), "RepoTags": tags, "Size": 100, "SharedSize": -1})
}

struct Fake {
    context: &'static str,
    context_shows: Cell<usize>,
    requests: RefCell<Vec<String>>,
    endpoint: &'static str,
    daemon: &'static str,
    change_daemon: bool,
    info_calls: Cell<usize>,
    version: Value,
    containers: Value,
    images: Value,
    volumes: Value,
    usage: Result<Value, DockerError>,
}

impl Default for Fake {
    fn default() -> Self {
        Self {
            context: "remote-rootless",
            context_shows: Cell::new(0),
            requests: RefCell::default(),
            endpoint: "ssh://secret@example.test/run/user/1001/docker.sock",
            daemon: "daemon-a",
            change_daemon: false,
            info_calls: Cell::new(0),
            version: json!({"ApiVersion": "1.57", "MinAPIVersion": "1.40"}),
            containers: json!([]),
            images: json!([]),
            volumes: json!({"Volumes": null, "Warnings": null}),
            usage: Ok(json!({})),
        }
    }
}

impl Engine for Fake {
    fn context_name(&self) -> Result<String, DockerError> {
        self.context_shows.set(self.context_shows.get() + 1);
        Ok(self.context.to_owned())
    }

    fn endpoint(&self, context: &str) -> Result<super::super::context::Endpoint, DockerError> {
        assert_eq!(context, self.context);
        Ok(serde_json::from_value(json!({"Host": self.endpoint, "SkipTLSVerify": false})).unwrap())
    }

    fn get(&self, context: &str, _: &'static str, path: &str) -> Result<Vec<u8>, DockerError> {
        assert_eq!(context, self.context);
        self.requests.borrow_mut().push(path.to_owned());
        let value = match path {
            "/version" => self.version.clone(),
            _ => {
                let (_, resource) = path[1..].split_once('/').unwrap();
                match resource {
                    "info" => {
                        let calls = self.info_calls.get();
                        self.info_calls.set(calls + 1);
                        let id = if self.change_daemon && calls % 2 == 1 {
                            "other-daemon"
                        } else {
                            self.daemon
                        };
                        json!({"ID": id, "SecurityOptions": ["name=rootless"], "Swarm": {"LocalNodeState": "inactive"}})
                    }
                    "containers/json?all=1&size=1" | "containers/json?all=1" => {
                        self.containers.clone()
                    }
                    "images/json?all=1&digests=1&manifests=1" => self.images.clone(),
                    "volumes" => self.volumes.clone(),
                    path if path.starts_with("system/df?type=") => self.usage.clone()?,
                    _ => panic!("unexpected API request {path}"),
                }
            }
        };
        Ok(serde_json::to_vec(&value).unwrap())
    }
}

const CREATED: &str = "2026-12-03T12:19:00-05:00";

fn get_row<'a>(inventory: &'a DockerInventory, id: &str) -> &'a DockerObject {
    inventory
        .objects
        .iter()
        .find(|row| row.object_ref.id() == id)
        .unwrap()
}

#[test]
fn inventory_classifies_references_and_keeps_independent_byte_evidence() {
    let mut platform_image = image_row('a', json!(["used:latest"]));
    platform_image["Manifests"] =
        json!([{"ID": image('f'), "ImageData": {"Containers": [id('1'), id('2')]}}]);
    let mut child = image_row('b', json!(["unused:latest", "unused:latest"]));
    child["ParentId"] = json!(image('e'));
    let mut stopped = container(
        '2',
        &image('f'),
        "exited",
        json!([
            {"Type": "volume", "Name": "held"}, {"Type": "volume", "Name": "held"},
            {"Type": "bind", "Name": "unused"},
        ]),
        0,
    );
    stopped["ImageManifestDescriptor"] = json!({"digest": image('f')});

    let fake = Fake {
        containers: json!([
            container(
                '1',
                &image('a'),
                "paused",
                json!([{"Type": "volume", "Name": "held"}]),
                18
            ),
            stopped,
            container('3', &image('a'), "removing", json!([]), -1),
        ]),
        images: json!([
            platform_image,
            child,
            image_row('c', json!(["<none>:<none>"])),
            image_row('d', Value::Null),
            image_row('e', Value::Null)
        ]),
        volumes: json!({"Volumes": [volume("held", Some(CREATED), None), volume("unused", Some(CREATED), None),
            volume("external", Some(CREATED), None), volume("unmeasured", Some(CREATED), None)]}),
        usage: Ok(json!({
            "Images": [
                {"Id": image('a'), "Size": 125, "SharedSize": 70, "Containers": 3},
                {"Id": image('b'), "Size": 120, "SharedSize": 70, "Containers": 0},
                {"Id": image('c'), "Size": 90, "SharedSize": 90, "Containers": 0},
                {"Id": image('d'), "Size": 50, "SharedSize": 60, "Containers": 1},
            ],
            "Volumes": [volume("held", Some(CREATED), Some((1200, 2))),
                volume("unused", Some(CREATED), Some((800, 0))), volume("external", Some(CREATED), Some((1, 4))),
                volume("unmeasured", Some(CREATED), Some((-1, 0)))],
        })),
        ..Fake::default()
    };

    let inventory = read(&fake, None, None).unwrap().unwrap();
    assert_eq!(fake.context_shows.get(), 1);
    assert_eq!(inventory.context.name(), "remote-rootless");
    assert_eq!(inventory.context.transport(), Some("ssh"));
    assert!(inventory.context.rootless());
    assert!(!format!("{inventory:?}").contains("secret@example.test"));
    assert!(inventory.disk_usage_error.is_none());

    let expected = [
        (id('1'), DockerDisposition::InUse, DockerReclaim::Ineligible),
        (
            id('2'),
            DockerDisposition::StoppedContainer,
            DockerReclaim::Estimated(0),
        ),
        (
            id('3'),
            DockerDisposition::Unknown,
            DockerReclaim::Ineligible,
        ),
        (
            image('a'),
            DockerDisposition::InUse,
            DockerReclaim::Ineligible,
        ),
        (
            image('b'),
            DockerDisposition::UnusedImage,
            DockerReclaim::Estimated(50),
        ),
        (
            image('c'),
            DockerDisposition::DanglingImage,
            DockerReclaim::Estimated(0),
        ),
        (
            image('d'),
            DockerDisposition::InUse,
            DockerReclaim::Ineligible,
        ),
        (
            image('e'),
            DockerDisposition::InUse,
            DockerReclaim::Ineligible,
        ),
        (
            "held".to_owned(),
            DockerDisposition::InUse,
            DockerReclaim::Ineligible,
        ),
        (
            "unused".to_owned(),
            DockerDisposition::UnusedVolume,
            DockerReclaim::Estimated(800),
        ),
        (
            "external".to_owned(),
            DockerDisposition::InUse,
            DockerReclaim::Ineligible,
        ),
        (
            "unmeasured".to_owned(),
            DockerDisposition::UnusedVolume,
            DockerReclaim::Unknown,
        ),
    ];
    assert_eq!(inventory.objects.len(), expected.len());
    for (id, disposition, reclaim) in expected {
        let row = get_row(&inventory, &id);
        assert_eq!(
            (row.disposition, row.reclaim),
            (disposition, reclaim),
            "{id}"
        );
    }
    let used_image = get_row(&inventory, &image('a'));
    assert_eq!(used_image.shared_image_bytes, Some(70));
    let states = [
        DockerActivity::Active,
        DockerActivity::Stopped,
        DockerActivity::Unknown,
    ];
    assert_eq!(
        used_image
            .containers
            .iter()
            .map(|reference| reference.activity)
            .collect::<Vec<_>>(),
        states
    );
    assert_eq!(get_row(&inventory, "held").containers.len(), 2);
    assert_eq!(
        get_row(&inventory, &image('e')).dependent_images,
        [image('b')]
    );
    assert_eq!(get_row(&inventory, &image('d')).shared_image_bytes, None);
    assert_eq!(get_row(&inventory, &image('b')).names, ["unused:latest"]);
    assert_eq!(inventory.candidates().count(), 5);
}

#[test]
fn incomplete_or_external_volume_evidence_does_not_authorize_removal() {
    let mut remote = volume("plugin", Some(CREATED), None);
    remote["Driver"] = json!("network-driver");
    remote["Options"] = json!({"password": "private mount option"});
    let mut dfs_remote = remote.clone();
    dfs_remote["UsageData"] = json!({"Size": 123, "RefCount": 0});
    let mut fake = Fake {
        volumes: json!({"Volumes": [volume("unverified", None, None), remote]}),
        usage: Ok(json!({"Volumes": [volume("unverified", None, Some((900, 0))), dfs_remote]})),
        ..Fake::default()
    };
    let inventory = read(&fake, Some("remote-rootless"), None).unwrap().unwrap();
    assert_eq!(fake.context_shows.get(), 0);
    assert_eq!(inventory.candidates().count(), 0);
    assert!(!format!("{inventory:?}").contains("private mount option"));
    assert_eq!(get_row(&inventory, "plugin").size, Some(123));

    let local = volume("fresh", Some(CREATED), Some((100, 0)));
    fake.volumes = json!({"Volumes": [local], "Warnings": ["incomplete"]});
    let inventory = read(&fake, None, None).unwrap().unwrap();
    assert!(inventory.volume_warnings);
    assert_eq!(
        get_row(&inventory, "fresh").disposition,
        DockerDisposition::Unknown
    );

    fake.volumes = json!({"Volumes": [volume("fresh", Some(CREATED), None)]});
    for kind in [
        DockerErrorKind::PermissionDenied,
        DockerErrorKind::ResponseTooLarge,
    ] {
        fake.usage = Err(DockerError::new(kind, "test"));
        let inventory = read(&fake, None, None).unwrap().unwrap();
        assert_eq!(inventory.disk_usage_error.as_ref().unwrap().kind, kind);
        assert_eq!(get_row(&inventory, "fresh").size, None);
        assert_eq!(inventory.candidates().count(), 0);
    }

    fake.usage =
        Ok(json!({"Volumes": [volume("fresh", Some("2026-12-04T00:00:00Z"), Some((1, 0)))]}));
    let inventory = read(&fake, None, None).unwrap().unwrap();
    assert_eq!(inventory.objects[0].size, None);
    assert_eq!(inventory.candidates().count(), 0);
}

#[test]
fn revalidation_rejects_changed_scope_dependencies_and_reused_names() {
    let empty = volume("check", Some(CREATED), Some((10, 0)));
    let mut fake = Fake {
        volumes: json!({"Volumes": [empty]}),
        ..Fake::default()
    };
    let selection = read(&fake, None, None)
        .unwrap()
        .unwrap()
        .objects
        .remove(0)
        .object_ref;
    assert!(matches!(
        revalidate(&fake, &selection).unwrap(),
        DockerRevalidation::Eligible(_)
    ));

    fake.containers = json!([container(
        '1',
        &image('a'),
        "exited",
        json!([{"Type": "volume", "Name": "check"}]),
        0
    )]);
    let DockerRevalidation::Blocked(blocked) = revalidate(&fake, &selection).unwrap() else {
        panic!("a stopped reference must block volume revalidation");
    };
    assert_eq!(blocked.containers[0].activity, DockerActivity::Stopped);

    fake.volumes =
        json!({"Volumes": [volume("check", Some("2026-12-04T00:00:00Z"), Some((10, 0)))]});
    assert!(matches!(
        revalidate(&fake, &selection).unwrap(),
        DockerRevalidation::ObjectChanged
    ));
    fake.volumes = json!({"Volumes": []});
    assert!(matches!(
        revalidate(&fake, &selection).unwrap(),
        DockerRevalidation::Gone
    ));
    fake.volumes = json!({"Volumes": [], "Warnings": ["incomplete"]});
    assert_eq!(
        revalidate(&fake, &selection).unwrap_err().kind,
        DockerErrorKind::Incomplete
    );

    fake.daemon = "daemon-b";
    assert!(matches!(
        revalidate(&fake, &selection).unwrap(),
        DockerRevalidation::ContextChanged
    ));
    fake.endpoint = "ssh://example.test/other";
    fake.requests.borrow_mut().clear();
    assert!(matches!(
        revalidate(&fake, &selection).unwrap(),
        DockerRevalidation::ContextChanged
    ));
    assert!(fake.requests.borrow().is_empty());
}

#[test]
fn revalidation_rejects_a_changed_effective_default_endpoint_before_contacting_it() {
    let mut fake = Fake {
        context: "default",
        endpoint: "tcp://fixture:old-secret@example.test:2376",
        containers: json!([container('1', &image('a'), "exited", json!([]), 0)]),
        ..Fake::default()
    };
    let inventory = read(&fake, None, None).unwrap().unwrap();
    let selected = &inventory.candidates().next().unwrap().object_ref;
    assert_eq!(selected.context().name(), "default");
    assert_eq!(selected.context().transport(), Some("tcp"));
    assert!(!format!("{selected:?}").contains("old-secret"));
    assert!(matches!(
        revalidate(&fake, selected).unwrap(),
        DockerRevalidation::Eligible(_)
    ));

    // DOCKER_HOST can change the endpoint while Docker still reports "default".
    fake.endpoint = "tcp://fixture:new-secret@example.test:2377";
    fake.requests.borrow_mut().clear();
    let result = revalidate(&fake, selected).unwrap();
    assert!(matches!(result, DockerRevalidation::ContextChanged));
    assert!(!format!("{result:?}").contains("new-secret"));
    assert!(fake.requests.borrow().is_empty());
    assert_eq!(fake.context_shows.get(), 1);
}

#[test]
fn container_and_image_revalidation_refreshes_state_and_image_aliases() {
    let mut fake = Fake {
        containers: json!([container('1', &image('a'), "created", json!([]), 13)]),
        images: json!([
            image_row('a', Value::Null),
            image_row('b', json!(["example:old"]))
        ]),
        usage: Ok(
            json!({"Images": [{"Id": image('b'), "Size": 2, "SharedSize": 0, "Containers": 0}]}),
        ),
        ..Fake::default()
    };
    let selected = read(&fake, None, None).unwrap().unwrap();
    let container = &get_row(&selected, &id('1')).object_ref;
    let image = &get_row(&selected, &image('b')).object_ref;
    assert!(matches!(
        revalidate(&fake, container).unwrap(),
        DockerRevalidation::Eligible(_)
    ));
    assert!(matches!(
        revalidate(&fake, image).unwrap(),
        DockerRevalidation::Eligible(_)
    ));

    fake.containers[0]["State"] = json!("restarting");
    fake.containers[0]["ImageID"] = json!(image.id());
    assert!(matches!(
        revalidate(&fake, container).unwrap(),
        DockerRevalidation::Blocked(_)
    ));
    assert!(matches!(
        revalidate(&fake, image).unwrap(),
        DockerRevalidation::Blocked(_)
    ));
    fake.images[1]["RepoTags"] = json!(["example:old", "example:added"]);
    assert!(matches!(
        revalidate(&fake, image).unwrap(),
        DockerRevalidation::ObjectChanged
    ));
    fake.containers = json!([]);
    fake.images = json!([]);
    assert!(matches!(
        revalidate(&fake, container).unwrap(),
        DockerRevalidation::Gone
    ));
    assert!(matches!(
        revalidate(&fake, image).unwrap(),
        DockerRevalidation::Gone
    ));
}

#[test]
fn negotiation_and_collection_fail_closed() {
    let mut fake = Fake {
        version: json!({"ApiVersion": "1.41", "MinAPIVersion": "1.12"}),
        ..Fake::default()
    };
    assert!(read(&fake, None, None).unwrap().unwrap().objects.is_empty());
    assert!(
        fake.requests
            .borrow()
            .iter()
            .any(|path| path == "/v1.41/info")
    );
    fake.change_daemon = true;
    assert_eq!(
        read(&fake, None, None).unwrap_err().kind,
        DockerErrorKind::ContextUnavailable
    );
    fake.change_daemon = false;
    fake.containers = json!([{"Id": id('a')}]);
    assert_eq!(
        read(&fake, None, None).unwrap_err().kind,
        DockerErrorKind::InvalidResponse
    );
    fake.containers = json!([
        container('1', &image('a'), "exited", json!([]), 0),
        container('1', &image('b'), "running", json!([]), 0)
    ]);
    assert_eq!(
        read(&fake, None, None).unwrap_err().kind,
        DockerErrorKind::InvalidResponse
    );

    for (max, min) in [
        ("1.39", "1.12"),
        ("1.57", "1.50"),
        ("1.2 extra", "1.12"),
        ("2.40", "2.10"),
    ] {
        fake.version = json!({"ApiVersion": max, "MinAPIVersion": min});
        assert_eq!(
            read(&fake, None, None).unwrap_err().kind,
            DockerErrorKind::UnsupportedApi
        );
    }
}
