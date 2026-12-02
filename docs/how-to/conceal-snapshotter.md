# Conceal snapshotter with kata-deploy Jobs

The experimental integration uses stock containerd 2.3 or later on a kubeadm
node. Enable `snapshotter.setup: [conceal]` and supply `snapshotter.conceal` in
Job deployment mode. DaemonSet installer mode is rejected. The ordinary
Concealer application can run in a DaemonSet; its lifecycle is independent of
the installer Job.

Each installation stages the Conceal binary from a digest-pinned node image
into its own installation directory. The node image must support
`-cri-image-router-config` and `-node-readiness-config`. Credentials are existing
host files; do not put private keys in chart values. Host `/usr/bin/kubectl`
and `/etc/kubernetes/kubelet.conf` are required for own-node gate updates.

```yaml
deploymentMode: job
env:
  multiInstallSuffix: team-a
snapshotter:
  setup: [conceal]
  conceal:
    image: quay.io/example/conceal@sha256:<node-image-digest>
    dataDir: /var/lib/conceal-team-a
    credentialsDir: /etc/conceal-team-a
    kubeletConfigDir: /var/lib/kubelet
    workerURL: https://127.0.0.1:35802/prepare
    containerdSocket: /run/containerd/containerd.sock
    nativeSnapshotter: overlayfs
```

Map the dependent shim or custom runtime's `containerd.snapshotter` to
`conceal`. kata-deploy resolves it to `conceal-team-a` in both the runtime and
CRI image plugin configuration. Its RuntimeClass requires
`katacontainers.io/conceal-team-a-ready=true`. User node selectors cannot
replace this required value. Suffixes are DNS labels of at most 32 characters.
Each installation must have its own data directory and credential configuration.

Set `concealer.enabled: true` to install the preparation worker and its
device plugin as part of the same Helm release. Provide the worker chart's
image, boot hashes, TEE profile and owner authorization under `concealer`.
Use the native runtime handler for the worker so it can start before
Conceal's workload RuntimeClass is ready. Set its host port to match
`snapshotter.conceal.workerURL`.

## Shared image endpoint and ownership

Kubelet has one image-service endpoint. A shared router reads containerd's
runtime-handler mappings and dispatches image pulls to the matching
installation. Native and bootstrap pulls continue to containerd. A missing
Conceal backend fails closed. Requests for the same image reference are
serialized across backends because containerd image metadata is shared.

The registry, ownership state and router binary live under
`/var/lib/kata-conceal-deploy`. Each install owns its proxy registration, two
host services, readiness service, cache and sockets. Removing installation A
keeps B's registration and the router. The final removal restores the original
kubelet image endpoint and the feature gate field owned by this integration.
Persistent image data and credentials are retained.

The first installation pins the shared protocol-v1 router binary until the last
owner is removed. Replacing per-install images does not silently replace this
node-wide binary. Coordinated router upgrades need a separate migration.
Installations must agree on native containerd and kubelet configuration.

Keep the `snapshotter.conceal` settings block while removing Conceal from
`snapshotter.setup` and its runtime mappings. That lets the next Job restore
owned settings and retire services. Deleting the settings before cleanup is
rejected rather than leaving kubelet pointed at a removed endpoint.

## Scheduling gate

Before changing artifacts or runtime configuration, installation stops its
monitor and removes its ready label through a bounded host operation. The
per-node Job retains its tokenless design. The monitor starts after the CRI
stage completes and opens the label only when the node is Ready, the snapshotter
serves RPCs, the image sockets are reachable, containerd has the scoped runtime
mapping, and the worker answers a TLS-verified `/readyz` request after fresh
Trustee authorization. A liveness-only `/healthz` response is insufficient.

Failure and shutdown remove the label. RuntimeClass scheduling gates do not
terminate running workloads. Detection is polled; this is not instantaneous
revocation. API outages can delay label removal, so existing Kubernetes
node-health handling still matters. Trustee remains responsible for
cryptographic authorization. A label, role name or supplied InitData copy does
not establish a VM's identity.

Local validation covers router isolation and concurrency, readiness patching,
worker authorization, ownership conflicts, kubelet restoration and chart
rendering. Native amd64 image builds and TDX cold/warm paths remain separate
hardware validation steps.
