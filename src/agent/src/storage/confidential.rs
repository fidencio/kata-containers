// Copyright (c) 2026 Kata Containers contributors
//
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::io::Write;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{anyhow, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use kata_types::dmverity::{
    create_dmverity_device, destroy_dm_device_at_path, destroy_partition_dmverity_device,
    DmVerityInfo,
};
use kata_types::mount::{
    CONFIDENTIAL_LAYER_DESCRIPTOR, CONFIDENTIAL_UPPER_MOUNT, KATA_VIRTUAL_VOLUME_IMAGE_GUEST_PULL,
    MAX_CONFIDENTIAL_DESCRIPTOR_BYTES,
};
use nix::sys::stat::{major, minor};
use protocols::agent::Storage;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{UnparsedPublicKey, ED25519};
use rustjail::container::WAIT_PID_LOCKER;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::has_confidential_storage_option;
const KEY_DIRECTORY: &str = "/etc/kata-containers/confidential-rootfs.keys";
const SIGNATURE_DOMAIN: &[u8] = b"confidential-snapshotter/layer/v1\0";
const VERITY_BLOCK_SIZE: u64 = 4096;
const SECTOR_SIZE: u64 = 512;
const MAX_LAYERS: usize = 128;
const KEY_BYTES: usize = 32;

#[derive(Deserialize)]
struct Policy {
    manifests: Vec<String>,
    public_key: String,
    key_repository: Option<String>,
    #[serde(default)]
    allow_builtin_pause: bool,
    // Set by guest-owner policy. The host cannot select the source repository.
    publisher_images: Option<std::collections::BTreeMap<String, String>>,
    #[serde(default)]
    unsigned_manifests: Vec<String>,
}

#[derive(Deserialize)]
struct Envelope {
    payload: String,
    signature: String,
}

#[derive(Deserialize)]
struct Verity {
    data_blocks: u64,
    root: String,
    salt: String,
}

impl Verity {
    fn valid(&self, max_blocks: u64) -> bool {
        self.data_blocks > 0
            && self.data_blocks < max_blocks
            && valid_hash(&self.root)
            && valid_hash(&self.salt)
    }

    fn mapping_info(&self, no_superblock: bool) -> DmVerityInfo {
        DmVerityInfo {
            hashtype: "sha256".into(),
            hash: self.root.clone(),
            blocknum: self.data_blocks,
            blocksize: VERITY_BLOCK_SIZE,
            hashsize: VERITY_BLOCK_SIZE,
            offset: self.data_blocks * VERITY_BLOCK_SIZE,
            salt: Some(self.salt.clone()),
            hash_type: 1,
            no_superblock,
        }
    }
}

#[derive(Deserialize)]
pub(super) struct Layer {
    version: u32,
    manifest: String,
    layer: String,
    chain_id: String,
    blob: String,
    key_ref: String,
    size: u64,
    diff_id: String,
    config: String,
    index: usize,
    count: usize,
    verity: Verity,
    erofs_verity: Verity,
}

fn read_policy() -> Result<Option<Policy>> {
    match crate::initdata::confidential_rootfs_policy() {
        Some(raw) => {
            let policy: Policy =
                serde_json::from_str(raw).context("read rootfs policy from InitData")?;
            ensure!(
                !policy.manifests.is_empty(),
                "missing authorized confidential manifests"
            );
            if let Some(repository) = &policy.key_repository {
                ensure!(
                    valid_key_repository(repository),
                    "invalid confidential key repository"
                );
            }
            for manifest in &policy.manifests {
                sha256_hex(manifest)?;
            }
            policy.validate_publisher_policy()?;
            Ok(Some(policy))
        }
        None => Ok(None),
    }
}

pub(crate) fn check_rootfs_policy(
    storages: &[Storage],
    root: Option<&Path>,
    is_pod_sandbox: bool,
) -> Result<()> {
    let confidential: Vec<_> = storages
        .iter()
        .filter(|storage| has_confidential_storage_option(storage))
        .collect();
    let policy = read_policy()?;
    // This handler ignores the host image name for sandbox containers and uses
    // the guest-resident CoCo bundle, including its process specification.
    // Require explicit guest authorization and a single rootfs provider.
    if confidential.is_empty()
        && policy
            .as_ref()
            .is_some_and(|policy| policy.allow_builtin_pause)
        && builtin_pause_rootfs(storages, root, is_pod_sandbox)
    {
        return Ok(());
    }
    ensure!(
        policy.is_some() != confidential.is_empty(),
        "guest rootfs policy and confidential storage do not match"
    );
    if !confidential.is_empty() {
        let root = root.context("confidential rootfs requires a guest mount point")?;
        ensure!(
            storages
                .iter()
                .all(|storage| storage.driver != KATA_VIRTUAL_VOLUME_IMAGE_GUEST_PULL),
            "guest image pull cannot be combined with a confidential rootfs"
        );
        ensure!(
            confidential.iter().all(|storage| {
                super::multi_layer_erofs::is_multi_layer_storage(storage)
                    && !storage.shared
                    && Path::new(&storage.mount_point) == root
            }),
            "confidential devices must belong to the container rootfs"
        );
        ensure!(
            storages
                .iter()
                .filter(|storage| Path::new(&storage.mount_point) == root)
                .all(has_confidential_storage_option),
            "ordinary storage cannot use the confidential rootfs mount point"
        );
    }
    Ok(())
}

fn builtin_pause_rootfs(storages: &[Storage], root: Option<&Path>, is_pod_sandbox: bool) -> bool {
    let Some(root) = root else { return false };
    let mut providers = storages
        .iter()
        .filter(|storage| Path::new(&storage.mount_point) == root);
    is_pod_sandbox
        && providers
            .next()
            .is_some_and(|storage| storage.driver == KATA_VIRTUAL_VOLUME_IMAGE_GUEST_PULL)
        && providers.next().is_none()
}

fn sha256_hex(value: &str) -> Result<&str> {
    let hex = value
        .strip_prefix("sha256:")
        .context("expected SHA-256 digest")?;
    ensure!(valid_hash(hex), "invalid SHA-256 digest");
    Ok(hex)
}

fn valid_hash(hex: &str) -> bool {
    hex.len() == 64
        && hex
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn valid_key_repository(repository: &str) -> bool {
    let mut bytes = repository.bytes();
    (1..=63).contains(&repository.len())
        && bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        && bytes
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"_-".contains(&byte))
}

impl Policy {
    fn validate_publisher_policy(&self) -> Result<()> {
        if let Some(images) = &self.publisher_images {
            for (manifest, reference) in images {
                ensure!(
                    self.manifests.contains(manifest),
                    "publisher source specified for an unapproved manifest"
                );
                publisher_digest(reference)?;
            }
        }
        ensure!(
            self.unsigned_manifests
                .iter()
                .all(|manifest| self.manifests.contains(manifest)),
            "unsigned exception specified for an unapproved manifest"
        );
        for manifest in &self.manifests {
            self.publisher_source(manifest)?;
        }
        Ok(())
    }

    fn publisher_source(&self, manifest: &str) -> Result<Option<&str>> {
        if self.publisher_images.is_none() && self.unsigned_manifests.is_empty() {
            return Ok(None);
        }
        let source = self
            .publisher_images
            .as_ref()
            .and_then(|images| images.get(manifest));
        let allow_unsigned = self
            .unsigned_manifests
            .iter()
            .any(|entry| entry == manifest);
        match (source, allow_unsigned) {
            (Some(reference), false) => Ok(Some(reference)),
            (None, true) => Ok(None),
            _ => anyhow::bail!("each approved manifest requires exactly one publisher policy"),
        }
    }
}

pub(super) async fn verify_group(upper: &Storage, lowers: &[&Storage]) -> Result<Vec<Layer>> {
    let policy = read_policy()?.context("confidential rootfs requires a guest trust policy")?;
    let layers = verify_layers(&policy, upper, lowers)?;
    let manifest = &layers.first().context("missing verified layers")?.manifest;
    if let Some(reference) = policy.publisher_source(manifest)? {
        let cdh = crate::confidential_data_hub::CDH_CLIENT
            .get()
            .context("CDH is required for guest publisher verification")?;
        let metadata = cdh
            .verify_image(reference)
            .await
            .context("verify publisher policy inside PodVM")?;
        verify_publisher_metadata(reference, &layers, &metadata)?;
    }
    Ok(layers)
}

fn publisher_digest(reference: &str) -> Result<&str> {
    let (repository, digest) = reference
        .split_once('@')
        .context("publisher image requires a digest-pinned repository")?;
    ensure!(!repository.is_empty(), "publisher repository is empty");
    sha256_hex(digest)?;
    Ok(digest)
}

fn verify_publisher_metadata(
    reference: &str,
    layers: &[Layer],
    metadata: &protocols::confidential_data_hub::ImageVerifyResponse,
) -> Result<()> {
    ensure!(
        !layers.is_empty()
            && metadata.source_digest == publisher_digest(reference)?
            && metadata.layer_digests.len() == layers.len()
            && metadata.diff_ids.len() == layers.len(),
        "publisher metadata source or layer count mismatch"
    );
    for layer in layers {
        ensure!(
            layer.manifest == metadata.manifest_digest
                && layer.config == metadata.config_digest
                && metadata.layer_digests.get(layer.index) == Some(&layer.layer)
                && metadata.diff_ids.get(layer.index) == Some(&layer.diff_id),
            "publisher manifest and config do not authenticate the prepared layer"
        );
    }
    Ok(())
}

fn verify_layers(policy: &Policy, upper: &Storage, lowers: &[&Storage]) -> Result<Vec<Layer>> {
    ensure!(
        upper
            .driver_options
            .iter()
            .filter(|option| *option == CONFIDENTIAL_UPPER_MOUNT)
            .count()
            == 1
            && !upper
                .driver_options
                .iter()
                .any(|option| option.starts_with(CONFIDENTIAL_LAYER_DESCRIPTOR)),
        "expected one private encrypted upper"
    );
    ensure!(
        (1..=MAX_LAYERS).contains(&lowers.len()),
        "invalid confidential layer count"
    );
    let public = STANDARD
        .decode(&policy.public_key)
        .context("decode worker public key")?;
    ensure!(public.len() == 32, "expected a raw Ed25519 public key");
    let verifier = UnparsedPublicKey::new(&ED25519, public);
    let mut verified = Vec::with_capacity(lowers.len());
    // Incoming layers have overlay priority order, while the signed chain
    // starts at the bottom of the image.
    for (index, storage) in lowers.iter().rev().enumerate() {
        ensure!(
            !storage.shared
                && !storage
                    .driver_options
                    .iter()
                    .any(|option| option == CONFIDENTIAL_UPPER_MOUNT),
            "expected a read-only confidential lower"
        );
        let mut envelopes = storage
            .driver_options
            .iter()
            .filter_map(|option| option.strip_prefix(CONFIDENTIAL_LAYER_DESCRIPTOR));
        let envelope = envelopes
            .next()
            .context("missing signed layer descriptor")?;
        ensure!(
            envelopes.next().is_none() && envelope.len() <= MAX_CONFIDENTIAL_DESCRIPTOR_BYTES,
            "invalid signed layer descriptor"
        );
        let envelope: Envelope =
            serde_json::from_str(envelope).context("parse signed layer envelope")?;
        let payload = STANDARD
            .decode(envelope.payload)
            .context("decode signed layer payload")?;
        let signature = STANDARD
            .decode(envelope.signature)
            .context("decode layer signature")?;
        let mut message = Vec::with_capacity(SIGNATURE_DOMAIN.len() + payload.len());
        message.extend_from_slice(SIGNATURE_DOMAIN);
        message.extend_from_slice(&payload);
        verifier
            .verify(&message, &signature)
            .map_err(|_| anyhow!("invalid confidential layer signature"))?;
        let layer: Layer = serde_json::from_slice(&payload).context("parse verified layer")?;
        let previous: Option<&Layer> = verified.last();
        layer.validate(policy, index, lowers.len(), previous)?;
        verified.push(layer);
    }
    verified.reverse();
    Ok(verified)
}

impl Layer {
    fn validate(
        &self,
        policy: &Policy,
        index: usize,
        count: usize,
        previous: Option<&Self>,
    ) -> Result<()> {
        for digest in [
            &self.manifest,
            &self.layer,
            &self.chain_id,
            &self.blob,
            &self.diff_id,
            &self.config,
        ] {
            sha256_hex(digest)?;
        }
        let chain = match previous {
            Some(previous) => {
                ensure!(
                    self.config == previous.config && self.manifest == previous.manifest,
                    "layers have different OCI manifest or config digests"
                );
                let mut hash = Sha256::new();
                hash.update(previous.chain_id.as_bytes());
                hash.update(b" ");
                hash.update(self.diff_id.as_bytes());
                format!("sha256:{}", encode_hex(&hash.finalize()))
            }
            None => self.diff_id.clone(),
        };
        ensure!(
            self.version == 1
                && policy.manifests.contains(&self.manifest)
                && self.index == index
                && self.count == count
                && self.chain_id == chain,
            "descriptor does not match the authorized manifest or layer order"
        );
        let expected_key = match &policy.key_repository {
            Some(repository) => format!(
                "kbs:///{repository}/confidential-layer/{}",
                sha256_hex(&self.diff_id)?
            ),
            None => format!("fixture:{}", self.diff_id),
        };
        ensure!(
            self.key_ref == expected_key,
            "confidential layer key is outside the guest policy"
        );
        ensure!(
            self.size.is_multiple_of(VERITY_BLOCK_SIZE)
                && self.verity.valid(self.size / VERITY_BLOCK_SIZE),
            "invalid confidential layer geometry"
        );
        ensure!(
            self.erofs_verity.valid(self.verity.data_blocks),
            "invalid inner EROFS verity geometry"
        );
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct RootfsMappings {
    mount_point: String,
    layers: Vec<Mapping>,
}

impl RootfsMappings {
    pub(super) fn new(mount_point: String, layers: Vec<Mapping>) -> Self {
        Self {
            mount_point,
            layers,
        }
    }
}

impl Drop for RootfsMappings {
    fn drop(&mut self) {
        unmount(Path::new(&self.mount_point));
        self.layers.clear();
    }
}

pub(super) fn unmount(mount: &Path) {
    if let Err(err) = nix::mount::umount(mount) {
        if err != nix::errno::Errno::EINVAL && err != nix::errno::Errno::ENOENT {
            slog::warn!(slog_scope::logger(), "failed to unmount confidential backing"; "error" => %err);
        }
    }
}

// Own the mappings and backing mount until overlay setup completes. Dropping a
// partially setup layer releases resources in the opposite order.
#[derive(Debug)]
pub(crate) struct Mapping {
    name: String,
    verity: Option<String>,
    erofs_verity: Option<String>,
    mounted: Option<PathBuf>,
    opened: bool,
}

impl Mapping {
    fn new(name: String) -> Self {
        Self {
            name,
            verity: None,
            erofs_verity: None,
            mounted: None,
            opened: false,
        }
    }

    fn path(&self) -> String {
        format!("/dev/mapper/{}", self.name)
    }

    pub(super) fn mounted(&mut self, path: &Path) {
        self.mounted = Some(path.to_path_buf());
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        let logger = slog_scope::logger();
        if let Some(mount) = &self.mounted {
            unmount(mount);
        }
        if let Some(verity) = &self.erofs_verity {
            if let Err(err) = destroy_partition_dmverity_device(verity, &logger) {
                slog::warn!(logger, "failed to remove EROFS verity device"; "error" => %err);
            }
        }
        if self.opened {
            if let Err(err) = destroy_dm_device_at_path(&self.path()) {
                slog::warn!(logger, "failed to close confidential mapping"; "error" => %err);
            }
        }
        if let Some(verity) = &self.verity {
            if let Err(err) = destroy_partition_dmverity_device(verity, &logger) {
                slog::warn!(logger, "failed to remove confidential verity device"; "error" => %err);
            }
        }
    }
}

pub(super) async fn open_lower(device: &str, layer: &Layer) -> Result<(String, Mapping)> {
    let meta = fs::metadata(device)?;
    ensure!(
        meta.file_type().is_block_device(),
        "confidential lower must be a block device"
    );
    let rdev = meta.rdev();
    let sectors: u64 = fs::read_to_string(format!(
        "/sys/dev/block/{}:{}/size",
        major(rdev),
        minor(rdev)
    ))?
    .trim()
    .parse()
    .context("read confidential partition sectors")?;
    ensure!(
        sectors.checked_mul(SECTOR_SIZE) == Some(layer.size),
        "confidential partition size mismatch"
    );
    let key = if layer.key_ref.starts_with("kbs:///") {
        let cdh = crate::confidential_data_hub::CDH_CLIENT
            .get()
            .context("CDH is required for confidential layer keys")?;
        Zeroizing::new(
            cdh.get_resource(&layer.key_ref)
                .await
                .context("release confidential layer key through CDH")?,
        )
    } else {
        let path = Path::new(KEY_DIRECTORY).join(sha256_hex(&layer.diff_id)?);
        let metadata = fs::metadata(&path).context("locate guest fixture key")?;
        ensure!(
            metadata.is_file() && metadata.len() == KEY_BYTES as u64,
            "invalid guest fixture key"
        );
        Zeroizing::new(fs::read(path).context("read guest fixture key")?)
    };
    ensure!(
        key.len() == KEY_BYTES,
        "invalid confidential layer key length"
    );
    let verity = layer.verity.mapping_info(true);
    let mut mapping = Mapping::new(mapping_name()?);
    let verified = create_dmverity_device(&verity, Path::new(device)).await?;
    mapping.verity = Some(verified.clone());
    // Hold the lock until the waiter owns the exit status, even if the RPC is cancelled.
    let child_wait = WAIT_PID_LOCKER.clone().lock_owned().await;
    let mapping = tokio::task::spawn_blocking(move || -> Result<Mapping> {
        let _child_wait = child_wait;
        command(
            "cryptsetup",
            &[
                "open",
                "--readonly",
                "--type",
                "luks2",
                "--key-file",
                "-",
                &verified,
                &mapping.name,
            ],
            Some(key.as_slice()),
        )?;
        mapping.opened = true;
        Ok(mapping)
    })
    .await??;
    let inner = layer.erofs_verity.mapping_info(false);
    // Keep ownership through device creation so RPC cancellation still drops
    // the completed stack in reverse order.
    tokio::spawn(async move {
        let mut mapping = mapping;
        let verified = create_dmverity_device(&inner, Path::new(&mapping.path())).await?;
        mapping.erofs_verity = Some(verified.clone());
        Ok((verified, mapping))
    })
    .await?
}

pub(super) async fn open_upper(device: String) -> Result<(String, Mapping)> {
    // Hold the lock until the waiter owns the exit status, even if the RPC is cancelled.
    let child_wait = WAIT_PID_LOCKER.clone().lock_owned().await;
    tokio::task::spawn_blocking(move || {
        let _child_wait = child_wait;
        ensure!(
            fs::metadata(&device)?.file_type().is_block_device(),
            "private upper must be a block device"
        );
        let mut key = Zeroizing::new([0; KEY_BYTES]);
        SystemRandom::new()
            .fill(key.as_mut())
            .map_err(|_| anyhow!("generate ephemeral upper key"))?;
        let mut mapping = Mapping::new(mapping_name()?);
        command(
            "cryptsetup",
            &[
                "luksFormat",
                "--batch-mode",
                "--type",
                "luks2",
                "--pbkdf",
                "pbkdf2",
                "--pbkdf-force-iterations",
                "1000",
                "--key-file",
                "-",
                &device,
            ],
            Some(key.as_ref()),
        )?;
        command(
            "cryptsetup",
            &[
                "open",
                "--type",
                "luks2",
                "--key-file",
                "-",
                &device,
                &mapping.name,
            ],
            Some(key.as_ref()),
        )?;
        mapping.opened = true;
        command(
            "mkfs.ext4",
            &["-q", "-F", "-E", "nodiscard", &mapping.path()],
            None,
        )?;
        Ok((mapping.path(), mapping))
    })
    .await?
}

fn mapping_name() -> Result<String> {
    let mut nonce = [0; 16];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| anyhow!("generate mapping name"))?;
    let suffix = encode_hex(&nonce);
    Ok(format!("kata-confidential-{suffix}"))
}

fn encode_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn command(program: &str, args: &[&str], input: Option<&[u8]>) -> Result<()> {
    let mut command = Command::new(program);
    command.args(args);
    if let Some(input) = input {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("spawn {program}"))?;
        let mut stdin = child.stdin.take().context("open command stdin")?;
        let written = stdin.write_all(input);
        drop(stdin);
        let output = child
            .wait_with_output()
            .with_context(|| format!("wait for {program}"))?;
        written?;
        check_output(program, output)
    } else {
        run(&mut command)
    }
}

fn run(command: &mut Command) -> Result<()> {
    let program = command.get_program().to_string_lossy().into_owned();
    let output = command
        .output()
        .with_context(|| format!("execute {program}"))?;
    check_output(&program, output)
}

fn check_output(program: &str, output: std::process::Output) -> Result<()> {
    ensure!(
        output.status.success(),
        "{program} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{Ed25519KeyPair, KeyPair};
    use serde_json::json;

    #[test]
    fn confidential_storage_requires_a_policy_in_initdata() {
        assert!(check_rootfs_policy(&[], None, false).is_ok());
        let storage = Storage {
            driver_options: vec![CONFIDENTIAL_UPPER_MOUNT.into()],
            ..Default::default()
        };
        assert!(check_rootfs_policy(&[storage], None, false).is_err());
    }

    #[test]
    fn publisher_policy_supports_an_explicit_mix_of_signed_and_unsigned_images() {
        let signed = format!("sha256:{}", "a".repeat(64));
        let unsigned = format!("sha256:{}", "b".repeat(64));
        let reference = format!("registry.example/image@{signed}");
        let mut policy: Policy = serde_json::from_value(json!({
            "manifests": [signed, unsigned],
            "public_key": "fixture",
        }))
        .unwrap();
        assert!(policy.validate_publisher_policy().is_ok());
        assert_eq!(policy.publisher_source(&unsigned).unwrap(), None);
        policy.publisher_images = Some([(signed.clone(), reference.clone())].into());
        assert!(policy.validate_publisher_policy().is_err());
        policy.unsigned_manifests = vec![unsigned.clone()];
        assert!(policy.validate_publisher_policy().is_ok());
        assert_eq!(
            policy.publisher_source(&signed).unwrap(),
            Some(reference.as_str())
        );
        assert_eq!(policy.publisher_source(&unsigned).unwrap(), None);
        policy.unsigned_manifests.push(signed);
        assert!(policy.validate_publisher_policy().is_err());
    }

    #[test]
    fn publisher_metadata_must_bind_every_prepared_identity() {
        let digest = |letter: &str| format!("sha256:{}", letter.repeat(64));
        let layer: Layer = serde_json::from_value(json!({
            "version": 1, "manifest": digest("b"), "config": digest("c"),
            "layer": digest("d"), "diff_id": digest("e"), "chain_id": digest("e"),
            "blob": digest("f"), "size": 16384, "index": 0, "count": 1,
            "key_ref": format!("fixture:{}", digest("e")),
            "verity": {"data_blocks": 3, "root": "0".repeat(64), "salt": "1".repeat(64)},
            "erofs_verity": {"data_blocks": 1, "root": "2".repeat(64), "salt": "0".repeat(64)},
        }))
        .unwrap();
        let metadata = protocols::confidential_data_hub::ImageVerifyResponse {
            source_digest: digest("a"),
            manifest_digest: digest("b"),
            config_digest: digest("c"),
            layer_digests: vec![digest("d")],
            diff_ids: vec![digest("e")],
            ..Default::default()
        };
        let reference = format!("registry.example/image@{}", digest("a"));
        assert!(
            verify_publisher_metadata(&reference, std::slice::from_ref(&layer), &metadata).is_ok()
        );
        for field in ["source", "manifest", "config", "layer", "diff_id", "count"] {
            let mut changed = metadata.clone();
            match field {
                "source" => changed.source_digest = digest("f"),
                "manifest" => changed.manifest_digest = digest("f"),
                "config" => changed.config_digest = digest("f"),
                "layer" => changed.layer_digests[0] = digest("f"),
                "diff_id" => changed.diff_ids[0] = digest("f"),
                _ => changed.layer_digests.clear(),
            }
            assert!(
                verify_publisher_metadata(&reference, std::slice::from_ref(&layer), &changed)
                    .is_err(),
                "{}",
                field
            );
        }
        assert!(
            verify_publisher_metadata("registry.example/image:latest", &[layer], &metadata)
                .is_err()
        );
    }

    #[test]
    fn signed_layers_require_authorized_manifest_and_overlay_order() {
        let signing = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap();
        let manifest = format!("sha256:{}", "a".repeat(64));
        let diff = format!("sha256:{}", "b".repeat(64));
        let chain = format!(
            "sha256:{}",
            encode_hex(&Sha256::digest(format!("{diff} {diff}").as_bytes()))
        );
        let policy = Policy {
            manifests: vec![manifest.clone()],
            public_key: STANDARD.encode(signing.public_key()),
            key_repository: None,
            allow_builtin_pause: false,
            publisher_images: None,
            unsigned_manifests: Vec::new(),
        };
        let upper = Storage {
            driver_options: vec![CONFIDENTIAL_UPPER_MOUNT.into()],
            ..Default::default()
        };
        let lower = |index: usize, chain_id: &str, key_ref: &str| {
            let payload = serde_json::to_vec(&json!({
                "version": 1, "manifest": manifest, "config": manifest, "layer": manifest,
                "blob": manifest, "chain_id": chain_id, "size": 16384,
                "key_ref": key_ref, "diff_id": diff,
                "index": index, "count": 2,
                "verity": {"data_blocks": 3, "root": "0".repeat(64), "salt": "1".repeat(64)},
                "erofs_verity": {"data_blocks": 1, "root": "2".repeat(64), "salt": "0".repeat(64)},
            }))
            .unwrap();
            let signature = signing.sign(&[SIGNATURE_DOMAIN, &payload].concat());
            let envelope = json!({
                "payload": STANDARD.encode(payload),
                "signature": STANDARD.encode(signature),
            });
            Storage {
                driver_options: vec![format!("{CONFIDENTIAL_LAYER_DESCRIPTOR}{envelope}")],
                ..Default::default()
            }
        };
        let fixture_key = format!("fixture:{diff}");
        let base = lower(0, &diff, &fixture_key);
        let mut top = lower(1, &chain, &fixture_key);
        let trustee_policy = Policy {
            manifests: vec![manifest.clone()],
            public_key: policy.public_key.clone(),
            allow_builtin_pause: false,
            publisher_images: None,
            unsigned_manifests: Vec::new(),
            key_repository: Some("tenant-v1".into()),
        };
        let trustee_key = format!(
            "kbs:///tenant-v1/confidential-layer/{}",
            sha256_hex(&diff).unwrap()
        );
        let trustee_base = lower(0, &diff, &trustee_key);
        let trustee_top = lower(1, &chain, &trustee_key);
        assert!(verify_layers(&trustee_policy, &upper, &[&trustee_top, &trustee_base]).is_ok());
        assert!(verify_layers(&trustee_policy, &upper, &[&top, &base]).is_err());
        assert!(verify_layers(&policy, &upper, &[&trustee_top, &trustee_base]).is_err());
        let wrong_key = trustee_key.replace("tenant-v1", "other-v1");
        let wrong_top = lower(1, &chain, &wrong_key);
        assert!(verify_layers(&trustee_policy, &upper, &[&wrong_top, &trustee_base]).is_err());
        assert!(verify_layers(&policy, &upper, &[&top, &base]).is_ok());
        assert!(verify_layers(&policy, &upper, &[&base, &top]).is_err());
        let mismatched = Policy {
            manifests: vec![diff],
            public_key: policy.public_key.clone(),
            key_repository: None,
            allow_builtin_pause: false,
            publisher_images: None,
            unsigned_manifests: Vec::new(),
        };
        assert!(verify_layers(&mismatched, &upper, &[&top, &base]).is_err());
        top.driver_options[0].replace_range(CONFIDENTIAL_LAYER_DESCRIPTOR.len().., "{}");
        assert!(verify_layers(&policy, &upper, &[&top, &base]).is_err());
    }
    #[test]
    fn builtin_pause_requires_sandbox_and_exclusive_rootfs() {
        let root = Path::new("/run/kata-containers/pause/rootfs");
        let pause = Storage {
            driver: KATA_VIRTUAL_VOLUME_IMAGE_GUEST_PULL.into(),
            mount_point: root.to_string_lossy().into_owned(),
            ..Default::default()
        };
        assert!(builtin_pause_rootfs(
            std::slice::from_ref(&pause),
            Some(root),
            true
        ));
        assert!(!builtin_pause_rootfs(
            std::slice::from_ref(&pause),
            Some(root),
            false
        ));
        assert!(!builtin_pause_rootfs(
            std::slice::from_ref(&pause),
            None,
            true
        ));
        assert!(!builtin_pause_rootfs(&[], Some(root), true));
        assert!(!builtin_pause_rootfs(
            &[pause.clone(), pause.clone()],
            Some(root),
            true
        ));
        let ordinary = Storage {
            driver: "blk".into(),
            ..pause
        };
        assert!(!builtin_pause_rootfs(&[ordinary], Some(root), true));
    }
}
