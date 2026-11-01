# kata-device-plugin

A read-only Kubernetes device plugin for GPU passthrough into Kata VMs.
It has two inputs. The first is the IOMMUFD cdevs under
`/dev/vfio/devices/`. The second is a read-only sysfs PCI scan that reads
VPD for the fabric rows. A cdev that the trusted side has VFIO-bound is
classified by sysfs PCI identity and advertised to the kubelet. The plugin
never binds, configures, or reconfigures a device.

## How it works

Every device this plugin can advertise is one row in a compile-time table
([`src/vfio.rs`](src/vfio.rs)): a Kubernetes extended-resource name plus the
PCI vendor and class prefix that identify it in `/sys/class/vfio-dev`.

| Resource | PCI identity |
| --- | --- |
| `nvidia.com/gpu` | `0x10de`, class `0x0302xx` (3D controller) |
| `nvidia.com/nvswitch-fabric` | `0x10de`, class `0x0680xx` (bridge: other), the NVSwitch chips |
| `nvidia.com/nvswitch-fabric` | `0x15b3`, class `0x0207xx` (InfiniBand controller), NVSwitch management PFs only |

On HGX H100/H200 the NVSwitches are PCI bridge functions. On HGX B200/B300
they are represented by the PFs of a management ConnectX ([HGX Shared
NVSwitch guide][hgx-guide], section 3.2.2). Those PFs have the vendor and
class of the node's data-path ConnectX NICs. A bound cdev that matches a
fabric row only starts the pcilibs-rs topology scan. The scan decides the
functions of the fabric. It identifies the management PFs by the VPD role
in the guide. The fabric is one device on every platform. It holds every
switch function with one CDI device node each. It is advertised only when
all of them are VFIO-bound. A Service VM that runs Fabric Manager requests
`nvidia.com/nvswitch-fabric: 1`. It cannot be given part of a fabric. The
reasons are in [ARCHITECTURE.md](ARCHITECTURE.md#service-vm).

The chart's generated [`index.json`](deploy/helm/kata-device-plugin/index.json)
lists those rows for tools that need the resource names and PCI matches. It
has one entry per PCI identity with its `unit`. `nvidia.com/nvswitch-fabric`
therefore appears twice.

[hgx-guide]: https://docs.nvidia.com/hgx-platforms/shared-nvswitch-gpu-passthrough-virtualization-integration-guide.pdf

A PCI-device resource is advertised when a matching device is VFIO-bound.
The fabric is advertised when every function named by the topology scan is
VFIO-bound. Both are declared by the node, not configured. Supporting a new
device type is one table row and no other code change.

The plugin declares supply only. How devices are consumed, as a whole tray
(`nvidia.com/gpu: 4` on a GB200 compute tray) or as a subset, is a scheduling
decision expressed in pod specs, node labels, and taints; the plugin never
aggregates or partitions what the node declares.

For each present resource the plugin:

1. writes a host CDI spec that maps each device ID to the IOMMUFD cdev
   paths of that device, with one node per bound function
   (`/var/run/cdi/kata.nvidia.com-gpu.yaml` for `nvidia.com/gpu`),
2. registers with the kubelet over its unix socket and serves the device
   plugin v1beta1 API,
3. answers `Allocate` with CDI device names such as
   `nvidia.com/gpu=0000:1a:00`, where the part after `=` is the device ID.
   The container runtime resolves the names against the host CDI registry,
   and the Kata shim attaches the cold-plugged VM devices to the right
   container.

A device's ID is its lowest PCI slot. Binding, unbinding or rebinding devices
does not change it. Releases up to v0.2.0-rc.2 used indices as IDs, and the
kubelet keeps a running pod's allocation under them. Those IDs match no
device after the upgrade, so drain the pods that hold a GPU or the fabric
first.

Only maintained Kubernetes releases are supported. On all of them the kubelet
forwards those CDI names to the container runtime: the `DevicePluginCDIDevices`
feature gate is GA and locked on since Kubernetes 1.31. On an unsupported
release without the gate, the Kata VM boots with the GPU cold-plugged but no
device is injected into the container.

No config file, no Kubernetes API access, and a single flag,
`--resource-naming=alias|sku`, which picks between the table names and
hardware-identity names like `nvidia.com/GH100_H100_SXM5_80GB`. Everything
else is a kernel, kubelet, or CDI contract expressed as a constant. The
device set is rescanned periodically, so newly bound devices show up
without restarting the pod.

## Building and testing

Requires `protoc` and the Rust toolchain pinned in
[`rust-toolchain.toml`](rust-toolchain.toml).

```sh
make build   # cargo build --release
make test    # unit + integration tests: no GPU or cluster required (Helm on PATH)
make image   # container image (bakes the git commit into the startup log)
```

The test suite mocks VFIO with temp directories (fake cdevs + sysfs
identities) and runs a mock kubelet on unix sockets that probes the plugin
endpoint exactly like the real device manager — so registration ordering,
stream lifecycle, and CDI output are all covered without hardware.

## Deploying

Releases publish a multi-arch image (amd64, arm64) and the Helm chart to
ghcr.io. Set `VERSION` to one of the
[releases](https://github.com/kata-containers/kata-device-plugin/releases)
and pin it with `--version`, which is also the only way to get a
pre-release such as `0.2.0-rc.0` since Helm skips those otherwise:

```sh
VERSION=0.2.0
helm install kata-device-plugin \
  oci://ghcr.io/kata-containers/kata-device-plugin-charts/kata-device-plugin \
  --version "${VERSION}" -n kube-system
```

From a checkout, `make deploy` installs the local chart instead.

The image and chart are signed keylessly with cosign by the release
workflow, and both carry GitHub build provenance, so either can be checked
before it gets anywhere near a node. The chart's provenance is recorded
against its tarball, which is why it's verified after a `helm pull`:

```sh
IDENTITY=https://github.com/kata-containers/kata-device-plugin/.github/workflows/release.yaml@refs/heads/main
ISSUER=https://token.actions.githubusercontent.com

cosign verify ghcr.io/kata-containers/kata-device-plugin:v${VERSION} \
  --certificate-identity "${IDENTITY}" --certificate-oidc-issuer "${ISSUER}"
gh attestation verify oci://ghcr.io/kata-containers/kata-device-plugin:v${VERSION} \
  --repo kata-containers/kata-device-plugin

cosign verify ghcr.io/kata-containers/kata-device-plugin-charts/kata-device-plugin:${VERSION} \
  --certificate-identity "${IDENTITY}" --certificate-oidc-issuer "${ISSUER}"
helm pull oci://ghcr.io/kata-containers/kata-device-plugin-charts/kata-device-plugin \
  --version "${VERSION}"
gh attestation verify "kata-device-plugin-${VERSION}.tgz" \
  --repo kata-containers/kata-device-plugin
```

The chart is the only deployment model.  It exposes only what varies per
cluster (image, nodeSelector, tolerations, resources, resource naming,
log filter, distribution, and host socket/CDI overrides). The security context and
container mount paths are fixed in the template.

The DaemonSet name includes both the release and component name, for example
`parent-kata-device-plugin` when installed by a high-level parent chart with
release name `parent`.
Its pods then appear as `parent-kata-device-plugin-<suffix>`, identifying the
component in namespace-wide pod listings. A standalone release named
`kata-device-plugin` retains that name without repeating it. Names are limited
to 63 characters; `fullnameOverride` can set an explicit DaemonSet name.

Earlier charts named the DaemonSet after the release alone. To preserve an
existing DaemonSet when upgrading, set `fullnameOverride` to that release name.
Otherwise Helm replaces it with the new name, briefly interrupting device
advertisement while the replacement pods start.

The chart includes `index.json` so consumers can read the resource names,
supported naming modes, and default chart image from a pinned chart release.
`aliasResources` lists the fixed names. In `sku` mode, the names come from the
PCI ID database at runtime and can fall back to an alias when a device ID is
unknown. The index therefore does not enumerate SKU names. The generated
`values.schema.json` checks `resourceNaming`, `k8sDistribution`, and host
directory overrides when Helm reads the chart.

Both files are generated from the Rust resource table and the chart metadata.
After changing either source, run:

```sh
cargo run --locked --example generate-resource-contract
```

The Static checks workflow runs this command on every pull request and fails
if the committed files differ. The Release workflow checks them again before
publishing.

The DaemonSet mounts three host paths: the kubelet device-plugin socket
directory, `/dev/vfio` (read-only), and `/var/run/cdi`. It runs as uid 0
(pinned with `runAsUser: 0`) with every capability dropped and a read-only
root filesystem. Root is required for two reasons. The kubelet owns its
socket directory. PCI VPD identifies the NVSwitch management PFs. It is a
root-only sysfs attribute.

### k0s, k3s, MicroK8s, and RKE2

The binary uses the same paths on every distribution. Helm maps the host's
device-plugin directory to `/var/lib/kubelet/device-plugins` inside the pod,
and the host's CDI registry to `/var/run/cdi`. Set `k8sDistribution` using the
same names as kata-deploy; it defaults to `k8s` for upstream Kubernetes.

| Distribution | Host device-plugin directory | `k8sDistribution` |
| --- | --- | --- |
| Kubernetes | `/var/lib/kubelet/device-plugins` | `k8s` (default) |
| k0s | `/var/lib/kubelet/device-plugins` | `k0s` |
| k3s | `/var/lib/kubelet/device-plugins` | `k3s` |
| RKE2 | `/var/lib/kubelet/device-plugins` | `rke2` |
| MicroK8s (classic snap) | `/var/snap/microk8s/common/var/lib/kubelet/device-plugins` | `microk8s` |

These are device-manager paths, not CSI or pod-resources paths. Upstream
[device-plugin sockets](https://kubernetes.io/docs/concepts/extend-kubernetes/compute-storage-net/device-plugins/)
are independent of kubelet's `--root-dir`; in particular, k0s's data directory
does not imply a `/var/lib/k0s/kubelet/device-plugins` socket. MicroK8s
[attempts to symlink `/var/lib/kubelet`](https://github.com/canonical/microk8s/blob/master/snap/hooks/install),
but selecting `microk8s` uses its real directory so it also works when that symlink
could not be created.

For MicroK8s, install the local chart with:

```sh
helm upgrade --install kata-device-plugin deploy/helm/kata-device-plugin \
  -n kube-system \
  --set k8sDistribution=microk8s
```

With `k8sDistribution=microk8s`, the plugin publishes CDI specs in
`/var/snap/microk8s/common/run/cdi`. Configure the runtime to search that
directory: the snap runtime's `/run` can differ from the host's `/run`.
In `/var/snap/microk8s/current/args/containerd-template.toml`, set
`enable_cdi = true` and include this directory in `cdi_spec_dirs` under
`[plugins."io.containerd.grpc.v1.cri"]` for containerd 1.x / config version 2,
or `[plugins."io.containerd.cri.v1.runtime"]` for containerd 2.x / config
version 3. Preserve any existing CDI search directories. Apply runtime
configuration through the distribution's normal restart procedure, and
ensure the Kata shim can resolve the same specs.

For a custom installation, set `hostPaths.devicePlugin` to the directory
that actually contains `kubelet.sock`, and `hostPaths.cdi` to a registry
visible to the runtime. Both default to empty strings, which select the
distribution's defaults. Explicit paths override the selected distribution
independently. Selecting a distribution changes the plugin's mounts; the
runtime's CDI search paths still need to include the selected CDI directory.
The socket mount uses `Directory` so a wrong path
fails at pod startup instead of creating an empty registry directory.

All four distributions need the same prerequisites:

- Linux with IOMMUFD VFIO cdev support, devices already bound by the trusted
  side, and their PCI identities visible under `/sys/class/vfio-dev`.
- Kata installed and selected by workload `runtimeClassName`, and nodes
  carrying `katacontainers.io/kata-runtime=true` (or an adjusted `nodeSelector`).
- Kubernetes with `DevicePluginCDIDevices` enabled (stable since 1.31), and
  containerd with CDI enabled and the spec directory in its search paths.

After installation, check the DaemonSet rollout, look for `registered with
kubelet` for both resources in the plugin logs, and inspect node capacity
for `nvidia.com/gpu` and `nvidia.com/nvswitch`. A node without matching VFIO
devices should register with zero capacity. A complete hardware check must
also launch a Kata workload requesting a device and verify it inside the VM;
successful registration alone does not validate passthrough.

## Releasing

Bump the version in `Cargo.toml` and in both `version` and `appVersion` of
the chart's `Chart.yaml`, merge that, and then dispatch the Release workflow
on `main`. It builds, signs, and attests the image and the chart, and only
then creates the tag and GitHub release, marking it as a pre-release (and
leaving `:latest` alone) whenever the version has a `-` suffix.

## See also

- [ARCHITECTURE.md](ARCHITECTURE.md) — scope, rationale, cluster shape
- [CLAUDE.md](CLAUDE.md) / [AGENTS.md](AGENTS.md) — contributor and agent guidance
