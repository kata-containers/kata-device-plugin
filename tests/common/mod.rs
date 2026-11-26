//! Fixtures shared by the integration tests: a mock kubelet, a node of
//! DeviceServers over a fake /dev/vfio, and a fabric view service.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use kata_device_plugin::dp::v1beta1::{
    device_plugin_client::DevicePluginClient,
    registration_server::{Registration, RegistrationServer},
    Empty, ListAndWatchResponse, RegisterRequest,
};
use kata_device_plugin::plugin::{DeviceServer, Publisher};
use kata_device_plugin::vfio::Naming;
use kata_device_plugin::view;
use kata_fabric_api::grpc::{with_token, FabricViewServiceClient};
use kata_fabric_api::v1::{self, FabricView};
use kata_fabric_api::ViewUnit;
use pcilibs_rs::testfs::{add as add_dev, add_at};
use tempfile::TempDir;
use tokio::net::UnixListener;
use tokio_stream::wrappers::UnixListenerStream;
use tokio_util::sync::CancellationToken;
use tonic::transport::{Channel, Endpoint, Server, Uri};
use tonic::{Request, Response, Status, Streaming};
use tower::service_fn;

// ── mock kubelet ──────────────────────────────────────────────────────────────

pub struct MockKubelet {
    pub socket_dir: PathBuf,
    pub registered: Arc<Mutex<Option<RegisterRequest>>>,
}

#[tonic::async_trait]
impl Registration for MockKubelet {
    async fn register(&self, req: Request<RegisterRequest>) -> Result<Response<Empty>, Status> {
        let req = req.into_inner();
        // The real kubelet dials the endpoint and probes it inside Register.
        // A plugin that registers before it serves deadlocks here.
        let sock = self.socket_dir.join(&req.endpoint);
        let probe = async {
            let mut client = unix_client(sock).await;
            client
                .get_device_plugin_options(Request::new(Empty {}))
                .await
        };
        tokio::time::timeout(Duration::from_secs(2), probe)
            .await
            .map_err(|_| Status::deadline_exceeded("failed to dial device plugin"))?
            .map_err(|e| Status::unknown(format!("endpoint probe failed: {e}")))?;
        *self.registered.lock().unwrap() = Some(req);
        Ok(Response::new(Empty {}))
    }
}

// ── helpers ───────────────────────────────────────────────────────────────────

/// n GPU cdevs (vfio0..vfio(n-1)); n = 0 gives an empty devices dir.
pub fn fake_vfio(n: u32) -> TempDir {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir(dir.path().join("devices")).unwrap();
    for i in 0..n {
        add_dev(dir.path(), i, 0x10de, 0x2330, 0x030200);
    }
    dir
}

pub async fn unix_client(socket_path: PathBuf) -> DevicePluginClient<Channel> {
    let channel = Endpoint::try_from("http://[::]:0")
        .unwrap()
        .connect_with_connector(service_fn(move |_: Uri| {
            let socket_path = socket_path.clone();
            async move {
                // tonic 0.12 speaks hyper 1.0 IO traits, not tokio's.
                Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(
                    tokio::net::UnixStream::connect(socket_path).await?,
                ))
            }
        }))
        .await
        .unwrap();
    DevicePluginClient::new(channel)
}

/// A running fabric view service and the publisher for the servers.
pub struct Published {
    pub publisher: Publisher,
    pub stop: CancellationToken,
    pub state: TempDir,
    port: u16,
}

impl Published {
    /// One Publish call with the current token.
    pub async fn publish(&self, fabric_view: FabricView) {
        let channel = Endpoint::from_shared(format!("http://127.0.0.1:{}", self.port))
            .unwrap()
            .connect()
            .await
            .unwrap();
        let token = self.publisher.view.token();
        FabricViewServiceClient::new(channel)
            .publish(with_token(Request::new(fabric_view), &token).unwrap())
            .await
            .unwrap();
    }
}

