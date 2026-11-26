//! Integration tests for the fabric.  The NVSwitch fabric is one device, and
//! its Allocate passes the endpoint and the token to the Service VM.

mod common;

use kata_device_plugin::dp::v1beta1::{
    AllocateRequest, ContainerAllocateRequest, ContainerAllocateResponse,
};
use kata_device_plugin::plugin::Publisher;
use kata_device_plugin::vfio::Naming;
use kata_device_plugin::view::View;
use kata_fabric_api::{ENDPOINT_ENV, TOKEN_ENV};
use pcilibs_rs::testfs::add_connectx_cdev;
use tempfile::TempDir;
use tonic::{Code, Request, Status};

use common::*;

const GPU: &str = "nvidia.com/gpu";
const FABRIC: &str = "nvidia.com/nvswitch-fabric";
const FABRIC_SOCK: &str = "kata-nvswitch-fabric.sock";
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

/// A node with GPUs, the fabric and its own view.
async fn node_with_view(gpus: u32, endpoint: Option<&str>) -> (Node, Publisher, TempDir) {
    let state = TempDir::new().unwrap();
    let publisher = Publisher {
        view: View::load(state.path()).unwrap(),
        endpoint: endpoint.map(str::to_owned),
    };
    let node = Node::start_with(
        fabric_vfio(gpus),
        &[GPU, FABRIC],
        Naming::Alias,
        Some(&publisher),
    )
    .await;
    (node, publisher, state)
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

    let node = Node::start(vfio, &[GPU, FABRIC]).await;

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
    // A node without the view service has no token.
    assert!(resp.envs.is_empty());

    node.shutdown().await;
}

#[tokio::test]
async fn fabric_allocate_passes_endpoint_and_a_new_token_to_the_holder() {
    // The Service VM needs the endpoint and the token to publish, and no
    // other container may receive them.  Each fabric allocation rotates the
    // token, so the token of the previous holder stops working.
    let (node, publisher, _state) = node_with_view(1, Some("http://10.0.0.7:9877")).await;
    let view = &publisher.view;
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
    // no environment variables and does not rotate the token.
    let resp = allocate(&node, "kata-gpu.sock", &[&["0000:00:00"]])
        .await
        .unwrap()
        .remove(0);
    assert_eq!(resp.cdi_devices[0].name, "nvidia.com/gpu=0000:00:00");
    assert!(resp.envs.is_empty());
    assert_eq!(view.token(), again.envs[TOKEN_ENV]);

    node.shutdown().await;
}

#[tokio::test]
async fn without_a_node_address_the_holder_still_receives_the_token() {
    let (node, publisher, _state) = node_with_view(0, None).await;
    let resp = allocate_fabric(&node).await;
    assert_eq!(resp.envs.len(), 1);
    assert_eq!(resp.envs[TOKEN_ENV], publisher.view.token());
    node.shutdown().await;
}

#[tokio::test]
async fn a_failed_or_empty_allocate_keeps_the_holders_token() {
    // The token rotates only for a new holder of the fabric.  A request for a
    // device that is gone fails and a request for no device has no holder, so
    // neither invalidates the token of the current holder.
    let (node, publisher, _state) = node_with_view(0, None).await;
    let view = &publisher.view;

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
}

#[tokio::test]
async fn a_token_that_cannot_be_written_fails_the_allocate_and_keeps_the_holders_token() {
    let (node, publisher, state) = node_with_view(0, None).await;
    let holder = allocate_fabric(&node).await.envs[TOKEN_ENV].clone();

    // A directory at the temporary name makes the token write fail.
    std::fs::create_dir(state.path().join("fabric-view.token.tmp")).unwrap();
    let status = allocate(&node, FABRIC_SOCK, &[&[FABRIC_ID]])
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::Unavailable);
    assert_eq!(publisher.view.token(), holder);

    node.shutdown().await;
}
