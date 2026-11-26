//! Integration tests for the fabric.  The NVSwitch fabric is one device, and
//! its Allocate passes the endpoint and the token to the Service VM.  The
//! published view selects the unit of the GPUs.

mod common;

use std::time::Duration;

use container_device_interface::specs::config::Spec;
use kata_device_plugin::dp::v1beta1::{
    AllocateRequest, ContainerAllocateRequest, ContainerAllocateResponse, ListAndWatchResponse,
};
use kata_device_plugin::vfio::Naming;
use kata_fabric_api::{ViewUnit, ENDPOINT_ENV, TOKEN_ENV};
use pcilibs_rs::testfs::add_connectx_cdev;
use tempfile::TempDir;
use tonic::{Code, Request, Status, Streaming};

use common::*;

const GPU: &str = "nvidia.com/gpu";
const FABRIC: &str = "nvidia.com/nvswitch-fabric";
const FABRIC_SOCK: &str = "kata-nvswitch-fabric.sock";
const PAIR: &str = "nvidia.com/nvlink-2gpu";
const PAIR_SOCK: &str = "kata-nvlink-2gpu.sock";
const PAIR_SPEC: &str = "kata.nvidia.com-nvlink-2gpu.yaml";
/// The fabric's ID under [`fabric_vfio`].
const FABRIC_ID: &str = "0000:05:00";

/// `gpus` GPU cdevs, then the four PFs of the management ConnectX at slot
/// 0000:05:00, two of which have the VPD marker.
fn fabric_vfio(gpus: u32) -> TempDir {
    let vfio = fake_vfio(gpus);
    for function in 0..4 {
        add_connectx_cdev(
            vfio.path(),
            gpus + function,
            &format!("{FABRIC_ID}.{function}"),
            function < 2,
        );
    }
    vfio
}

/// A node with GPUs, the fabric and a view service with no view published.
async fn node_with_view(gpus: u32, endpoint: Option<&str>) -> (Node, Published) {
    let owner = unpublished(endpoint).await;
    let node = Node::start_with(
        fabric_vfio(gpus),
        &[GPU, FABRIC],
        Naming::Alias,
        Some(&owner.publisher),
    )
    .await;
    (node, owner)
}

/// A node with [`four_labeled_gpus`], the fabric of four switch chips and
/// one server per name in `resources`.
async fn partition_node(resources: &[&str], owner: &Published) -> Node {
    let vfio = TempDir::new().unwrap();
    four_labeled_gpus(vfio.path());
    add_four_switches(vfio.path());
    Node::start_with(vfio, resources, Naming::Alias, Some(&owner.publisher)).await
}

/// The ID and the health of every device, in list order.
fn health(list: &ListAndWatchResponse) -> Vec<(&str, &str)> {
    list.devices
        .iter()
        .map(|d| (d.id.as_str(), d.health.as_str()))
        .collect()
}

/// The next ListAndWatch message, which the poller sends after its next tick.
async fn next(stream: &mut Streaming<ListAndWatchResponse>) -> ListAndWatchResponse {
    tokio::time::timeout(Duration::from_secs(10), stream.message())
        .await
        .expect("timed out waiting for the device list")
        .unwrap()
        .expect("stream closed")
}

/// One Allocate with one container per ID list.
async fn allocate(
    node: &Node,
    sock: &str,
    containers: &[&[&str]],
) -> Result<Vec<ContainerAllocateResponse>, Status> {
    let container_requests = containers
        .iter()
        .map(|ids| ContainerAllocateRequest {
            devices_i_ds: ids.iter().map(|id| id.to_string()).collect(),
        })
        .collect();
    node.client(sock)
        .await
        .allocate(Request::new(AllocateRequest { container_requests }))
        .await
        .map(|response| response.into_inner().container_responses)
}

async fn allocate_fabric(node: &Node) -> ContainerAllocateResponse {
    allocate(node, FABRIC_SOCK, &[&[FABRIC_ID]])
        .await
        .unwrap()
        .remove(0)
}

