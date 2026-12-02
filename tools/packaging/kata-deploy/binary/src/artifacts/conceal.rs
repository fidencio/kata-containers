// Copyright (c) 2026 Kata Containers community
//
// SPDX-License-Identifier: Apache-2.0

//! Job-mode host services for the Conceal proxy snapshotter and CRI image API.
use crate::{config::Config, utils};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_yaml::{Mapping, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const ROUTER_SOCKET: &str = "/run/kata-conceal/router/images.sock";
const IMAGE_ENDPOINT: &str = "unix:///run/kata-conceal/router/images.sock";
const COORDINATOR: &str = "/var/lib/kata-conceal-deploy";
const ROUTER_UNIT: &str = "kata-conceal-images-router";
const FEATURE: &str = "RuntimeClassInImageCriApi";
const KUBELET_CONFIG: &str = "/conceal-kubelet/config.yaml";

pub fn name(config: &Config) -> String {
    match config.multi_install_suffix.as_deref() {
        Some(suffix) if !suffix.is_empty() => format!("conceal-{suffix}"),
        _ => "conceal".into(),
    }
}

pub fn snapshot_socket(config: &Config) -> String {
    format!(
        "/run/kata-conceal/{}/snapshotter/snapshotter.sock",
        name(config)
    )
}

fn image_socket(config: &Config) -> String {
    format!("/run/kata-conceal/{}/images/images.sock", name(config))
}

pub fn ready_label(config: &Config) -> String {
    format!("katacontainers.io/{}-ready", name(config))
}

fn unit_names(config: &Config) -> [String; 2] {
    [
        format!("kata-{}-snapshotter", name(config)),
        format!("kata-{}-images", name(config)),
    ]
}

fn binary(config: &Config) -> PathBuf {
    Path::new(&config.host_install_dir).join("conceal-node/bin/conceal")
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Settings {
    pub data_dir: String,
    pub credentials_dir: String,
    pub kubelet_config_dir: String,
    #[serde(rename = "workerURL")]
    pub worker_url: String,
    pub containerd_socket: String,
    pub native_snapshotter: String,
    pub layer_parallelism: Option<usize>,
}

pub fn requested(config: &Config) -> bool {
    config
        .experimental_setup_snapshotter
        .as_ref()
        .is_some_and(|values| values.iter().any(|v| v == "conceal"))
}

pub fn validate_config(config: &Config) -> Result<()> {
    if let Some(settings) = &config.conceal {
        settings.validate()?;
        ensure!(
            clean_path(&config.host_install_dir),
            "Conceal installation directory must be a clean absolute path"
        );
    }
    ensure!(
        !requested(config) || config.conceal.is_some(),
        "snapshotter setup conceal requires snapshotter.conceal configuration"
    );
    let mapped = config
        .snapshotter_handler_mapping_for_arch
        .as_ref()
        .is_some_and(|m| {
            m.split(',').any(|entry| {
                entry
                    .split_once(':')
                    .is_some_and(|(_, value)| value.trim() == "conceal")
            })
        })
        || config
            .custom_runtimes
            .iter()
            .any(|r| r.containerd_snapshotter.as_deref() == Some("conceal"));
    ensure!(
        !mapped || requested(config),
        "a conceal runtime requires snapshotter.setup to include conceal"
    );
    if requested(config) {
        let suffix = config.multi_install_suffix.as_deref().unwrap_or_default();
        ensure!(
            suffix.len() <= 32
                && (suffix.is_empty()
                    || regex::Regex::new(r"^[a-z0-9]([a-z0-9-]*[a-z0-9])?$")?.is_match(suffix)),
            "Conceal installation suffix must be a DNS label of at most 32 characters"
        );
    }
    Ok(())
}

fn clean_path(value: &str) -> bool {
    Path::new(value).is_absolute()
        && value.len() > 1
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"/._-".contains(&c))
        && !value.ends_with('/')
        && !value.contains("//")
        && !value.split('/').any(|part| part == "." || part == "..")
}

impl Settings {
    fn validate(&self) -> Result<()> {
        for value in [
            &self.data_dir,
            &self.credentials_dir,
            &self.kubelet_config_dir,
            &self.containerd_socket,
        ] {
            ensure!(
                clean_path(value),
                "Conceal paths must be clean absolute paths without systemd substitutions"
            );
        }
        ensure!(
            Path::new(&self.data_dir).parent() == Some(Path::new("/var/lib")),
            "Conceal dataDir must be directly under /var/lib"
        );
        ensure!(
            self.data_dir != COORDINATOR,
            "Conceal dataDir is reserved for shared deployment state"
        );
        ensure!(
            regex::Regex::new(r"^https://127\.0\.0\.1:[0-9]{1,5}/prepare$")?
                .is_match(&self.worker_url),
            "Conceal workerURL must be the node-local HTTPS /prepare endpoint"
        );
        let port = self
            .worker_url
            .strip_prefix("https://127.0.0.1:")
            .unwrap_or_default()
            .strip_suffix("/prepare")
            .unwrap_or_default()
            .parse::<u16>()?;
        ensure!(port != 0, "Conceal worker port must be nonzero");
        ensure!(
            !self.native_snapshotter.is_empty()
                && !self.native_snapshotter.starts_with("conceal")
                && self
                    .native_snapshotter
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c)),
            "invalid Conceal nativeSnapshotter"
        );
        ensure!(
            (1..=128).contains(&self.layer_parallelism.unwrap_or(1)),
            "Conceal layerParallelism must be between 1 and 128"
        );
        Ok(())
    }

    fn units(&self, config: &Config) -> [String; 2] {
        let instance = name(config);
        let executable = binary(config);
        let executable = executable.display();
        let snapshot = snapshot_socket(config);
        let images = image_socket(config);
        let shared = format!("[Unit]\nDescription=Kata Conceal {{role}}\n{{order}}\n[Service]\nType=simple\nUser=root\nUMask=0077\nRuntimeDirectory=kata-conceal/{instance}/{{role}}\nRuntimeDirectoryMode=0700\nStateDirectory={}\nStateDirectoryMode=0700\nEnvironment=NO_PROXY=127.0.0.1,localhost,::1\nEnvironment=no_proxy=127.0.0.1,localhost,::1\nExecStart={executable} -root {} {{args}}\nRestart=on-failure\nRestartSec=2\nTimeoutStopSec=30\n\n[Install]\nWantedBy=multi-user.target\n", Path::new(&self.data_dir).file_name().unwrap().to_string_lossy(), self.data_dir);
        let snapshot = shared
            .replace("{role}", "snapshotter")
            .replace(
                "{order}",
                "Before=containerd.service kubelet.service\nAfter=network.target",
            )
            .replace("{args}", &format!("-socket {snapshot}"));
        let credentials = &self.credentials_dir;
        let layer_args = self
            .layer_parallelism
            .map(|slots| format!(" -cri-layer-parallelism {slots}"))
            .unwrap_or_default();
        let images = shared.replace("{role}", "images")
            .replace("{order}", "After=network.target containerd.service\nBefore=kubelet.service")
            .replace("{args}", &format!("-cri-image-socket {images} -containerd-socket {} -snapshotter {instance} -native-snapshotter {} -prepare-url {} -prepare-ca {credentials}/worker-ca.crt -prepare-client-cert {credentials}/client.crt -prepare-client-key {credentials}/client.key -worker-public-key {credentials}/worker.pub{layer_args}", self.containerd_socket, self.native_snapshotter, self.worker_url));
        [snapshot, images]
    }
}

