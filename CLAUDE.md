# kata-device-plugin

Rust. No Go. No exceptions.

## What this is

A Kubernetes device plugin DaemonSet that enumerates the node's VFIO-bound passthrough devices and declares them to the kubelet. Read-only toward the infrastructure: it only declares what exists, never binds or reconfigures anything (ADR 1000, boundary doc). It talks to the kubelet over unix sockets and serves the fabric view service, to which only the holder of the fabric can publish. It has no Kubernetes API access.

## Project layout

```text
src/
  main.rs      entry point: CLI, start the fabric view service, start one DeviceServer per present resource, wait for shutdown
  plugin.rs    DeviceServer (tonic gRPC impl) + socket/CDI-dir constants
  vfio.rs      IOMMUFD cdev enumeration + the RESOURCES table (PCI identity → resource name)
  partition.rs active Fabric Manager partitions as devices, from the fabric view
  view.rs      fabric view service and its token (the Fabric Manager client in the Service VM publishes to it)
  cdi.rs       host-side CDI spec writer (read by the Kata shim)
proto/
  deviceplugin.proto  kubelet device plugin v1beta1 API
crates/
  fabric-api/  the fabric view schema: proto, generated serde types, Publish client and server, token helpers
  fmclient/    the Fabric Manager SDK client: lists and activates partitions, publishes the view from the Service VM
build.rs       prost/tonic codegen from proto
deploy/
  helm/kata-device-plugin/   the only deployment model
```

## Principles

- **KISS**: fewer files, fewer abstractions. No trait objects, no dynamic dispatch, no registry pattern, no config file. Exactly one CLI flag, `--resource-naming=alias|sku`, because an argument templates directly in the DaemonSet spec. The node address is a runtime input too: the chart sets `KATA_DEVICE_PLUGIN_HOST_IP` from the downward API (`status.hostIP`), and the plugin has no other source for it. Everything else the plugin needs is a kernel, kubelet, or CDI contract expressed as a constant. The device set is dynamic: ListAndWatch polls, and servers for newly appearing resource names are spawned at runtime, so a device-set change needs no pod restart.
- **No privileged pods**: the DaemonSet mounts `/dev/vfio` read-only, `/var/lib/kubelet/device-plugins` for the kubelet socket, `/var/run/cdi` for the CDI specs, and `/var/run/kata-device-plugin` for the fabric view token and the last view. It exposes one hostPort, 9877, for the view service. Nothing else. Isolation is the VM boundary (ADR 10000).
- **No reconfiguration, no platform knowledge**: VFIO binding happens on the trusted side. The plugin has two inputs. The first is the IOMMUFD cdevs under `/dev/vfio/devices/`. The second is a read-only sysfs PCI scan that reads VPD for the fabric rows. The plugin binds nothing and writes nothing to sysfs. Each cdev is matched against the `RESOURCES` table in `src/vfio.rs`. The table has one row per PCI identity of a resource: (name, PCI vendor, optional PCI device, PCI class prefix, unit). The identity of a cdev is read from `/sys/class/vfio-dev/vfioN/device`. A bound cdev that matches a fabric row starts the pcilibs-rs topology scan. The fabric device holds the functions named by the scan. That includes a function that matches no row. A GPU resource is advertised when a matching device is bound, unless the fabric view or a completely bound fabric changes that (see "Resource name"). The fabric is advertised when every function named by the scan is bound. Every other unmatched device is ignored. A new GPU alias or a new PCI identity of the fabric is one table row and no other code change. A device type that is neither a GPU nor the fabric needs a new `Unit` variant. IOMMUFD only. There is no legacy VFIO group backend. All paths are kernel contracts, not configuration.
- **Supply, not demand**: the plugin declares what exists, and the scheduling layer decides how it is consumed. Whole node vs subset (`nvidia.com/gpu: 4` vs `nvidia.com/gpu: 2`), exclusive tenancy, tray semantics: all of that is expressed in pod specs, node labels, and taints, never encoded here. No aggregate resources (see ARCHITECTURE.md). The plugin defines neither the NVSwitch fabric nor an NVLink partition: the hardware defines the fabric and the fabric owner defines a partition. Each can be consumed only whole (ARCHITECTURE.md, "Fabric partitions"). The plugin has no consumption modes of its own. The fabric view schema carries one unit, `partition` or `gpu`, which the fabric owner chooses. GPUs in one active partition reach each other over NVLink, so a tenant VM must receive one active partition whole. That is isolation, not a consumption preference. The unit `gpu` is for an owner who holds the whole node. Allocate names no pod, so admission restricts who may request the fabric: the chart ships a `ValidatingAdmissionPolicy` over `fabricOwnerNamespaces`.

