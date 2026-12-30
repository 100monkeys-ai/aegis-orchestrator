// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The image a workspace's work runs in, named in full
//!
//! A container engine reads a short name in more than one way: as a name in a
//! registry, as the id of an image it holds, or as another place to load
//! from. So an image is handed to the engine only as registry, path, and tag
//! or digest. Core writes a short name out itself (`alpine` becomes
//! `docker.io/library/alpine:latest`) and refuses what does not read as a
//! name in a registry.
//!
//! The node's configuration (`spec.step_images`) names the registry paths
//! kept for the platform's own workspaces, and those under them that every
//! workspace may use.
//!
//! This is the one check for a step, a service beside a step, an agent, the
//! check of an agent's program and the images a build file fetches. An image
//! the node's own configuration names, such as a standard runtime's, is not
//! held to it.

use std::sync::OnceLock;

use crate::domain::image_build::{admit_local_image, LocalImages};
use crate::domain::node_config::StepImagesConfig;
use crate::domain::shared_kernel::TenantId;

/// Where a name with no registry is.
const DOCKER_HUB: &str = "docker.io";

/// Other names of the same registry.
const DOCKER_HUB_NAMES: [&str; 4] = [
    "index.docker.io",
    "registry-1.docker.io",
    "registry.hub.docker.com",
    "hub.docker.com",
];

/// The path a run's own unpushed images are named under.
const RUN_BUILT: &str = "localhost/aegis-run";

/// The first words by which an engine names a place that is no registry.
/// `docker` is not one of them: `docker:24` is an image, and `docker://` is
/// refused as a name.
const OTHER_PLACES: [&str; 12] = [
    "atomic",
    "containers-storage",
    "dir",
    "docker-archive",
    "docker-daemon",
    "docker-tar",
    "oci",
    "oci-archive",
    "ostree",
    "sif",
    "static",
    "tarball",
];

/// An engine reads no longer name.
const LONGEST: usize = 512;

/// An image's name in full.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageName {
    /// The registry, in lower case, with its port unless that is 443.
    host: String,
    path: String,
    tag: Option<String>,
    /// `sha256:` and 64 hex digits.
    digest: Option<String>,
}

impl std::fmt::Display for ImageName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.host, self.path)?;
        if let Some(tag) = &self.tag {
            write!(f, ":{tag}")?;
        }
        if let Some(digest) = &self.digest {
            write!(f, "@{digest}")?;
        }
        Ok(())
    }
}

impl ImageName {
    /// `reference` in full, or the sentence it is refused with.
    pub fn parse(reference: &str) -> Result<Self, String> {
        let reference = reference.trim();
        if reference.is_empty() {
            return Err("image: no image is named".to_string());
        }
        if reference.len() > LONGEST {
            return Err(format!("image: its name is longer than {LONGEST} bytes"));
        }
        let refused = |why: &str| {
            format!(
                "image {reference}: {why}; name it as registry/path:tag or registry/path@digest"
            )
        };
        let (name, digest) = match reference.split_once('@') {
            Some((name, digest)) => {
                if !is_content_address(digest) {
                    return Err(refused("its digest is not sha256: and 64 hex digits"));
                }
                (name, Some(digest.to_string()))
            }
            None => (reference, None),
        };
        let (host, rest) = host_and_rest(name);
        let (path, tag) = match rest.split_once(':') {
            Some((path, tag)) => (path, Some(tag)),
            None => (rest, None),
        };
        if host.is_none() {
            let hex = !path.is_empty() && path.bytes().all(|b| b.is_ascii_hexdigit());
            if path == "sha256" || (hex && tag.is_none() && digest.is_none()) {
                return Err(refused("this reads as the id of an image, not as a name"));
            }
            if tag.is_some() && OTHER_PLACES.contains(&path) {
                return Err(refused("this names a place that is no registry"));
            }
        }
        let no_host = || refused("its registry is no host name");
        let host = match host {
            Some(host) => normal_host(host).ok_or_else(no_host)?,
            None => DOCKER_HUB.to_string(),
        };
        if !path.split('/').all(is_path_part) {
            return Err(refused(
                "a path has lower case letters and digits, with single separators between them",
            ));
        }
        if tag.is_some_and(|tag| !is_tag(tag)) {
            return Err(refused("its tag is no tag"));
        }
        let path = if host == DOCKER_HUB && !path.contains('/') {
            format!("library/{path}")
        } else {
            path.to_string()
        };
        let tag = match (tag, &digest) {
            (Some(tag), _) => Some(tag.to_string()),
            (None, Some(_)) => None,
            (None, None) => Some("latest".to_string()),
        };
        Ok(Self {
            host,
            path,
            tag,
            digest,
        })
    }