/// The view service of a node before the first Publish call.  A real node is
/// in this state from the plugin start until the Service VM publishes.
pub async fn unpublished(endpoint: Option<&str>) -> Published {
    let state = TempDir::new().unwrap();
    let (view, tcp) = view::open(state.path(), 0).await.unwrap();
    let port = tcp.local_addr().unwrap().port();
    let stop = CancellationToken::new();
    tokio::spawn(view::serve(view.clone(), tcp, stop.clone()));
    Published {
        publisher: Publisher {
            view,
            endpoint: endpoint.map(str::to_owned),
        },
        stop,
        state,
        port,
    }
}

/// A view service with `fabric_view` published.
pub async fn published(fabric_view: FabricView) -> Published {
    let owner = unpublished(None).await;
    owner.publish(fabric_view).await;
    assert!(
        owner.publisher.view.current().is_some(),
        "the published view did not become current"
    );
    owner
}

/// A view with the partitions `(id, active, member physical IDs)`.
pub fn fabric_view(unit: ViewUnit, partitions: &[(u32, bool, &[u32])]) -> FabricView {
    FabricView {
        partitions: Some(v1::PartitionList {
            version: 1,
            max_num_partitions: 15,
            partition_info: partitions
                .iter()
                .map(|&(id, active, members)| v1::Partition {
                    partition_id: id,
                    is_active: active,
                    gpu_info: members
                        .iter()
                        .map(|&physical_id| v1::PartitionGpu {
                            physical_id,
                            ..Default::default()
                        })
                        .collect(),
                })
                .collect(),
        }),
        unsupported: None,
        unit: unit.into(),
    }
}

/// `view` with partition `id` in the unsupported list of Fabric Manager.
pub fn unsupported(mut view: FabricView, id: u32, members: &[u32]) -> FabricView {
    view.unsupported = Some(v1::UnsupportedPartitionList {
        version: 1,
        partition_info: vec![v1::UnsupportedPartition {
            partition_id: id,
            gpu_physical_ids: members.to_vec(),
        }],
    });
    view
}

/// A GPU as cdev `n` at `address`, with a slot label that names module slot
/// `module` in the format of DGX firmware.
pub fn add_labeled_gpu(root: &Path, n: u32, address: &str, module: u8) {
    let function = add_at(root, n, address, 0x10de, 0x2330, 0x030200);
    std::fs::write(function.join("label"), format!("GPU{n}, SMX{module}\n")).unwrap();
}

/// GPUs 5 to 8 of a DGX NVL8 as cdevs 0 to 3.  The module slot of a GPU is
/// its physical ID in Fabric Manager.  Cdev order, address order and module
/// order all differ.
pub fn four_labeled_gpus(root: &Path) {
    for (n, address, module) in [
        (0, "0000:1a:00.0", 7),
        (1, "0000:3c:00.0", 6),
        (2, "0000:62:00.0", 8),
        (3, "0000:73:00.0", 5),
    ] {
        add_labeled_gpu(root, n, address, module);
    }
}

/// The two pairs of the DGX table over [`four_labeled_gpus`], both active.
/// Partition 6 is GPUs 5 and 6 (cdevs 3 and 1), and partition 7 is GPUs 7
/// and 8 (cdevs 0 and 2).
pub const PAIRS: &[(u32, bool, &[u32])] = &[(6, true, &[5, 6]), (7, true, &[7, 8])];

/// The fabric of an HGX H100 as cdevs 4 to 7: four bound switch chips.
pub fn add_four_switches(root: &Path) {
    for n in 4..8 {
        add_dev(root, n, 0x10de, 0x22a3, 0x068000);
    }
}

/// Mock kubelet plus one running DeviceServer per resource name.
pub struct Node {
    // Keeps the fake /dev/vfio alive for the servers' lifetime.
    pub _vfio: TempDir,
    pub sockets: TempDir,
    pub cdi: TempDir,
    pub registered: Arc<Mutex<Option<RegisterRequest>>>,
    pub token: CancellationToken,
    pub servers: Vec<tokio::task::JoinHandle<anyhow::Result<()>>>,
    pub kubelet: Option<tokio::task::JoinHandle<()>>,
}

impl Node {
    pub async fn start(vfio: TempDir, resources: &[&str]) -> Node {
        Self::start_with(vfio, resources, Naming::Alias, None).await
    }