#[tokio::test]
async fn management_pfs_are_served_as_one_nvswitch_fabric() {
    // HGX B200/B300: the Service VM is given the PFs of the management
    // ConnectX.  Two of the four PFs have the VPD marker, but all four are
    // one fabric.  A Service VM that requests nvidia.com/nvswitch-fabric: 1
    // is given every function.  A VFIO-bound data-path ConnectX has the same
    // vendor and class and must not be advertised.
    let vfio = fabric_vfio(2);
    add_connectx_cdev(vfio.path(), 6, "0000:18:00.0", false);

    // The fabric is bound, so the GPUs are advertised only under a published
    // view.
    let owner = published(fabric_view(ViewUnit::Gpu, &[])).await;
    let node = Node::start_with(vfio, &[GPU, FABRIC], Naming::Alias, Some(&owner.publisher)).await;

    let (_gpu_stream, gpus) = node.snapshot("kata-gpu.sock").await;
    assert_eq!(gpus.devices.len(), 2);
    let (_fabric_stream, fabric) = node.snapshot(FABRIC_SOCK).await;
    assert_eq!(fabric.devices.len(), 1);

    // The cdi module tests the shape of the spec; this test checks only that
    // each spec holds its own cdevs.
    let sw = node.spec("kata.nvidia.com-nvswitch-fabric.yaml").unwrap();
    assert!(sw.contains("devices/vfio2") && sw.contains("devices/vfio5"));
    assert!(!sw.contains("devices/vfio6"));
    assert!(!node
        .spec("kata.nvidia.com-gpu.yaml")
        .unwrap()
        .contains("devices/vfio2"));

    let resp = allocate_fabric(&node).await;
    assert_eq!(
        resp.cdi_devices[0].name,
        "nvidia.com/nvswitch-fabric=0000:05:00"
    );

    node.shutdown().await;
    owner.stop.cancel();
}

#[tokio::test]
async fn without_the_view_service_the_holder_receives_no_token() {
    let node = Node::start(fabric_vfio(0), &[FABRIC]).await;
    assert!(allocate_fabric(&node).await.envs.is_empty());
    node.shutdown().await;
}

#[tokio::test]
async fn fabric_allocate_passes_endpoint_and_a_new_token_to_the_holder() {
    // The Service VM needs the endpoint and the token to publish, and no
    // other container may receive them.  Each fabric allocation rotates the
    // token, so the token of the previous holder stops working.
    let (node, owner) = node_with_view(1, Some("http://10.0.0.7:9877")).await;
    let view = &owner.publisher.view;
    let before = view.token();

    let resp = allocate_fabric(&node).await;
    assert_eq!(
        resp.cdi_devices[0].name,
        "nvidia.com/nvswitch-fabric=0000:05:00"
    );
    let token = view.token();
    assert_ne!(
        token, before,
        "the token rotates on every fabric allocation"
    );
    assert_eq!(resp.envs[TOKEN_ENV], token);
    assert_eq!(resp.envs[ENDPOINT_ENV], "http://10.0.0.7:9877");
    assert_eq!(resp.envs.len(), 2);

    let again = allocate_fabric(&node).await;
    assert_ne!(again.envs[TOKEN_ENV], token);
    assert_eq!(again.envs[TOKEN_ENV], view.token());

    // The GPU server was given the same publisher, but a GPU allocation sets
    // no environment variables and does not rotate the token.  The fabric is
    // bound, so the GPU is advertised only after the holder publishes.
    owner.publish(fabric_view(ViewUnit::Gpu, &[])).await;
    let resp = allocate(&node, "kata-gpu.sock", &[&["0000:00:00"]])
        .await
        .unwrap()
        .remove(0);
    assert_eq!(resp.cdi_devices[0].name, "nvidia.com/gpu=0000:00:00");
    assert!(resp.envs.is_empty());
    assert_eq!(view.token(), again.envs[TOKEN_ENV]);

    node.shutdown().await;
    owner.stop.cancel();
}