    /// Its registry, without a port, and its path.
    fn repository(&self) -> String {
        format!("{}/{}", without_port(&self.host), self.path)
    }
}

/// The registry `name` names, if it names one, and the rest of it.
fn host_and_rest(name: &str) -> (Option<&str>, &str) {
    match name.split_once('/') {
        Some((first, rest))
            if first.contains(['.', ':']) || first.eq_ignore_ascii_case("localhost") =>
        {
            (Some(first), rest)
        }
        _ => (None, name),
    }
}

fn without_port(host: &str) -> &str {
    host.split_once(':').map_or(host, |(name, _)| name)
}

/// `host` as every spelling of it is compared: lower case, no trailing dot,
/// no port 443, one name for Docker Hub. `None` when it is no host name; a
/// port follows only a name with a dot in it or `localhost`, so that no other
/// place reads as a host.
fn normal_host(host: &str) -> Option<String> {
    let host = host.to_ascii_lowercase();
    let (name, port) = match host.split_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (host.as_str(), None),
    };
    let name = name.strip_suffix('.').unwrap_or(name);
    let is_label = |label: &str| {
        !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    if !name.split('.').all(is_label) || !(name.contains('.') || name == "localhost") {
        return None;
    }
    let port = match port {
        Some(port) if port.bytes().all(|b| b.is_ascii_digit()) => Some(port.parse::<u16>().ok()?),
        Some(_) => return None,
        None => None,
    };
    let name = if DOCKER_HUB_NAMES.contains(&name) {
        DOCKER_HUB
    } else {
        name
    };
    Some(match port {
        None | Some(443) => name.to_string(),
        Some(port) => format!("{name}:{port}"),
    })
}

/// Lower case letters and digits, with `.`, `_`, `__` or dashes between.
fn is_path_part(part: &str) -> bool {
    let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let mut separator = String::new();
    let mut after_plain = false;
    for b in part.bytes() {
        if plain(b) {
            let joined = matches!(separator.as_str(), "" | "." | "_" | "__")
                || separator.bytes().all(|b| b == b'-');
            if !joined || (!separator.is_empty() && !after_plain) {
                return false;
            }
            separator.clear();
            after_plain = true;
        } else if matches!(b, b'.' | b'_' | b'-') {
            separator.push(char::from(b));
        } else {
            return false;
        }
    }
    after_plain && separator.is_empty()
}

