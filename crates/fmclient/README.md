# fmclient

A command-line client for the NVIDIA Fabric Manager SDK. It manages GPU fabric
partitions, queries NVLink status, and publishes the partition view to
kata-device-plugin. It connects to Fabric Manager over TCP or a Unix domain
socket.

## Building

From the repository root:

```sh
cargo build --release -p fmclient
```

The build needs no Fabric Manager SDK, because `libnvfm.so.1` is loaded when
the program starts. The `nvidia-fabricmanager-dev-<VERSION>` package
installs it, and any directory in the search path of the loader works. A
missing library is one error at startup. The tests call stand-ins for the
SDK entry points, except one test that loads the real library and is skipped
where it is not installed.

### With Docker

```sh
docker build -f crates/fmclient/Dockerfile -t fmclient .
```

The image builds for amd64 and arm64 with BuildKit, which sets the
architecture the SDK package is fetched for. The FM version defaults to 590
and must equal the version of Fabric Manager in the guest image, otherwise
every connect fails with a version mismatch. Override with:

```sh
docker build -f crates/fmclient/Dockerfile --build-arg FM_VERSION=570 -t fmclient .
```

The image is not published. CI builds it on both architectures to check the
Dockerfile. Push it to a registry the cluster pulls from.

## Usage

The output of `fmclient -h`, with the usage line wrapped:

```text
Usage: fmclient [OPTIONS] <-l|-a <ID>|-d <ID>|--get-nvlink-failed-devices|
       --list-unsupported-partitions|--activate-with-vfs <ID=BDFs>|
       --set-activated-list <IDS>|--activate-layout <WIDTHS>|--publish>

Options:
  -l                                 List supported fabric partitions
  -a <ID>                            Activate a fabric partition
  -d <ID>                            Deactivate a fabric partition
  -i, --hostname <HOST>              Hostname or IP address of Fabric Manager [default: 127.0.0.1]
  -s, --unix-domain-socket <PATH>    Unix domain socket path of Fabric Manager
  -g, --get-nvlink-failed-devices    Query all NVLink failed devices
  -u, --list-unsupported-partitions  List unsupported fabric partitions
      --activate-with-vfs <ID=BDFs>  Activate a partition with its SR-IOV VFs, as ID=DDDD:BB:DD.F,...
  -p, --set-activated-list <IDS>     Set activated partition list (comma-separated)
      --activate-layout <WIDTHS>     Activate an eight-GPU partition layout
      --publish                      Publish the partition view to kata-device-plugin
      --unit <UNIT>                  The unit the plugin advertises: partition or gpu [default: partition]
  -o, --output <FMT>                 Output format [default: table] [possible values: table, json]
  -t, --timeout <SECS>               Timeout in seconds to wait for Fabric Manager to become available [default: 30]
  -h, --help                         Print help (see more with '--help')
  -V, --version                      Print version
```

A command takes one of `-l`, `-a`, `-d`, `-g`, `-u`, `-p` and
`--activate-with-vfs`, and `--publish` is valid alone and with one of them.
A second operation, a command with neither, and a malformed `<IDS>` or
`<ID=BDFs>` value are parse errors, reported before Fabric Manager is
contacted. A parse error exits 2.

### Examples

```sh
# List partitions as a table
fmclient -l
# Partitions (15 supported, max 15):
#   ID  Active  GPUs  NVLinks  Rate (MB/s)  GPU IDs
#    0      no     8   18/18         26562  1,2,3,4,5,6,7,8
#    1      no     4   18/18         26562  1,2,3,4
#    2      no     4   18/18         26562  5,6,7,8
#    3      no     2   18/18         26562  1,3
#    4      no     2   18/18         26562  2,4
#    5      no     2   18/18         26562  5,7
#    6      no     2   18/18         26562  6,8
#    7      no     1    0/0          26562  1
#    8      no     1    0/0          26562  2
#  ...

# List partitions as JSON.  The schema is kata.fabric.v1 from kata-fabric-api,
# the same types the Publish call sends.  The field names are those of fmpm:
# partitionInfo[].partitionId, isActive, gpuInfo[].physicalId.
# stdout carries only JSON, because the log lines of libnvfm go to stderr.
fmclient -l -o json

# Activate partition 3
fmclient -a 3

# Connect via Unix socket
fmclient -s /var/run/nvidia-fabricmanager/fm.sock -l

# Wait up to 60s for FM to become available
fmclient -t 60 -l

# Fail immediately if FM is not available
fmclient -t 0 -l
```

## Activate a partition layout