#[tokio::test]
async fn without_a_node_address_the_holder_still_receives_the_token() {
    let (node, owner) = node_with_view(0, None).await;
    let resp = allocate_fabric(&node).await;
    assert_eq!(resp.envs.len(), 1);
    assert_eq!(resp.envs[TOKEN_ENV], owner.publisher.view.token());
    node.shutdown().await;
    owner.stop.cancel();
}

#[tokio::test]
async fn a_failed_or_empty_allocate_keeps_the_holders_token() {
    // The token rotates only for a new holder of the fabric.  A request for a
    // device that is gone fails and a request for no device has no holder, so
    // neither invalidates the token of the current holder.
    let (node, owner) = node_with_view(0, None).await;
    let view = &owner.publisher.view;

    let holder = allocate_fabric(&node).await.envs[TOKEN_ENV].clone();
    assert_eq!(holder, view.token());

    let status = allocate(&node, FABRIC_SOCK, &[&["0000:06:00"]])
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::NotFound);
    assert_eq!(view.token(), holder);

    let empty = allocate(&node, FABRIC_SOCK, &[&[]])
        .await
        .unwrap()
        .remove(0);
    assert!(empty.cdi_devices.is_empty() && empty.envs.is_empty());
    assert_eq!(view.token(), holder);

    // Of the two containers in one request, only the one that requests the
    // fabric receives the environment variables.
    let both = allocate(&node, FABRIC_SOCK, &[&[FABRIC_ID], &[]])
        .await
        .unwrap();
    assert_eq!(both[0].envs[TOKEN_ENV], view.token());
    assert!(both[1].cdi_devices.is_empty() && both[1].envs.is_empty());

    node.shutdown().await;
    owner.stop.cancel();
}

#[tokio::test]
async fn a_token_that_cannot_be_written_fails_the_allocate_and_keeps_the_holders_token() {
    let (node, owner) = node_with_view(0, None).await;
    let holder = allocate_fabric(&node).await.envs[TOKEN_ENV].clone();

    // A directory at the temporary name makes the token write fail.
    std::fs::create_dir(owner.state.path().join("fabric-view.token.tmp")).unwrap();
    let status = allocate(&node, FABRIC_SOCK, &[&[FABRIC_ID]])
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::Unavailable);
    assert_eq!(owner.publisher.view.token(), holder);

    node.shutdown().await;
    owner.stop.cancel();
}

#[tokio::test]
async fn gpus_are_advertised_only_after_the_first_view_is_published() {
    // The order of events on a real node: the fabric is bound, the Service
    // VM starts, and its Fabric Manager client publishes.  Before the first
    // view no GPU is advertised under any name.
    let owner = unpublished(None).await;
    let node = partition_node(&[PAIR, GPU, FABRIC], &owner).await;

    let (mut pairs, first) = node.snapshot(PAIR_SOCK).await;
    assert!(first.devices.is_empty());
    let (mut gpus, first) = node.snapshot("kata-gpu.sock").await;
    assert!(first.devices.is_empty());
    let (_fabric, fabric) = node.snapshot(FABRIC_SOCK).await;
    assert_eq!(fabric.devices.len(), 1);

    owner.publish(fabric_view(ViewUnit::Partition, PAIRS)).await;
    assert_eq!(
        health(&next(&mut pairs).await),
        [("p6", "Healthy"), ("p7", "Healthy")]
    );

    // Under unit gpu the same GPUs are advertised under the plain GPU name.
    owner.publish(fabric_view(ViewUnit::Gpu, PAIRS)).await;
    assert_eq!(next(&mut gpus).await.devices.len(), 4);
    assert!(next(&mut pairs).await.devices.is_empty());

    node.shutdown().await;
    owner.stop.cancel();
}