fn is_tag(tag: &str) -> bool {
    (1..=128).contains(&tag.len())
        && !tag.starts_with(['.', '-'])
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// `sha256:` and 64 lower case hex digits.
fn is_content_address(reference: &str) -> bool {
    reference.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// Whether `repository` is `path` or lies under it, by whole parts.
fn lies_under(repository: &str, path: &str) -> bool {
    repository
        .strip_prefix(path)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Whether the login kept for `registry`, a host with or without a path, is
/// for `reference`, an image's name in full. A host is compared whole, with
/// its port.
pub fn login_is_for(registry: &str, reference: &str) -> bool {
    let registry = registry.trim_end_matches('/');
    if registry.is_empty() {
        return false;
    }
    reference.strip_prefix(registry).is_some_and(|rest| {
        rest.starts_with('/') || (registry.contains('/') && rest.starts_with([':', '@']))
    })
}

/// Whether `reference` names an image as only a node's own store knows it: by
/// its content address, or by a run's name for an image it built.
pub fn is_of_own_store(reference: &str) -> bool {
    is_content_address(reference) || lies_under(reference, RUN_BUILT)
}

/// A path of `spec.step_images`: a registry, or one and a path in it.
fn configured_path(entry: &str) -> Result<String, String> {
    let refused = || {
        format!("spec.step_images: '{entry}' is not a registry's host name, alone or with a path")
    };
    let (host, path) = match entry.split_once('/') {
        Some((host, path)) => (host, Some(path)),
        None => (entry, None),
    };
    let host = normal_host(host).ok_or_else(refused)?;
    let host = without_port(&host);
    match path {
        None => Ok(host.to_string()),
        Some(path) if path.split('/').all(is_path_part) => Ok(format!("{host}/{path}")),
        Some(_) => Err(refused()),
    }
}

/// Which images a workspace may name on this node.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StepImages {
    kept: Vec<String>,
    shared: Vec<String>,
    tenants: Vec<String>,
}

impl StepImages {
    /// The rule `config`, the node's `spec.step_images`, sets. Absent, no
    /// path is kept; an image is named in full all the same.
    pub fn new(config: Option<&StepImagesConfig>) -> Result<Self, String> {
        let Some(config) = config else {
            return Ok(Self::default());
        };
        let paths = |entries: &[String]| -> Result<Vec<String>, String> {
            entries.iter().map(|e| configured_path(e)).collect()
        };
        let rule = Self {
            kept: paths(&config.kept)?,
            shared: paths(&config.shared)?,
            tenants: config.tenants.clone(),
        };
        for tenant in &rule.tenants {
            TenantId::new(tenant.as_str())
                .map_err(|e| format!("spec.step_images: '{tenant}' is no tenant: {e}"))?;
        }
        Ok(rule)
    }

    /// Whether the kept paths are kept for `tenant`.
    fn serves(&self, tenant: &TenantId) -> bool {
        tenant.is_system() || self.tenants.iter().any(|own| own == tenant.as_str())
    }

    /// `reference` in full, as the engine is given it, when `tenant` may name
    /// it; else the sentence it is refused with.
    pub fn admit(&self, reference: &str, tenant: &TenantId) -> Result<String, String> {
        let name = ImageName::parse(reference)?;
        let repository = name.repository();
        if lies_under(&repository, RUN_BUILT) {
            return Err(format!(
                "image {name}: only a step of the run that built it names an unpushed image"
            ));
        }
        let under = |paths: &[String]| paths.iter().any(|path| lies_under(&repository, path));
        if under(&self.kept) && !under(&self.shared) && !self.serves(tenant) {
            return Err(format!("image {name} is not one this workspace may use"));
        }
        Ok(name.to_string())
    }

    /// [`Self::admit`] for a step or a service of `run`, which may also name
    /// an unpushed image its own run built, by its whole content address or
    /// by the run's name for it (aegis-architecture ITEM-287).
    pub async fn admit_in_run(
        &self,
        images: Option<&dyn LocalImages>,
        reference: &str,
        tenant: &TenantId,
        run: uuid::Uuid,
    ) -> Result<String, String> {
        let reference = reference.trim();
        if is_of_own_store(reference) {
            admit_local_image(images, reference, run).await?;
            return Ok(reference.to_string());
        }
        self.admit(reference, tenant)
    }

    /// [`Self::admit_in_run`] for an image a build file fetches. The engine
    /// reads that name as the file has it, so where paths are kept a
    /// workspace they are not kept for writes the registry itself.
    pub async fn admit_in_build_file(
        &self,
        images: Option<&dyn LocalImages>,
        reference: &str,
        tenant: &TenantId,
        run: uuid::Uuid,
    ) -> Result<(), String> {
        let full = self.admit_in_run(images, reference, tenant, run).await?;
        let short = !is_content_address(reference) && host_and_rest(reference).0.is_none();
        if short && !self.kept.is_empty() && !self.serves(tenant) {
            return Err(format!(
                "image {reference} names no registry; write it as {full}"
            ));
        }
        Ok(())
    }
}

static OF_THIS_NODE: OnceLock<StepImages> = OnceLock::new();

static UNSET: StepImages = StepImages {
    kept: Vec::new(),
    shared: Vec::new(),
    tenants: Vec::new(),
};

/// Hold this node to `rule`. Called once at startup, before any work is
/// taken; a second call is ignored.
pub fn hold_this_node_to(rule: StepImages) {
    let _ = OF_THIS_NODE.set(rule);
}

/// The rule of this node. One value for the process, so that no way to a
/// container can be left without it.
pub fn of_this_node() -> &'static StepImages {
    OF_THIS_NODE.get().unwrap_or(&UNSET)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const DIGEST: &str = "3333333333333333333333333333333333333333333333333333333333333333";

    /// A workspace the kept paths of [`hold_this_process`] are kept for.
    pub(crate) const OWN: &str = "acme";

    fn config() -> StepImagesConfig {
        StepImagesConfig {
            kept: vec!["registry.kept.test/base".to_string()],
            shared: vec!["registry.kept.test/base/shared".to_string()],
            tenants: vec![OWN.to_string()],
        }
    }

    /// Hold this test process to one rule, the same whichever test asks.
    pub(crate) fn hold_this_process() {
        hold_this_node_to(StepImages::new(Some(&config())).unwrap());
    }

    fn full(reference: &str) -> Result<String, String> {
        ImageName::parse(reference).map(|name| name.to_string())
    }

    #[test]
    fn a_name_is_written_out_in_full() {
        let by_digest = format!("registry.test/acme/app@sha256:{DIGEST}");
        let by_both = format!("registry.test/acme/app:1@sha256:{DIGEST}");
        for (written, expected) in [
            ("alpine", "docker.io/library/alpine:latest"),
            (" alpine:3.20 ", "docker.io/library/alpine:3.20"),
            ("acme/app", "docker.io/acme/app:latest"),
            ("docker:24", "docker.io/library/docker:24"),
            ("a3f:1", "docker.io/library/a3f:1"),
            ("docker.io/alpine:3", "docker.io/library/alpine:3"),
            ("index.docker.io/acme/app:3", "docker.io/acme/app:3"),
            ("Registry.Test.:443/a/app:V1", "registry.test/a/app:V1"),
            ("a.test:5000/b_c/d__e/f--g:1", "a.test:5000/b_c/d__e/f--g:1"),
            ("localhost:5000/app:1", "localhost:5000/app:1"),
            (by_digest.as_str(), by_digest.as_str()),
            (by_both.as_str(), by_both.as_str()),
        ] {
            assert_eq!(full(written).as_deref(), Ok(expected), "{written}");
        }
    }

    #[test]
    fn what_does_not_read_as_a_name_in_a_registry_is_refused() {
        let hex_only = "2".repeat(64);
        let upper = format!("registry.test/app@sha256:{}", "A".repeat(64));
        let long = format!("registry.test/{}", "a".repeat(600));
        for written in [
            "",
            "  ",
            "a",
            "a3f",
            "A3F",
            "222222222222",
            hex_only.as_str(),
            "sha256:a3f",
            "sha256:",
            "docker-archive:/srv/app.tar",
            "oci:/srv/app",
            "oci:app",
            "dir:app",
            "dir:5000/app",
            "containers-storage:app",
            "containers-storage:[overlay@/srv]app",
            "docker://alpine",
            "https://registry.test/app",
            "registry.test/",
            "/app",
            "registry.test//app",
            "registry.test/App",
            "registry.test/../app",
            "registry.test/a..b",
            "registry.test/a___b",
            "registry.test/-a",
            "registry.test/a-",
            "registry.test:x/app",
            "registry.test:/app",
            "registry.test:99999/app",
            "registry..test/app",
            "registry.test/app:",
            "registry.test/app:1:2",
            "registry.test/app:1@sha256:a3f",
            "registry.test/app@md5:a3f",
            "registry.test/a pp",
            "app\nother",
            upper.as_str(),
            long.as_str(),
        ] {
            assert!(full(written).is_err(), "{written:?}: {:?}", full(written));
        }
    }

    #[test]
    fn a_kept_path_is_for_the_platforms_own_workspaces_however_it_is_written() {
        let rule = StepImages::new(Some(&config())).unwrap();
        let own = TenantId::new(OWN).unwrap();
        let other = TenantId::consumer();
        for kept in [
            "registry.kept.test/base:1",
            "registry.kept.test/base/app:1",
            "Registry.Kept.Test/base/app:1",
            "registry.kept.test./base/app:1",
            "registry.kept.test:443/base/app:1",
            "registry.kept.test:8443/base/app:1",
            "registry.kept.test/base/shared-not/app:1",
        ] {
            assert!(rule.admit(kept, &other).is_err(), "{kept}");
            assert!(rule.admit(kept, &own).is_ok(), "{kept}");
            assert!(rule.admit(kept, &TenantId::system()).is_ok(), "{kept}");
        }
        for open in [
            "registry.kept.test/base/shared/python:3",
            "registry.kept.test/base-other/app:1",
            "registry.kept.test/other/app:1",
            "alpine",
        ] {
            assert!(rule.admit(open, &other).is_ok(), "{open}");
        }
        // With no paths kept, a name is in full all the same.
        let unset = StepImages::new(None).unwrap();
        assert!(unset.admit("registry.kept.test/base/app:1", &other).is_ok());
        assert!(unset.admit("a3f", &own).is_err());
    }

    #[test]
    fn a_kept_host_keeps_every_path_of_it() {
        let rule = StepImages::new(Some(&StepImagesConfig {
            kept: vec!["localhost".to_string(), "docker.io/acme".to_string()],
            ..Default::default()
        }))
        .unwrap();
        for kept in [
            "localhost/app:1",
            "LOCALHOST/a/b:1",
            "acme/app",
            "index.docker.io/acme/app",
        ] {
            assert!(rule.admit(kept, &TenantId::consumer()).is_err(), "{kept}");
        }
    }

    #[test]
    fn a_path_or_a_tenant_that_reads_as_none_is_refused_at_the_start() {
        for entry in [
            "",
            "acme",
            "registry.test/",
            "registry.test/app:1",
            "https://registry.test",
        ] {
            let kept = StepImagesConfig {
                kept: vec![entry.to_string()],
                ..Default::default()
            };
            let shared = StepImagesConfig {
                shared: vec![entry.to_string()],
                ..Default::default()
            };
            assert!(StepImages::new(Some(&kept)).is_err(), "{entry:?}");
            assert!(StepImages::new(Some(&shared)).is_err(), "{entry:?}");
        }
        let tenants = StepImagesConfig {
            tenants: vec!["Not A Tenant".to_string()],
            ..Default::default()
        };
        assert!(StepImages::new(Some(&tenants)).is_err());
    }

    /// A store in which every image carries `0`'s name.
    struct Store(uuid::Uuid);

    #[async_trait::async_trait]
    impl LocalImages for Store {
        async fn tags_of(&self, _: &str) -> Result<Option<Vec<String>>, String> {
            Ok(Some(vec![format!("{RUN_BUILT}/{}/app:latest", self.0)]))
        }
    }

    #[tokio::test]
    async fn only_the_run_that_built_an_unpushed_image_names_it() {
        let rule = StepImages::new(Some(&config())).unwrap();
        let run = uuid::Uuid::from_u128(1);
        let store = Store(run);
        let tenant = TenantId::consumer();
        let address = format!("sha256:{DIGEST}");
        let named = format!("{RUN_BUILT}/{run}/app");
        for image in [address.as_str(), named.as_str()] {
            assert_eq!(
                rule.admit_in_run(Some(&store), image, &tenant, run)
                    .await
                    .as_deref(),
                Ok(image)
            );
            let other = uuid::Uuid::from_u128(2);
            for (images, run) in [(Some(&store), other), (None, run)] {
                let images = images.map(|store| store as &dyn LocalImages);
                let admitted = rule.admit_in_run(images, image, &tenant, run).await;
                assert!(admitted.is_err(), "{image}");
            }
        }
        // By no other spelling, and by no part of an id, even its own.
        for image in [
            format!("LOCALHOST/aegis-run/{run}/app"),
            format!("localhost:443/aegis-run/{run}/app"),
            "sha256:333333333333".to_string(),
            "333333333333".to_string(),
            DIGEST.to_string(),
        ] {
            let admitted = rule.admit_in_run(Some(&store), &image, &tenant, run).await;
            assert!(admitted.is_err(), "{image}");
        }
        // An agent is no step of a run.
        assert!(rule.admit(&named, &TenantId::system()).is_err());
    }

    #[tokio::test]
    async fn a_build_file_names_the_registry_where_paths_are_kept() {
        let rule = StepImages::new(Some(&config())).unwrap();
        let run = uuid::Uuid::from_u128(1);
        let own = TenantId::new(OWN).unwrap();
        let other = TenantId::consumer();
        let short = format!("app@sha256:{DIGEST}");
        let long = format!("docker.io/library/app@sha256:{DIGEST}");
        let kept = format!("registry.kept.test/base/app@sha256:{DIGEST}");
        for (image, tenant, admitted) in [
            (&short, &own, true),
            (&short, &other, false),
            (&long, &other, true),
            (&kept, &own, true),
            (&kept, &other, false),
        ] {
            let read = rule.admit_in_build_file(None, image, tenant, run).await;
            assert_eq!(read.is_ok(), admitted, "{image} for {tenant}: {read:?}");
        }
        let unset = StepImages::default();
        let read = unset.admit_in_build_file(None, &short, &other, run).await;
        assert_eq!(read, Ok(()));
    }
}