    /// Every server is given `publisher` and reads its view, but only the
    /// fabric's server keeps the publisher.
    pub async fn start_with(
        vfio: TempDir,
        resources: &[&str],
        naming: Naming,
        publisher: Option<&Publisher>,
    ) -> Node {
        let sockets = TempDir::new().unwrap();
        let cdi = TempDir::new().unwrap();
        let registered = Arc::new(Mutex::new(None));

        let listener = UnixListener::bind(sockets.path().join("kubelet.sock")).unwrap();
        let mock = MockKubelet {
            socket_dir: sockets.path().to_path_buf(),
            registered: registered.clone(),
        };
        let kubelet = tokio::spawn(async move {
            Server::builder()
                .add_service(RegistrationServer::new(mock))
                .serve_with_incoming(UnixListenerStream::new(listener))
                .await
                .ok();
        });

        let token = CancellationToken::new();
        let servers = resources
            .iter()
            .map(|name| {
                let mut server = DeviceServer::new(
                    name,
                    naming,
                    vfio.path().to_str().unwrap(),
                    vfio.path().to_str().unwrap(),
                    sockets.path().to_str().unwrap(),
                    cdi.path().to_str().unwrap(),
                );
                if let Some(publisher) = publisher {
                    server = server.with_publisher(publisher);
                }
                tokio::spawn(server.run(token.clone()))
            })
            .collect();
        // Let registration and the kubelet dial-back settle.
        tokio::time::sleep(Duration::from_millis(400)).await;

        Node {
            _vfio: vfio,
            sockets,
            cdi,
            registered,
            token,
            servers,
            kubelet: Some(kubelet),
        }
    }

    pub async fn stop_kubelet(&mut self, remove_plugin_socket: bool) -> anyhow::Result<()> {
        if let Some(task) = self.kubelet.take() {
            task.abort();
            let _ = task.await;
        }
        std::fs::remove_file(self.sockets.path().join("kubelet.sock"))?;
        if remove_plugin_socket {
            std::fs::remove_file(self.sockets.path().join("kata-gpu.sock"))?;
        }
        *self.registered.lock().map_err(|e| anyhow::anyhow!("{e}"))? = None;
        Ok(())
    }

    pub fn start_kubelet(&mut self) -> anyhow::Result<()> {
        let listener = UnixListener::bind(self.sockets.path().join("kubelet.sock"))?;
        let mock = MockKubelet {
            socket_dir: self.sockets.path().to_path_buf(),
            registered: self.registered.clone(),
        };
        self.kubelet = Some(tokio::spawn(async move {
            Server::builder()
                .add_service(RegistrationServer::new(mock))
                .serve_with_incoming(UnixListenerStream::new(listener))
                .await
                .ok();
        }));
        Ok(())
    }

    pub async fn wait_for_registration(&self) -> anyhow::Result<RegisterRequest> {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let registration = self
                    .registered
                    .lock()
                    .map_err(|e| anyhow::anyhow!("{e}"))?
                    .clone();
                if let Some(registration) = registration {
                    return Ok(registration);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .context("plugin did not register with restarted kubelet")?
    }

    pub async fn client(&self, sock: &str) -> DevicePluginClient<Channel> {
        unix_client(self.sockets.path().join(sock)).await
    }

    /// First ListAndWatch message plus the still-open stream.
    pub async fn snapshot(
        &self,
        sock: &str,
    ) -> (Streaming<ListAndWatchResponse>, ListAndWatchResponse) {
        let mut stream = self
            .client(sock)
            .await
            .list_and_watch(Request::new(Empty {}))
            .await
            .unwrap()
            .into_inner();
        let resp = tokio::time::timeout(Duration::from_secs(2), stream.message())
            .await
            .expect("ListAndWatch timeout")
            .unwrap()
            .expect("stream closed");
        (stream, resp)
    }

    pub fn spec(&self, file: &str) -> Option<String> {
        std::fs::read_to_string(self.cdi.path().join(file)).ok()
    }

    /// Cancel and require prompt exit: a graceful drain would hang forever on
    /// the held-open ListAndWatch streams.
    pub async fn shutdown(self) {
        self.token.cancel();
        for task in self.servers {
            tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .expect("server did not shut down after cancel")
                .unwrap()
                .expect("server failed");
        }
        if let Some(task) = self.kubelet {
            task.abort();
            let _ = task.await;
        }
    }
}