#[tokio::test]
async fn active_partitions_are_served_as_nvlink_units() {
    // The Service VM made two pairs of the four GPUs, so the kubelet is sent
    // two nvidia.com/nvlink-2gpu devices and no plain GPU.  The CDI device
    // of a pair has the functions of both GPUs, and Allocate names the pair.
    let owner = published(fabric_view(ViewUnit::Partition, PAIRS)).await;
    let node = partition_node(&[PAIR, GPU, FABRIC], &owner).await;

    let (_units, units) = node.snapshot(PAIR_SOCK).await;
    assert_eq!(units.devices.len(), 2);
    let (_gpus, gpus) = node.snapshot("kata-gpu.sock").await;
    assert!(gpus.devices.is_empty());
    let (_fabric, fabric) = node.snapshot(FABRIC_SOCK).await;
    assert_eq!(fabric.devices.len(), 1);

    let spec: Spec = serde_saphyr::from_str(&node.spec(PAIR_SPEC).unwrap()).unwrap();
    assert_eq!(spec.kind, PAIR);
    let cdevs = |i: usize| -> Vec<String> {
        spec.devices[i]
            .container_edits
            .device_nodes
            .as_ref()
            .unwrap()
            .iter()
            .map(|node| node.path.rsplit('/').next().unwrap().to_owned())
            .collect()
    };
    // The functions have the member order of Fabric Manager.
    assert_eq!(spec.devices[0].name, "p6");
    assert_eq!(cdevs(0), ["vfio3", "vfio1"]);
    assert_eq!(spec.devices[1].name, "p7");
    assert_eq!(cdevs(1), ["vfio0", "vfio2"]);

    let resp = allocate(&node, PAIR_SOCK, &[&["p7"]])
        .await
        .unwrap()
        .remove(0);
    assert_eq!(resp.cdi_devices[0].name, "nvidia.com/nvlink-2gpu=p7");
    assert!(resp.envs.is_empty());

    node.shutdown().await;
    owner.stop.cancel();
}

#[tokio::test]
async fn an_incomplete_partition_is_served_unhealthy() {
    // GPU 6 is present but not bound, so pair 6 is Unhealthy and pair 7 is
    // Healthy.  The kubelet counts pair 6 in the capacity only.  The CDI
    // spec names only pair 7, and Allocate rejects the ID of pair 6.
    let owner = published(fabric_view(ViewUnit::Partition, PAIRS)).await;
    let vfio = TempDir::new().unwrap();
    four_labeled_gpus(vfio.path());
    add_four_switches(vfio.path());
    std::fs::remove_file(vfio.path().join("devices/vfio1")).unwrap();
    let node = Node::start_with(vfio, &[PAIR, FABRIC], Naming::Alias, Some(&owner.publisher)).await;

    let (_units, units) = node.snapshot(PAIR_SOCK).await;
    assert_eq!(health(&units), [("p6", "Unhealthy"), ("p7", "Healthy")]);

    let spec: Spec = serde_saphyr::from_str(&node.spec(PAIR_SPEC).unwrap()).unwrap();
    assert_eq!(spec.devices.len(), 1);
    assert_eq!(spec.devices[0].name, "p7");

    let err = allocate(&node, PAIR_SOCK, &[&["p6"]]).await.unwrap_err();
    assert_eq!(err.code(), Code::NotFound);

    node.shutdown().await;
    owner.stop.cancel();
}

#[tokio::test]
async fn a_partition_no_longer_supported_is_unhealthy_and_has_no_cdi_name() {
    // The cdevs of the pair do not change, only its health does, so the key
    // of the poller must hold the health.  The kubelet then receives a new
    // list, and the CDI spec no longer names the pair.
    let owner = published(fabric_view(ViewUnit::Partition, PAIRS)).await;
    let node = partition_node(&[PAIR, FABRIC], &owner).await;

    let (mut stream, first) = node.snapshot(PAIR_SOCK).await;
    assert_eq!(health(&first), [("p6", "Healthy"), ("p7", "Healthy")]);
    assert!(node.spec(PAIR_SPEC).unwrap().contains("name: p7"));

    let view = unsupported(fabric_view(ViewUnit::Partition, PAIRS), 7, &[7, 8]);
    owner.publish(view).await;

    assert_eq!(
        health(&next(&mut stream).await),
        [("p6", "Healthy"), ("p7", "Unhealthy")]
    );
    let spec = node.spec(PAIR_SPEC).unwrap();
    assert!(spec.contains("name: p6") && !spec.contains("name: p7"));

    node.shutdown().await;
    owner.stop.cancel();
}
