# Architecture

## What this plugin does and does not do

This is a **read-only** Kubernetes device plugin. It enumerates VFIO-bound passthrough devices on a node, classifies them by sysfs PCI identity, and advertises them to the Kubernetes scheduler as `nvidia.com/gpu`, `nvidia.com/nvswitch-fabric` and `nvidia.com/nvlink-{k}gpu`. The plugin never binds, configures, or reconfigures any device. The [Service VM](#service-vm) section describes the fabric on each platform and its advertisement rule. The [Fabric partitions](#fabric-partitions) section describes `nvidia.com/nvlink-{k}gpu`. VFIO binding and all other infrastructure operations happen on the trusted side, outside the workload cluster.

A clash with another plugin advertising `nvidia.com/gpu` is intentional and detects misconfiguration: trusted and untrusted workloads do not share a cluster, so on a Kata/untrusted cluster nothing else exposes this resource.

The plugin talks to the kubelet over unix sockets. It serves one more endpoint, the fabric view service described below, to which only the holder of the fabric can publish. The plugin has no Kubernetes API access and no RBAC, and its behaviour is identical on every platform.

## Supported platforms

**HGX H100, HGX B200/B300, GB200 NVL72, GB300, Vera Rubin.**

GPUs and the NVSwitch fabric are passed through to Kata VMs via VFIO. The plugin enumerates IOMMUFD cdevs under `/dev/vfio/devices/`. It classifies each cdev by the PCI vendor and class under `/sys/class/vfio-dev/vfioN/device`. For GPUs it groups the cdevs of one PCI device into one advertised device. The NVSwitch fabric is one device per node. Vendor and class do not decide fabric membership. The [Service VM](#service-vm) section gives the membership rule. Under a published partition view the GPUs of one active partition are one device (see [Fabric partitions](#fabric-partitions)).

## Service VM

NVSwitch fabrics are never passed to tenant VMs. Each node has one Service VM that runs Fabric Manager in Shared NVSwitch mode. The Service VM is a Kata pod. It requests `nvidia.com/nvswitch-fabric: 1` on every platform. On HGX H100/H200 that one device holds the four NVSwitch chips. On HGX B200/B300 it holds the PFs of the management ConnectX. NVIDIA's integration guide passes those PFs to the Service VM together. They have the vendor and class of the node's data-path ConnectX NICs. The guide documents a VPD role marker that separates the two. pcilibs-rs reads the marker in its topology scan. The scan names the functions of the fabric. The plugin reads sysfs only. It binds nothing. The fabric is advertised only when every function named by the scan is bound. A Service VM therefore never starts with part of a fabric. Inside the VM, NVRC selects the H100-style or ConnectX-style fabric services from the same pcilibs-rs discovery. One Service VM image and one pod spec work on both platforms. GPU partition activation is then done through the Fabric Manager API as in the guide.

## Fabric partitions

In shared NVSwitch mode Fabric Manager in the Service VM activates GPU partitions. GPUs in one active partition reach each other over NVLink, so a tenant VM must receive the GPUs of exactly one active partition. This is an isolation requirement. The plugin has to advertise the partitions, but Fabric Manager runs in the Service VM and the plugin has no client for it.

Fabric Manager names a GPU by its physical ID, which is the module slot on the baseboard, and the host names it by its PCI address. The firmware slot label of the PCI function connects the two (`/sys/bus/pci/devices/<bdf>/label`, "GPU0, SMX7" on DGX systems). A GPU without a parsable label resolves to no partition, so a board with unknown labels advertises no partition. The resolution is in pcilibs-rs (`fabric`).

**The view.** The Fabric Manager client in the Service VM publishes the partition lists to the view service of the plugin in one gRPC call. The plugin stores the view on disk next to its token and reads it back after a restart. The next call replaces the view. Only the fabric holder may publish. The fabric's Allocate sets an endpoint and a new token in the environment of the container that receives the fabric, and the listener accepts only that token. The Allocate also deletes the stored view, which listed the partitions of the previous holder. The view is input for scheduling, and Fabric Manager enforces the partitions. A stale view therefore cannot give a pod the GPUs of another partition. A pod scheduled from a stale view can receive GPUs whose fabric is not ready, and CUDA initialization fails in that pod. The client therefore publishes after it changes partitions and then exits, so no connection stays open. A new view can regroup a GPU that a pod holds, for example from a partition of one GPU into a partition of two. The device plugin API has no deallocation signal, so the plugin does not know that the GPU is held and advertises the new partition as Healthy. A pod scheduled on it cannot receive the held GPU and fails to start. The fabric owner therefore drains the pods that hold a GPU of the affected partitions before publishing a view that regroups them. The view carries a unit, `partition` or `gpu`, which the fabric owner chooses. The default is `partition`, one schedulable unit per active partition. The unit `gpu` is for an owner who holds the whole node. The schema is the `kata-fabric-api` crate in this repository.

**The unit.** An active partition of more than one GPU is one device of its own extended resource, whose name carries the size, for example `nvidia.com/nvlink-4gpu`. The device holds every function of every member GPU, and its ID is `p<id>` with the partition ID of Fabric Manager, for example `p4`. A count of `nvidia.com/gpu` was rejected for partitions because four GPUs connected by NVLink and four separate GPUs have the same count. With one resource per size the scheduler has the number of free partitions of that size. This is not an aggregate resource in the sense of the section below: the fabric owner defines the partition in the Service VM, and it can be consumed only whole.

A partition of one GPU is a plain `nvidia.com/gpu` with the PCI slot of the GPU as its ID. The unit `gpu` gives the GPU the same ID, so a change of the unit does not rename a GPU that a pod holds.

An active partition is advertised Healthy when Fabric Manager supports it, no other active partition names one of its GPUs, and every member is bound and labeled on this host. Every other active partition is advertised Unhealthy under the name of the size that Fabric Manager lists. The kubelet counts an Unhealthy device in capacity but not in allocatable, so the partition is visible on the node and no pod can be scheduled on it. The plugin logs the reason. An active partition with no member bound on this host is not advertised.

**What the node advertises.**

| fabric | view | unit | GPUs |
| --- | --- | --- | --- |
| not completely VFIO-bound, or none | none | | one device per GPU |
| completely VFIO-bound | none | | none until the Service VM publishes |
| any | present | `partition` | one device per active partition |
| any | present | `gpu` | one device per GPU |

A view is used whether the fabric is bound or not. It carries the unit, so the owner of the fabric chooses the unit in the pod spec of the Service VM. The owner is the infrastructure or a tenant with a dedicated node.

## Who may hold the fabric

The fabric holder decides which GPUs share NVLink and publishes the fabric view. A tenant that holds the fabric can put its own GPUs and the GPUs of other tenants into one partition, which is a data path between tenants. The plugin cannot reject a requester: the kubelet's Allocate names devices, not pods, and the plugin has no API access. A capacity of one does not protect the fabric either, because a pending request of a tenant can be allocated the fabric when the Service VM restarts.

Admission restricts the requesters: the chart ships a `ValidatingAdmissionPolicy` that denies `nvidia.com/nvswitch-fabric` in any pod outside the namespaces in `fabricOwnerNamespaces`. The policy needs Kubernetes 1.30 or later. Tenants have no verbs in the owner namespaces, so a tenant cannot `kubectl exec` into the Service VM. When a node is dedicated to one tenant who runs their own Service VM, the owner namespace is the namespace of that tenant.

## Out of scope: multi-node NVLink (IMEX)

On GB200 NVL72 / GB300 / Vera Rubin, GPUs across nodes share memory over the NVLink fabric through the IMEX service. None of that concerns this plugin:

- **NVLink partition identity** (cluster UUID / clique ID) is a scheduling and placement concern, handled outside device advertisement.
- **IMEX mesh setup** is in-guest work: the mesh agent fetches an overlay credential from Trustee, waits for the member roster, writes `nodes_config.cfg`, and hands off to `nvidia-imex`.
- **The IMEX mesh size** is a per-job value that travels via pod annotation → CRI `RunPodSandbox` → Kata runtime → `fw_cfg`. Mixing job-level scheduling metadata with device-level hardware declaration is a category error (ADR 5000).

The device plugin advertises the same devices the same way whether or not the node participates in a multi-node NVLink partition.

## Threat models

The plugin runs identically under both threat models described in the design documents.

**Trusted-host:** The host and operator are trusted. Kata provides workload isolation from the host.

**Untrusted-host (confidential computing):** The host is adversarial. The VM contents are opaque to the host. The device plugin still only reads and declares — it holds no keys and performs no attestation. Attestation and key release are the in-guest components' responsibility (attestation agent, CDH, mesh agent). The plugin's security posture is unchanged.

## Rationale

### Why `nvidia.com/gpu` and not a distinct resource name

Trusted and untrusted workloads do not share a cluster. On a Kata/untrusted cluster the standard NVIDIA device plugin and GPU Operator do not run, so `nvidia.com/gpu` is uncontested. Using the same name means workload pod specs need no modification when moving between a trusted cluster (standard plugin) and an untrusted cluster (this plugin). A resource name clash is a detectable misconfiguration, not a silent conflict.

### Why a device plugin and not DRA

DRA earns its place when there are real topology constraints — heterogeneous fleets, cross-device matching, per-claim bind/unbind lifecycle. None of those are load-bearing here. Nodes are single-tenant with GPUs in a fixed passthrough state. Vera Rubin removes intra-node board alignment, so VM width is a plain count. A device plugin is the right tool (ADR 1000).

### Why there is no tray-level or aggregate resource

Deciding what an aggregate *is* (a tray, a half-node, the whole node) is consumption policy, and that decision belongs to the layer above. The scheduler is free to consume the declared devices as a whole (`nvidia.com/gpu: 4` on a GB200 compute tray is the whole tray) or as a subset (`nvidia.com/gpu: 2`); the plugin does not pre-empt that choice by bundling devices into units. Whole-node intent is a count plus node labels and taints, expressed in pod specs and placement policy. Shared NVSwitch mode has one exception: GPUs in one active partition reach each other over NVLink, so a tenant VM must receive such a partition whole. The fabric owner, not the plugin, chooses that unit and publishes it in the fabric view (see "Fabric partitions").

The mechanics are secondary: two extended resources over the same hardware also cannot be reconciled (independent scheduler ledgers, no deallocation signal in the device plugin API). Even if they could be, the aggregation decision still would not belong here. If both granularities on one node ever become a hard requirement, that is DRA's partitionable-device model: revisit ADR 1000.

The unit of advertisement is the smallest thing a consumer can take. For GPUs that is the PCI device. A multi-function device is one advertised device. Its CDI entry has every bound function that matches the device's `RESOURCES` row. No consumer can use a function without its siblings. The NVSwitch fabric is one device per node. It holds the four switch chips on H100/H200 or the PFs of the management ConnectX on B200/B300. It has exactly one consumer, the Service VM. It has exactly one valid shape, the whole fabric. A subset of a fabric is never a consumption choice for the layer above. GPUs have many valid consumption shapes. Devices with more than one valid consumption shape are not grouped.

### Why the plugin does not bind VFIO devices

Binding a device is a reconfiguration of the infrastructure. The workload cluster is read-only toward the infrastructure; reconfiguration authority lives in the admin cluster. Placing a component that can bind devices inside the workload cluster would put infrastructure control next to the untrusted workloads it is meant to contain (boundary document, ADR 1000). The device plugin only declares what already exists.

### Why no privileged pods

The isolation primitive for untrusted workloads is the VM or CVM boundary, not pod privilege. A privileged DaemonSet in the workload cluster is a standing high-privilege target next to untrusted workloads. Deleting the capability is stronger than fencing it. The DaemonSet mounts four named host paths: `/dev/vfio` read-only, the kubelet device-plugin socket directory, `/var/run/cdi` for the CDI specs, and `/var/run/kata-device-plugin` for the fabric view token and the last view. It exposes one hostPort, 9877, for the fabric view service. The port is open on every node address, but its only call needs the token the plugin issued. Fabric Manager enforces the partitions, so a wrong view does not give a tenant the GPUs of another partition (see "Fabric partitions"). None of this is broad privilege (ADR 10000).

## Cluster shape

This plugin runs in the **workload cluster**, which is read-only toward the infrastructure. It never runs in the admin cluster. The admin cluster holds the components that bind VFIO devices. NVLink fabric configuration runs in the Service VM. The Service VM is a Kata pod in the workload cluster. It holds the node's `nvidia.com/nvswitch-fabric` device.

```text
Admin cluster                        Workload cluster
─────────────────────────────        ──────────────────────────────────
GPU Operator (driver, MIG, fabric)   kata-device-plugin (declares only)
VFIO binder                          Kata VMs
                                     Workload pods requesting nvidia.com/gpu
                                     Service VM pod requesting nvidia.com/nvswitch-fabric
```