In a Service VM on an eight-GPU system, use `--activate-layout` to select
partition widths. Supported requests are `8`, `4,4`, `4,2,2`, `2,2,2,2`,
and `1,1,1,1,1,1,1,1`. With eight single-GPU partitions published,
each workload pod requests `nvidia.com/gpu: 1`.
For example, activate one four-GPU partition and two two-GPU partitions:

```sh
fmclient --activate-layout 4,2,2 --publish
```

The client discovers a complete set of supported, non-overlapping partitions
before activating any of them. It reuses compatible active partitions and
refuses conflicting active partitions. If activation fails, the client
attempts to deactivate the partitions it activated in that run and reports
any rollback failures. The required `--publish` sends the view after the
entire layout is active. If publishing fails, the layout stays active so
publishing can be retried.

## Publishing the view to kata-device-plugin

In shared NVSwitch mode the plugin on the host advertises each active
partition as a schedulable unit. This client sends the partitions to the
plugin in one gRPC call. The plugin keeps that view until the next call and
deletes it when it allocates the fabric again. Every command that changes
partitions (`-a`, `-d`, `--activate-with-vfs`, `--set-activated-list`,
`--activate-layout`) publishes the result when `KATA_FABRIC_VIEW_ENDPOINT`
is set. `--publish` alone resends the current view. Added to a command that
changes partitions, it makes a missing endpoint an error.

The endpoint and the token are checked before Fabric Manager is contacted,
so no partition changes when the check fails. Three cases are errors: a
missing endpoint with `--publish`, a publishing command with an endpoint but
without `KATA_FABRIC_VIEW_TOKEN`, and a malformed endpoint or token. The
endpoint is `http://<host>:<port>`: another scheme, a missing port or a path
is malformed.

```sh
# In the Service VM container.  The plugin set the endpoint and the token
# in the environment of this container when it allocated the fabric.
fmclient -a 2
fmclient --publish

# The plugin sets no endpoint when its KATA_DEVICE_PLUGIN_HOST_IP is unset
# or not an address.  In that case set the endpoint in the environment of
# the command.
kubectl exec <service-vm-pod> -- env KATA_FABRIC_VIEW_ENDPOINT=http://10.0.0.7:9877 fmclient --publish

# With unit gpu the plugin advertises one device per GPU of the active
# partitions.
fmclient --publish --unit gpu
```

Log lines go to stderr. A publish that fails after a partition change exits
non-zero: Fabric Manager holds the change, but the plugin still advertises
the previous view. Run `--publish` again.

## Running as the Service VM

The Service VM is a pod under the Kata runtime class whose guest image holds
Fabric Manager, `kata-qemu-nvidia-gpu`. Its container runs this image,
requests `nvidia.com/nvswitch-fabric: 1`, and its command only keeps the
container running, for example `sleep infinity`. The pod runs in a namespace
the chart admits as fabric owner, `kata-system` by default (the chart value
`fabricOwnerNamespaces`), and a node selector on
`kata.feature.node.kubernetes.io/managed-fabric: "true"` places it on the
nodes whose fabric is bound for a Service VM. The plugin sets the endpoint
and the token in the container when it allocates the fabric. Activate a
partition with `kubectl exec ... -- fmclient -a <id>`, which also publishes
the view. The plugin then advertises each active partition at its next poll,
or one device per GPU of the active partitions after
`fmclient --publish --unit=gpu`.

## Running in Kata Containers

With Kata Containers the container runs inside a VM (the guest). Fabric
Manager runs in the guest and not in the container, but the container shares
the network namespace of the guest. The default
`FM_CMD_BIND_INTERFACE=127.0.0.1` is therefore reachable from the container:

```sh
sudo nerdctl run --runtime io.containerd.kata.v2 \
  --device /dev/vfio/devices/vfio8 \
  --device /dev/vfio/devices/vfio9 \
  --device /dev/vfio/devices/vfio10 \
  --device /dev/vfio/devices/vfio11 \
  -it fmclient

# Inside the container:
fmclient -l
```

TCP port forwarding from the host does not work. `FM_CMD_BIND_INTERFACE`
takes one IPv4 address and does not accept `0.0.0.0`. With its default,
`127.0.0.1`, Fabric Manager listens only on the loopback interface of the
guest, so the host has no connection to it. Run fmclient with `kubectl exec`
in the Service VM.

## Fabric Manager Configuration Reference

| FM config key             | Required for                                     |
| ------------------------- | ------------------------------------------------ |
| `FM_CMD_BIND_INTERFACE`   | TCP connections (`--hostname`)                   |
| `FM_CMD_UNIX_SOCKET_PATH` | Unix socket connections (`--unix-domain-socket`) |
| `FABRIC_MODE=2`           | `--activate-with-vfs` (vGPU multitenancy mode)   |
| `FABRIC_MODE_RESTART`     | `--set-activated-list` (resiliency mode)         |