fn key(name: &str) -> Value {
    Value::String(name.to_owned())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Before {
    endpoint: Option<Value>,
    feature: Option<Value>,
    had_features: bool,
}

fn before(document: &Mapping) -> Result<Before> {
    ensure!(
        document.get(key("kind")).and_then(Value::as_str) == Some("KubeletConfiguration"),
        "expected a kubeadm KubeletConfiguration"
    );
    let features = document.get(key("featureGates"));
    ensure!(
        features.is_none_or(Value::is_mapping),
        "kubelet featureGates is not a map"
    );
    Ok(Before {
        endpoint: document.get(key("imageServiceEndpoint")).cloned(),
        feature: features
            .and_then(Value::as_mapping)
            .and_then(|v| v.get(key(FEATURE)))
            .cloned(),
        had_features: features.is_some(),
    })
}

fn edit_kubelet(document: &mut Mapping, original: &Before, activate: bool) -> Result<()> {
    let current = before(document)?;
    ensure!(
        current.endpoint == original.endpoint || current.endpoint == Some(key(IMAGE_ENDPOINT)),
        "kubelet imageServiceEndpoint changed outside kata-deploy"
    );
    if activate {
        document.insert(key("imageServiceEndpoint"), key(IMAGE_ENDPOINT));
        let features = document
            .entry(key("featureGates"))
            .or_insert_with(|| Value::Mapping(Mapping::new()));
        features
            .as_mapping_mut()
            .unwrap()
            .insert(key(FEATURE), Value::Bool(true));
    } else {
        match &original.endpoint {
            Some(value) => {
                document.insert(key("imageServiceEndpoint"), value.clone());
            }
            None => {
                document.remove(key("imageServiceEndpoint"));
            }
        }
        if let Some(features) = document
            .get_mut(key("featureGates"))
            .and_then(Value::as_mapping_mut)
        {
            if features.get(key(FEATURE)) == Some(&Value::Bool(true)) {
                match &original.feature {
                    Some(value) => {
                        features.insert(key(FEATURE), value.clone());
                    }
                    None => {
                        features.remove(key(FEATURE));
                    }
                }
            }
            if features.is_empty() && !original.had_features {
                document.remove(key("featureGates"));
            }
        }
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct Ownership {
    settings: Settings,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Member {
    owner: String,
    data_dir: String,
    image_socket: String,
}

#[derive(Serialize, Deserialize)]
struct Coordinator {
    version: u32,
    containerd_socket: String,
    native_snapshotter: String,
    kubelet_config_dir: String,
    kubelet: Before,
    members: BTreeMap<String, Member>,
}

impl Coordinator {
    fn register(&mut self, config: &Config, settings: &Settings) -> Result<()> {
        ensure!(
            self.version == 1,
            "unsupported Conceal router ownership version"
        );
        ensure!(
            self.containerd_socket == settings.containerd_socket
                && self.native_snapshotter == settings.native_snapshotter
                && self.kubelet_config_dir == settings.kubelet_config_dir,
            "Conceal installations must agree on native containerd and kubelet configuration"
        );
        let instance = name(config);
        if let Some(member) = self.members.get(&instance) {
            ensure!(
                member.owner == config.host_install_dir,
                "Conceal instance is owned by a different installation"
            );
        }
        ensure!(
            !self
                .members
                .iter()
                .any(|(key, value)| key != &instance && value.data_dir == settings.data_dir),
            "Conceal installations must have separate data directories"
        );
        self.members.insert(
            instance,
            Member {
                owner: config.host_install_dir.clone(),
                data_dir: settings.data_dir.clone(),
                image_socket: image_socket(config),
            },
        );
        Ok(())
    }
}

fn coordinator_path() -> PathBuf {
    Path::new(COORDINATOR).join("ownership.json")
}

fn save_coordinator(state: &Coordinator) -> Result<()> {
    // Ownership is persisted first so an interrupted install can be retried.
    atomic_write(&coordinator_path(), &serde_json::to_vec(state)?)?;
    let routes: BTreeMap<_, _> = state
        .members
        .iter()
        .map(|(name, member)| (name, &member.image_socket))
        .collect();
    atomic_write(
        &Path::new(COORDINATOR).join("routes.json"),
        &serde_json::to_vec(&serde_json::json!({"version": 1, "routes": routes}))?,
    )?;
    Ok(())
}

fn monitor_config(config: &Config, settings: &Settings) -> serde_json::Value {
    serde_json::json!({"node": config.node_name, "label": ready_label(config),
        "snapshotter": name(config), "snapshotSocket": snapshot_socket(config),
        "imageSocket": image_socket(config), "routerSocket": ROUTER_SOCKET,
        "containerdSocket": settings.containerd_socket, "workerURL": settings.worker_url,
        "credentialsDir": settings.credentials_dir})
}

fn monitor_unit(config: &Config) -> String {
    let executable = binary(config);
    let executable = executable.display();
    let settings = Path::new(&config.host_install_dir).join("conceal-readiness.json");
    let settings = settings.display();
    format!("[Unit]\nDescription=Kata Conceal readiness for {}\nAfter=containerd.service kubelet.service\n[Service]\nType=simple\nUser=root\nUMask=0077\nEnvironment=NO_PROXY=127.0.0.1,localhost,::1\nEnvironment=no_proxy=127.0.0.1,localhost,::1\nExecStart={executable} -node-readiness-config {settings}\nExecStopPost={executable} -node-readiness-config {settings} -node-readiness-close\nRestart=always\nRestartSec=2\nTimeoutStopSec=30\n[Install]\nWantedBy=multi-user.target\n", name(config))
}

pub async fn close_gate(config: &Config) -> Result<()> {
    if config.conceal.is_none() && !marker(config).exists() {
        return Ok(());
    }
    let settings = config
        .conceal
        .as_ref()
        .context("retain Conceal settings until decommissioning completes")?;
    let monitor = format!("kata-{}-readiness", name(config));
    if unit_path(&monitor).exists() {
        ensure!(
            fs::read_to_string(unit_path(&monitor))? == monitor_unit(config),
            "Conceal readiness service is unowned or modified"
        );
        utils::host_systemctl(&["stop", &monitor]).await?;
    }
    let executable = binary(config);
    if !executable.exists() {
        fs::create_dir_all(
            executable
                .parent()
                .context("missing Conceal binary parent")?,
        )?;
        atomic_write(&executable, &fs::read("/conceal-binaries/conceal")?)?;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755))?;
    }
    let readiness = Path::new(&config.host_install_dir).join("conceal-readiness.json");
    atomic_write(
        &readiness,
        &serde_json::to_vec(&monitor_config(config, settings))?,
    )?;
    // Per-node installation Jobs have no Kubernetes token. Run this bounded
    // operation on the host using kubelet's own-node credentials, as the monitor does.
    let closer = format!("kata-{}-gate-close", name(config));
    let content = format!("[Unit]\nDescription=Close Conceal scheduling gate\n[Service]\nType=oneshot\nExecStart={} -node-readiness-config {} -node-readiness-close\nTimeoutStartSec=20\n", executable.display(), readiness.display());
    if unit_path(&closer).exists() {
        ensure!(
            fs::read_to_string(unit_path(&closer))? == content,
            "Conceal gate-close service is unowned or modified"
        );
    }
    atomic_write(&unit_path(&closer), content.as_bytes())?;
    utils::host_systemctl(&["daemon-reload"]).await?;
    utils::restart_host_oneshot(&closer).await?;
    Ok(())
}

pub async fn start_readiness(config: &Config) -> Result<()> {
    if requested(config) {
        let monitor = format!("kata-{}-readiness", name(config));
        utils::host_systemctl(&["enable", &monitor]).await?;
        utils::host_systemctl(&["restart", &monitor]).await?;
    }
    Ok(())
}

fn router_unit(state: &Coordinator) -> String {
    format!("[Unit]\nDescription=Kata Conceal image service router\nAfter=containerd.service\nBefore=kubelet.service\n[Service]\nType=simple\nUser=root\nUMask=0077\nRuntimeDirectory=kata-conceal/router\nRuntimeDirectoryMode=0700\nExecStart={COORDINATOR}/bin/conceal -cri-image-router-config {COORDINATOR}/routes.json -cri-image-socket {ROUTER_SOCKET} -containerd-socket {} -native-snapshotter {}\nRestart=always\nRestartSec=2\n[Install]\nWantedBy=multi-user.target\n", state.containerd_socket, state.native_snapshotter)
}

fn marker(config: &Config) -> PathBuf {
    Path::new(&config.host_install_dir).join("conceal-owner.json")
}
fn unit_path(name: &str) -> PathBuf {
    PathBuf::from(format!("/etc/systemd/system/{name}.service"))
}

fn atomic_write(path: &Path, content: &[u8]) -> Result<bool> {
    if fs::read(path).is_ok_and(|bytes| bytes == content) {
        return Ok(false);
    }
    let permissions = fs::metadata(path)
        .map(|m| m.permissions())
        .unwrap_or_else(|_| fs::Permissions::from_mode(0o600));
    let temporary = path.with_extension(format!(
        "kata-conceal-{}",
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
    ));
    let result = (|| -> Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.set_permissions(permissions)?;
        file.write_all(content)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result?;
    Ok(true)
}

fn verify_units(config: &Config, settings: &Settings) -> Result<()> {
    for (name, expected) in unit_names(config).iter().zip(settings.units(config)) {
        if unit_path(name).exists() {
            ensure!(
                fs::read_to_string(unit_path(name))? == expected,
                "refusing to overwrite an unowned or modified {name}.service"
            );
        }
    }
    Ok(())
}

pub async fn validate_host(config: &Config, runtime: &str, staged: bool) -> Result<()> {
    ensure!(staged, "Conceal requires Job deployment mode");
    ensure!(
        runtime == "containerd",
        "Conceal currently supports standalone containerd with kubeadm"
    );
    let version = config.resolve_container_runtime_version().await?;
    let numbers: Vec<_> = version
        .trim_start_matches("containerd://")
        .split('.')
        .collect();
    ensure!(
        numbers.len() >= 2
            && (numbers[0].parse::<u32>()? > 2
                || numbers[0] == "2" && numbers[1].parse::<u32>()? >= 3),
        "Conceal requires containerd 2.3 or later"
    );
    for name in ["worker-ca.crt", "client.crt", "client.key", "worker.pub"] {
        ensure!(
            Path::new("/conceal-credentials").join(name).is_file(),
            "missing Conceal node credential {name}"
        );
    }
    let private = fs::metadata("/conceal-credentials/client.key")?;
    ensure!(
        private.uid() == 0 && private.mode() & 0o077 == 0,
        "Conceal client key must be root-owned and private"
    );
    ensure!(
        Path::new("/host-usr/bin/kubectl").is_file(),
        "Conceal readiness requires host /usr/bin/kubectl"
    );
    let help = std::process::Command::new("/conceal-binaries/conceal")
        .arg("-help")
        .output()
        .context("run the staged Conceal node binary")?;
    ensure!(
        String::from_utf8_lossy(&help.stderr).contains("-cri-image-router-config")
            && String::from_utf8_lossy(&help.stderr).contains("-node-readiness-config"),
        "Conceal node payload does not support the multi-install image router"
    );
    let document: Mapping = serde_yaml::from_slice(&fs::read(KUBELET_CONFIG)?)?;
    before(&document)?;
    Ok(())
}

pub async fn install(config: &Config) -> Result<()> {
    let settings = config
        .conceal
        .as_ref()
        .context("missing Conceal configuration")?;
    let path = marker(config);
    if path.exists() {
        let owned: Ownership = serde_json::from_slice(&fs::read(&path)?)?;
        ensure!(
            &owned.settings == settings,
            "decommission Conceal before changing its host configuration"
        );
        verify_units(config, settings)?;
    } else {
        ensure!(
            unit_names(config)
                .iter()
                .all(|name| !unit_path(name).exists()),
            "Conceal service names are already owned outside this installation"
        );
    }
    let mut state: Coordinator = if coordinator_path().exists() {
        serde_json::from_slice(&fs::read(coordinator_path())?)?
    } else {
        ensure!(
            !unit_path(ROUTER_UNIT).exists(),
            "Conceal router service is owned outside kata-deploy"
        );
        let document: Mapping = serde_yaml::from_slice(&fs::read(KUBELET_CONFIG)?)?;
        let original = before(&document)?;
        ensure!(
            original.endpoint.as_ref().is_none_or(
                |v| v.as_str() == Some(&format!("unix://{}", settings.containerd_socket))
            ),
            "refusing to replace another image-service wrapper"
        );
        Coordinator {
            version: 1,
            containerd_socket: settings.containerd_socket.clone(),
            native_snapshotter: settings.native_snapshotter.clone(),
            kubelet_config_dir: settings.kubelet_config_dir.clone(),
            kubelet: original,
            members: BTreeMap::new(),
        }
    };
    state.register(config, settings)?;
    let monitor = format!("kata-{}-readiness", name(config));
    if unit_path(&monitor).exists() {
        ensure!(
            path.exists() && fs::read_to_string(unit_path(&monitor))? == monitor_unit(config),
            "Conceal readiness service is unowned or modified"
        );
    }
    let router = router_unit(&state);
    if unit_path(ROUTER_UNIT).exists() {
        ensure!(
            fs::read_to_string(unit_path(ROUTER_UNIT))? == router,
            "Conceal router service was modified outside kata-deploy"
        );
    }
    fs::create_dir_all(
        binary(config)
            .parent()
            .context("missing Conceal binary parent")?,
    )?;
    atomic_write(&binary(config), &fs::read("/conceal-binaries/conceal")?)?;
    fs::set_permissions(binary(config), fs::Permissions::from_mode(0o755))?;
    fs::create_dir_all(Path::new(COORDINATOR).join("bin"))?;
    // The node-wide router must survive removal of whichever install created it.
    // Keep its protocol-v1 binary until the last owner leaves.
    let router_binary = Path::new(COORDINATOR).join("bin/conceal");
    if !router_binary.exists() {
        atomic_write(&router_binary, &fs::read(binary(config))?)?;
        fs::set_permissions(&router_binary, fs::Permissions::from_mode(0o755))?;
    }
    atomic_write(
        &path,
        &serde_json::to_vec(&Ownership {
            settings: settings.clone(),
        })?,
    )?;
    save_coordinator(&state)?;
    atomic_write(
        &Path::new(&config.host_install_dir).join("conceal-readiness.json"),
        &serde_json::to_vec(&monitor_config(config, settings))?,
    )?;
    atomic_write(&unit_path(&monitor), monitor_unit(config).as_bytes())?;
    for (name, content) in unit_names(config).iter().zip(settings.units(config)) {
        atomic_write(&unit_path(name), content.as_bytes())?;
    }
    let router_changed = atomic_write(&unit_path(ROUTER_UNIT), router.as_bytes())?;
    utils::host_systemctl(&["daemon-reload"]).await?;
    for name in unit_names(config) {
        utils::host_systemctl(&["enable", &name]).await?;
        utils::host_systemctl(&["restart", &name]).await?;
    }
    utils::host_systemctl(&["enable", ROUTER_UNIT]).await?;
    if router_changed
        || utils::host_systemctl(&["is-active", "--quiet", ROUTER_UNIT])
            .await
            .is_err()
    {
        utils::host_systemctl(&["restart", ROUTER_UNIT]).await?;
    }
    Ok(())
}

pub async fn activate(config: &Config) -> Result<()> {
    let owned: Ownership = serde_json::from_slice(&fs::read(marker(config))?)?;
    verify_units(config, &owned.settings)?;
    let state: Coordinator = serde_json::from_slice(&fs::read(coordinator_path())?)?;
    // Native pulls remain available before the preparation VM is authorized.
    for socket in [
        snapshot_socket(config),
        image_socket(config),
        ROUTER_SOCKET.into(),
    ] {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            if tokio::net::UnixStream::connect(&socket).await.is_ok() {
                break;
            }
            ensure!(
                tokio::time::Instant::now() < deadline,
                "Conceal local service did not become ready: {socket}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    let mut document: Mapping = serde_yaml::from_slice(&fs::read(KUBELET_CONFIG)?)?;
    edit_kubelet(&mut document, &state.kubelet, true)?;
    if atomic_write(
        Path::new(KUBELET_CONFIG),
        serde_yaml::to_string(&document)?.as_bytes(),
    )? {
        utils::host_systemctl(&["restart", "kubelet"]).await?;
    }
    Ok(())
}

pub async fn uninstall(config: &Config) -> Result<()> {
    let path = marker(config);
    if !path.exists() {
        return Ok(());
    }
    ensure!(
        config.conceal.is_some(),
        "retain snapshotter.conceal configuration until decommissioning completes"
    );
    close_gate(config).await?;
    let monitor = format!("kata-{}-readiness", name(config));
    if unit_path(&monitor).exists() {
        ensure!(
            fs::read_to_string(unit_path(&monitor))? == monitor_unit(config),
            "Conceal readiness service was modified outside kata-deploy"
        );
        utils::host_systemctl(&["disable", "--now", &monitor]).await?;
        fs::remove_file(unit_path(&monitor))?;
    }
    let owned: Ownership = serde_json::from_slice(&fs::read(&path)?)?;
    verify_units(config, &owned.settings)?;
    let mut state: Coordinator = serde_json::from_slice(&fs::read(coordinator_path())?)?;
    let instance = name(config);
    ensure!(
        state
            .members
            .get(&instance)
            .is_none_or(|m| m.owner == config.host_install_dir),
        "Conceal instance ownership mismatch"
    );
    state.members.remove(&instance);
    if state.members.is_empty() {
        let mut document: Mapping = serde_yaml::from_slice(&fs::read(KUBELET_CONFIG)?)?;
        edit_kubelet(&mut document, &state.kubelet, false)?;
        if atomic_write(
            Path::new(KUBELET_CONFIG),
            serde_yaml::to_string(&document)?.as_bytes(),
        )? {
            utils::host_systemctl(&["restart", "kubelet"]).await?;
        }
        utils::host_systemctl(&["disable", "--now", ROUTER_UNIT]).await?;
        fs::remove_file(unit_path(ROUTER_UNIT))?;
    }
    save_coordinator(&state)?;
    for name in unit_names(config).iter().rev() {
        if unit_path(name).exists() {
            utils::host_systemctl(&["disable", "--now", name]).await?;
            fs::remove_file(unit_path(name))?;
        }
    }
    utils::host_systemctl(&["daemon-reload"]).await?;
    fs::remove_file(path)?;
    fs::remove_file(unit_path(&format!("kata-{}-gate-close", name(config))))?;
    utils::host_systemctl(&["daemon-reload"]).await?;
    if state.members.is_empty() {
        for file in ["ownership.json", "routes.json", "bin/conceal"] {
            fs::remove_file(Path::new(COORDINATOR).join(file))?;
        }
    }
    // Data/metadata and credentials intentionally outlive removal.
    Ok(())
}

pub async fn remove_unrequested(config: &Config) -> Result<()> {
    if !requested(config) {
        uninstall(config).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifacts::install::tests::test_config;

    fn settings(data: &str) -> Settings {
        Settings {
            data_dir: data.into(),
            credentials_dir: "/etc/conceal-a".into(),
            kubelet_config_dir: "/var/lib/kubelet".into(),
            worker_url: "https://127.0.0.1:35802/prepare".into(),
            containerd_socket: "/run/containerd/containerd.sock".into(),
            native_snapshotter: "overlayfs".into(),
            layer_parallelism: None,
        }
    }

    #[test]
    fn multi_install_ownership_and_native_restore() {
        let mut a = test_config("qemu-tdx-runtime-rs", "/opt/kata-a");
        a.multi_install_suffix = Some("a".into());
        let mut b = a.clone();
        b.host_install_dir = "/opt/kata-b".into();
        b.multi_install_suffix = Some("b".into());
        let initial: Mapping = serde_yaml::from_str("kind: KubeletConfiguration\nfeatureGates:\n  OtherGate: false\nclusterDNS: [10.96.0.10]\n").unwrap();
        let original = before(&initial).unwrap();
        let sa = settings("/var/lib/conceal-a");
        let sb = settings("/var/lib/conceal-b");
        let mut state = Coordinator {
            version: 1,
            containerd_socket: sa.containerd_socket.clone(),
            native_snapshotter: sa.native_snapshotter.clone(),
            kubelet_config_dir: sa.kubelet_config_dir.clone(),
            kubelet: original,
            members: BTreeMap::new(),
        };
        state.register(&a, &sa).unwrap();
        assert!(
            state.register(&b, &sa).is_err(),
            "shared cache must be rejected"
        );
        state.register(&b, &sb).unwrap();
        assert_ne!(snapshot_socket(&a), snapshot_socket(&b));
        assert_ne!(ready_label(&a), ready_label(&b));
        assert!(sa.units(&a)[1].contains("-snapshotter conceal-a"));
        let mut kubelet = initial.clone();
        edit_kubelet(&mut kubelet, &state.kubelet, true).unwrap();
        state.members.remove(&name(&a));
        assert_eq!(state.members.len(), 1);
        assert!(state.members.contains_key("conceal-b"));
        assert_eq!(
            kubelet.get(key("imageServiceEndpoint")),
            Some(&key(IMAGE_ENDPOINT))
        );
        state.members.remove(&name(&b));
        assert!(state.members.is_empty());
        edit_kubelet(&mut kubelet, &state.kubelet, false).unwrap();
        assert_eq!(kubelet, initial);
    }

    #[test]
    fn rejects_instance_and_kubelet_ownership_conflicts() {
        let a = test_config("qemu", "/opt/kata-a");
        let sa = settings("/var/lib/conceal-a");
        let initial: Mapping = serde_yaml::from_str("kind: KubeletConfiguration\n").unwrap();
        let mut state = Coordinator {
            version: 1,
            containerd_socket: sa.containerd_socket.clone(),
            native_snapshotter: sa.native_snapshotter.clone(),
            kubelet_config_dir: sa.kubelet_config_dir.clone(),
            kubelet: before(&initial).unwrap(),
            members: BTreeMap::new(),
        };
        state.register(&a, &sa).unwrap();
        let mut impostor = a.clone();
        impostor.host_install_dir = "/opt/other".into();
        assert!(state.register(&impostor, &sa).is_err());
        let mut changed = initial.clone();
        changed.insert(key("imageServiceEndpoint"), key("unix:///other.sock"));
        assert!(edit_kubelet(&mut changed, &state.kubelet, true).is_err());
        assert!(edit_kubelet(&mut changed, &state.kubelet, false).is_err());
        let mut different_native = sa;
        different_native.native_snapshotter = "erofs".into();
        assert!(state.register(&a, &different_native).is_err());
    }

    #[test]
    fn validates_scoped_names_and_paths() {
        let mut config = test_config("qemu", "/opt/kata");
        config.experimental_setup_snapshotter = Some(vec!["conceal".into()]);
        config.conceal = Some(settings("/var/lib/conceal-a"));
        config.multi_install_suffix = Some("tenant-a".into());
        validate_config(&config).unwrap();
        for suffix in ["../escape", "a/b", "_bad", "bad-", "UPPER"] {
            config.multi_install_suffix = Some(suffix.into());
            assert!(validate_config(&config).is_err(), "{suffix}");
        }
        assert!(settings(COORDINATOR).validate().is_err());
        assert!(settings("/var/lib/./kata-conceal-deploy")
            .validate()
            .is_err());
        let mut invalid = settings("/var/lib/conceal-a");
        invalid.worker_url = "https://other.example/prepare".into();
        assert!(invalid.validate().is_err());
    }
}