## Resource name

The plugin advertises `nvidia.com/gpu` — the same name the standard NVIDIA device plugin would use.  This is intentional: trusted and untrusted workloads never share a cluster, so on a Kata/untrusted cluster nothing else exposes `nvidia.com/gpu`.  A clash means two device plugins are running on the same node, which is a misconfiguration that should be detected loudly.  The names live in the `RESOURCES` table in `src/vfio.rs`, not configuration.

`nvidia.com/nvswitch-fabric` is the whole NVSwitch fabric of the node as one device. It has one CDI node per switch function. The Service VM that runs Fabric Manager requests `nvidia.com/nvswitch-fabric: 1` on every platform. Fabric rows keep this alias in SKU mode. The SKU of one function would be a wrong name for a fabric. The Service VM section of ARCHITECTURE.md describes the fabric on each platform and gives the reason for one device.

In shared NVSwitch mode the Fabric Manager client in the Service VM publishes the partition view to the plugin (`src/view.rs`). Each active partition of more than one GPU is one device with the ID `p<id>`, where `<id>` is the partition ID, and its resource name carries the size, for example `nvidia.com/nvlink-4gpu`. A partition of one GPU is a plain `nvidia.com/gpu` with the PCI slot as its ID. A partition is Healthy when Fabric Manager supports it, no other active partition has one of its GPUs, and every member is bound and labeled on this host. Every other active partition is advertised Unhealthy under the same name, and the kubelet counts it in capacity but not in allocatable. A partition with no member bound on this host is not advertised. Physical IDs are resolved through the firmware slot label of the PCI function. A node with a completely bound fabric and no view advertises no GPU. A fabric with an unbound function is not advertised, and without a view its node advertises one device per GPU. A view with unit `gpu` advertises one device per GPU. See ARCHITECTURE.md, "Fabric partitions".

With `--resource-naming=sku` the advertised names carry the hardware identity instead, the way the kubevirt GPU device plugin names passthrough devices: the PCI device id is resolved against the `pci-ids` database and sanitized, e.g. `nvidia.com/GH100_H100_SXM5_80GB` for 10de:2330.  Unknown ids fall back to the matching table row's name.  Curated alias rows (exact device id, placed above their class fallback) work in both modes.

## Label scheme

The plugin reads no labels at runtime. The only label in play is `katacontainers.io/kata-runtime` (written by kata-deploy), used as the DaemonSet `nodeSelector` so the plugin lands on every Kata node. GPU labels (GFD's `nvidia.com/gpu.present`) are deliberately not used: on a passthrough node the device is VFIO-bound, the host driver never loads, and GFD never sees a GPU. Nodes without VFIO devices harmlessly advertise zero capacity. Multi-node NVLink / IMEX orchestration is out of scope for this component — see ARCHITECTURE.md.

## Building

Requires `protoc` (`apt install protobuf-compiler`).

```sh
cargo build --release
cargo clippy --workspace -- -D warnings
cargo fmt --all --check
make image   # docker build
```

## See also

- [ARCHITECTURE.md](ARCHITECTURE.md) — supported use-cases, rationale, cluster shape
- [AGENTS.md](AGENTS.md) — AI agent guidance for this repo
- Design docs: "Runtime Deployment Models…" and "Multi-Node NVLink for Kata"
