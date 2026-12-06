# kata-device-plugin

A read-only Kubernetes device plugin for GPU passthrough into Kata VMs.
It has two inputs. The first is the IOMMUFD cdevs under
`/dev/vfio/devices/`. The second is a read-only sysfs PCI scan that reads
VPD for the fabric rows. A cdev that the trusted side has VFIO-bound is
classified by sysfs PCI identity and advertised to the kubelet. The plugin
never binds, configures, or reconfigures a device.

## How it works

Every PCI device this plugin can advertise matches one row in a compile-time
table ([`src/vfio.rs`](src/vfio.rs)): a Kubernetes extended-resource name plus
the PCI vendor and class prefix that identify it in `/sys/class/vfio-dev`.
The NVLink partition resources are not rows: they are derived from the GPU
rows at runtime.

| Resource | PCI identity |
| --- | --- |
| `nvidia.com/gpu` | `0x10de`, class `0x0300xx` (VGA controller) |
| `nvidia.com/gpu` | `0x10de`, class `0x0302xx` (3D controller) |
| `nvidia.com/nvswitch-fabric` | `0x10de`, class `0x0680xx` (bridge: other), the NVSwitch chips |
| `nvidia.com/nvswitch-fabric` | `0x15b3`, class `0x0207xx` (InfiniBand controller), NVSwitch management PFs only |
| `nvidia.com/nvlink-{k}gpu` | no row. One device per active Fabric Manager partition of k GPUs, k greater than 1, from the view that the Service VM publishes |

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

A GPU resource is advertised when a matching device is VFIO-bound. A
published fabric view can group GPUs into partition devices, and a node with
a completely bound fabric advertises no GPU before the Service VM publishes
a view. The fabric is advertised when every function named by the topology
scan is VFIO-bound. Both are declared by the node, not configured. A new GPU
alias or a new PCI identity of the fabric is one table row and no other code
change. A device type that is neither a GPU nor the fabric needs a new
`Unit` variant in `src/vfio.rs`.

The plugin declares supply only. How devices are consumed, as a whole tray
(`nvidia.com/gpu: 4` on a GB200 compute tray) or as a subset, is a scheduling
decision expressed in pod specs, node labels, and taints; the plugin never
aggregates or partitions what the node declares. It defines neither the
NVSwitch fabric nor an NVLink partition: the hardware defines the fabric and
the fabric owner defines a partition. Each can be consumed only whole
([ARCHITECTURE.md](ARCHITECTURE.md#fabric-partitions)).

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

A device's ID is its lowest PCI slot. An NVLink partition of more than one
GPU has the ID `p<id>` with the partition ID of Fabric Manager, for example
`nvidia.com/nvlink-4gpu=p4`. Binding, unbinding or rebinding devices does not
change an ID. Releases up to v0.2.0-rc.2 used indices as IDs, and the kubelet
keeps a running pod's allocation under them. Those IDs match no device after
the upgrade, so drain the pods that hold a GPU or the fabric first. A view
that regroups GPUs also needs a drain: the plugin has no release signal, so
drain the pods that hold a GPU of the affected partitions before the Service
VM publishes the new view.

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
make test    # unit + integration tests: no GPU or cluster required
make image   # container image (bakes the git commit into the startup log)
```

The test suite mocks VFIO with temp directories (fake cdevs + sysfs
identities) and runs a mock kubelet on unix sockets that probes the plugin
endpoint exactly like the real device manager — so registration ordering,
stream lifecycle, and CDI output are all covered without hardware. The
fabric view service has its own tests in `src/view.rs`. They publish over
TCP with the shipped client, with the current token and with a wrong one,
and they call the server directly without a token.

[`crates/fmclient`](crates/fmclient/README.md) is the Fabric Manager client
that publishes the view from the Service VM. `cargo build -p fmclient`
builds it, and `docker build -f crates/fmclient/Dockerfile .` builds its
image.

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
log filter, fabric owner namespaces); the security context and hostPath
mounts are contracts, not configuration, and are fixed in the template.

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

`fabricOwnerNamespaces` names the namespaces whose pods may request
`nvidia.com/nvswitch-fabric`. The chart's `ValidatingAdmissionPolicy` denies
the request in every other namespace. The policy needs Kubernetes 1.30 or
later, and on an older cluster the chart does not render with a non-empty
list. An empty list installs no policy. See
[ARCHITECTURE.md](ARCHITECTURE.md), "Who may hold the fabric".

The chart includes `index.json` so consumers can read the resource names,
supported naming modes, and default chart image from a pinned chart release.
`fabricView` holds the port, the state directory and the name of the node
address variable of the fabric view service.
`aliasResources` lists the fixed names. In `sku` mode, the names come from the
PCI ID database at runtime and can fall back to an alias when a device ID is
unknown. The index therefore does not enumerate SKU names. It does not
enumerate the `nvidia.com/nvlink-{k}gpu` names either, because the size k
comes from the Fabric Manager partition view at runtime. The generated
`values.schema.json` checks `resourceNaming` when Helm reads the chart.

Both files are generated from the Rust resource table, the constants of the
fabric view service and the chart metadata. After changing one of the
sources, run:

```sh
cargo run --locked --example generate-resource-contract
```

The Static checks workflow runs this command on every pull request and fails
if the committed files differ. The Release workflow checks them again before
publishing.

The DaemonSet mounts four host paths: the kubelet device-plugin socket
directory, `/dev/vfio` (read-only), `/var/run/cdi`, and
`/var/run/kata-device-plugin` for the fabric view token and the last view. It
exposes one hostPort, 9877, for the fabric view service, to which the Fabric
Manager client in the Service VM publishes. The port is open on every node
address, but a publish call needs the token (see ARCHITECTURE.md, "Fabric
partitions"). It runs as uid 0
(pinned with `runAsUser: 0`) with every capability dropped and a read-only
root filesystem. Root is required for two reasons. The kubelet owns its
socket directory. PCI VPD identifies the NVSwitch management PFs. It is a
root-only sysfs attribute.

## Releasing

Bump the version in `Cargo.toml` and in both `version` and `appVersion` of
the chart's `Chart.yaml`, merge that, and then dispatch the Release workflow
on `main`. It builds, signs, and attests the image and the chart, and only
then creates the tag and GitHub release, marking it as a pre-release (and
leaving `:latest` alone) whenever the version has a `-` suffix.

## See also

- [ARCHITECTURE.md](ARCHITECTURE.md) — scope, rationale, cluster shape
- [CLAUDE.md](CLAUDE.md) / [AGENTS.md](AGENTS.md) — contributor and agent guidance
