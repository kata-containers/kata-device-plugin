//! The fabric view, published by the Fabric Manager client in the Service VM.
//! The plugin stores the last published view.
//!
//! Only the holder of `nvidia.com/nvswitch-fabric` may publish.  The plugin
//! generates a token, stores it on disk and passes it to the holder in the
//! fabric's Allocate.  The listener accepts only the current token.
//!
//! One Publish call replaces the view, which is stored on disk next to the
//! token so that a plugin restart reads both back.  A token rotation deletes
//! it.  ARCHITECTURE.md, "Fabric partitions", explains why a stale view is
//! acceptable.

use std::io::{self, Read};
use std::net::{AddrParseError, IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Context;
use kata_fabric_api::grpc::{check_token, FabricViewService, FabricViewServiceServer};
use kata_fabric_api::v1::{FabricView, PublishResponse};
use kata_fabric_api::ViewUnit;
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tokio_util::sync::CancellationToken;
use tonic::metadata::MetadataMap;
use tonic::transport::Server;
use tonic::{Request, Response, Status};
use tracing::{info, warn};

/// The state directory of the plugin on the host, which holds the token and
/// the last view.  A pod restart does not clear it.  A node reboot does, and
/// it also ends every Service VM that held a token.
pub const STATE_DIR: &str = "/var/run/kata-device-plugin";
const TOKEN_FILE: &str = "fabric-view.token";
/// The last published view as JSON with the fmpm field names, which an
/// operator can read on the node.
const VIEW_FILE: &str = "fabric-view.json";
/// The port publishers connect to, which the chart exposes on the node.  It
/// is fixed, as the kubelet socket directory is.
pub const PORT: u16 = 9877;
/// The chart sets this variable to the node address from the downward API
/// (`status.hostIP`), and the plugin passes `http://<ip>:PORT` to the fabric
/// holder.  Without the variable the holder receives a token and no endpoint.
pub const HOST_IP_ENV: &str = "KATA_DEVICE_PLUGIN_HOST_IP";

struct State {
    token: String,
    current: Option<FabricView>,
}

/// The published view and the token required to publish.
pub struct View {
    state: Mutex<State>,
    token_path: PathBuf,
    view_path: PathBuf,
}

impl View {
    /// Reads the token and the view of the previous plugin instance, and
    /// generates a token when none is stored.  A Service VM that is still
    /// running after a plugin restart can then publish with its token.
    pub fn load(state_dir: &Path) -> anyhow::Result<Arc<Self>> {
        std::fs::create_dir_all(state_dir)
            .with_context(|| format!("create {}", state_dir.display()))?;
        let token_path = state_dir.join(TOKEN_FILE);
        let token = match std::fs::read_to_string(&token_path) {
            Ok(token) if is_token(token.trim()) => token.trim().to_owned(),
            Ok(_) => {
                warn!(path = %token_path.display(), "token file is not a token, generating a new one");
                write_token(&token_path)?
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => write_token(&token_path)?,
            Err(e) => return Err(e).with_context(|| format!("read {}", token_path.display())),
        };
        let view_path = state_dir.join(VIEW_FILE);
        let current = match std::fs::read(&view_path) {
            Ok(bytes) => match serde_json::from_slice::<FabricView>(&bytes) {
                Ok(view) => {
                    info!("fabric view: {view}, read from the state directory");
                    Some(view)
                }
                Err(e) => {
                    warn!(path = %view_path.display(), "view file is not a view, ignored: {e}");
                    None
                }
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e).with_context(|| format!("read {}", view_path.display())),
        };
        Ok(Arc::new(Self {
            state: Mutex::new(State { token, current }),
            token_path,
            view_path,
        }))
    }

    pub fn token(&self) -> String {
        self.state.lock().unwrap().token.clone()
    }

    /// Generates a new token and deletes the view, which listed the
    /// partitions of the previous holder.  The previous token stops working.
    pub fn rotate_token(&self) -> anyhow::Result<String> {
        let mut state = self.state.lock().unwrap();
        // The view file is removed first, so a failed removal returns before
        // the token changes.  The removal does not depend on the view in
        // memory, so a retry also removes a file left by an earlier call.
        remove(&self.view_path)?;
        if state.current.take().is_some() {
            info!("fabric view: deleted, the fabric has a new holder");
        }
        let token = write_token(&self.token_path)?;
        state.token = token.clone();
        Ok(token)
    }

    /// The last published view.  `None` before the first Publish call and
    /// after a token rotation.
    pub fn current(&self) -> Option<FabricView> {
        self.state.lock().unwrap().current.clone()
    }

    /// Replaces the view.  The file is written first and a failed write
    /// rejects the call, so the file and the view in memory agree at the next
    /// start.  The token is compared under the lock that replaces the view.
    /// Otherwise a request accepted before a rotation could store the view of
    /// the previous holder after the rotation deleted it.
    fn publish(&self, metadata: &MetadataMap, view: FabricView) -> Result<(), Status> {
        let mut state = self.state.lock().unwrap();
        check_token(metadata, &state.token)?;
        // prost decodes a number without an enum variant as the raw number.
        if ViewUnit::try_from(view.unit).is_err() {
            return Err(Status::invalid_argument(format!(
                "unknown unit {}",
                view.unit
            )));
        }
        serde_json::to_vec_pretty(&view)
            .context("encode the fabric view")
            .and_then(|json| write(&self.view_path, &json, 0o644))
            .map_err(|e| Status::unavailable(format!("the view cannot be stored: {e:#}")))?;
        if state.current.as_ref() != Some(&view) {
            info!("fabric view: {view}");
        }
        state.current = Some(view);
        Ok(())
    }
}

/// The publish endpoint of this node, built from the node address.  Fails for
/// a value that is not an IP address, for example a hostname; the caller logs
/// the error with the value.
pub fn endpoint(host_ip: &str) -> Result<String, AddrParseError> {
    let ip: IpAddr = host_ip.trim().parse()?;
    // SocketAddr brackets an IPv6 address, as a URL authority requires.
    Ok(format!("http://{}", SocketAddr::new(ip, PORT)))
}

fn is_token(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Writes 256 random bits as hex to a file that only the owner can read.
fn write_token(path: &Path) -> anyhow::Result<String> {
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut urandom| urandom.read_exact(&mut bytes))
        .context("read /dev/urandom")?;
    let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    write(path, token.as_bytes(), 0o600)?;
    Ok(token)
}

/// Writes a temporary file and renames it, so a reader never reads a partial
/// file.  The temporary name is the file name plus `.tmp`, so the token and
/// the view have different temporary names.  The mode is set after opening
/// because `OpenOptions::mode` applies only to a file this call creates: a
/// temporary file left by a failed write would otherwise keep its old mode.
fn write(path: &Path, bytes: &[u8], mode: u32) -> anyhow::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(&tmp)
        .and_then(|mut file| {
            file.set_permissions(std::fs::Permissions::from_mode(mode))?;
            io::Write::write_all(&mut file, bytes)
        })
        .and_then(|()| std::fs::rename(&tmp, path))
        .with_context(|| format!("write {}", path.display()))
}

fn remove(path: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("remove {}", path.display())),
    }
}

struct Service {
    view: Arc<View>,
}

#[tonic::async_trait]
impl FabricViewService for Service {
    async fn publish(
        &self,
        request: Request<FabricView>,
    ) -> Result<Response<PublishResponse>, Status> {
        let (metadata, _, view) = request.into_parts();
        self.view.publish(&metadata, view)?;
        Ok(Response::new(PublishResponse {}))
    }
}

/// Loads the state and binds the listener in one result, so a caller never
/// has a view without a listener for its publisher.
pub async fn open(state_dir: &Path, port: u16) -> anyhow::Result<(Arc<View>, TcpListener)> {
    let view = View::load(state_dir)?;
    Ok((view, bind(port).await?))
}

/// Binds the listener on every interface because the pod address is not a
/// constant.
async fn bind(port: u16) -> anyhow::Result<TcpListener> {
    // Linux binds the IPv6 wildcard dual-stack, so it also accepts IPv4
    // connections.  A pod without IPv6 cannot bind it and falls back to the
    // IPv4 wildcard.
    bind_first(
        (Ipv6Addr::UNSPECIFIED, port).into(),
        (Ipv4Addr::UNSPECIFIED, port).into(),
    )
    .await
    .with_context(|| format!("bind port {port}"))
}

async fn bind_first(first: SocketAddr, second: SocketAddr) -> io::Result<TcpListener> {
    match TcpListener::bind(first).await {
        Ok(tcp) => Ok(tcp),
        Err(_) => TcpListener::bind(second).await,
    }
}

/// Serves until shutdown.  No interceptor checks the token: an interceptor
/// runs before the request body arrives, and the token can rotate between the
/// two.  `View::publish` checks it.
pub async fn serve(
    view: Arc<View>,
    tcp: TcpListener,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    info!(address = ?tcp.local_addr().ok(), "fabric view service starting");
    Server::builder()
        .add_service(FabricViewServiceServer::new(Service { view }))
        .serve_with_incoming_shutdown(TcpListenerStream::new(tcp), shutdown.cancelled_owned())
        .await
        .context("fabric view port")
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::Duration;

    use kata_fabric_api::grpc::{PublishError, Target};
    use kata_fabric_api::{v1, TOKEN_METADATA_KEY};
    use tempfile::TempDir;
    use tonic::Code;

    fn view(unit: ViewUnit, active: &[u32]) -> FabricView {
        FabricView {
            partitions: Some(v1::PartitionList {
                version: 1,
                max_num_partitions: 15,
                partition_info: active
                    .iter()
                    .map(|&id| v1::Partition {
                        partition_id: id,
                        is_active: true,
                        gpu_info: vec![v1::PartitionGpu::default(); 2],
                    })
                    .collect(),
            }),
            unsupported: None,
            unit: unit.into(),
        }
    }

    struct Node {
        view: Arc<View>,
        port: u16,
        stop: CancellationToken,
        served: tokio::task::JoinHandle<anyhow::Result<()>>,
        dir: TempDir,
    }

    async fn node() -> Node {
        let dir = TempDir::new().unwrap();
        let (view, tcp) = open(dir.path(), 0).await.unwrap();
        let port = tcp.local_addr().unwrap().port();
        let stop = CancellationToken::new();
        let served = tokio::spawn(serve(view.clone(), tcp, stop.clone()));
        Node {
            view,
            port,
            stop,
            served,
            dir,
        }
    }

    /// One Publish call with the client the fabric holder runs.
    async fn publish(node: &Node, token: &str, view: FabricView) -> Result<(), Status> {
        let target = Target::new(&format!("http://127.0.0.1:{}", node.port), token).unwrap();
        match target.publish(view).await {
            Ok(()) => Ok(()),
            Err(PublishError::Status(status)) => Err(status),
            Err(e) => panic!("the view service was not reached: {e}"),
        }
    }

    #[test]
    fn token_is_generated_once_and_rotated_on_request() {
        let dir = TempDir::new().unwrap();
        let first = View::load(dir.path()).unwrap();
        let token = first.token();
        assert!(is_token(&token));
        assert_eq!(
            std::fs::read_to_string(dir.path().join(TOKEN_FILE)).unwrap(),
            token
        );
        let mode = std::os::unix::fs::PermissionsExt::mode(
            &std::fs::metadata(dir.path().join(TOKEN_FILE))
                .unwrap()
                .permissions(),
        );
        assert_eq!(mode & 0o777, 0o600);

        // A restart reads the token back because a running Service VM holds
        // that token.
        let again = View::load(dir.path()).unwrap();
        assert_eq!(again.token(), token);

        // A failed write can leave a temporary file readable by everyone.
        // The token file does not inherit that mode.
        let tmp = dir.path().join("fabric-view.token.tmp");
        std::fs::write(&tmp, "stale").unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644)).unwrap();
        again.rotate_token().unwrap();
        let mode = std::fs::metadata(dir.path().join(TOKEN_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);

        let rotated = again.rotate_token().unwrap();
        assert_ne!(rotated, token);
        assert_eq!(again.token(), rotated);
        assert_eq!(View::load(dir.path()).unwrap().token(), rotated);

        // A file without a valid token is replaced.
        std::fs::write(dir.path().join(TOKEN_FILE), "not a token").unwrap();
        let replaced = View::load(dir.path()).unwrap();
        assert!(is_token(&replaced.token()) && replaced.token() != rotated);
        assert!(!is_token("abc") && !is_token(&"g".repeat(64)));
    }

    #[test]
    fn load_fails_when_the_state_dir_cannot_be_made() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, "").unwrap();
        assert!(View::load(&file.join("state")).is_err());
    }

    #[test]
    fn the_endpoint_is_a_url_for_either_address_family() {
        assert_eq!(
            endpoint("10.0.0.7").unwrap(),
            format!("http://10.0.0.7:{PORT}")
        );
        assert_eq!(
            endpoint("fd00::7\n").unwrap(),
            format!("http://[fd00::7]:{PORT}")
        );
        assert!(endpoint("").is_err());
        assert!(endpoint("node-1").is_err());
    }

    #[tokio::test]
    async fn an_unreachable_endpoint_is_an_error() {
        // The listener is bound and dropped, so the port refuses the
        // connection.
        let closed = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        let target = Target::new(&format!("http://127.0.0.1:{port}"), "t").unwrap();
        let unreachable = target.publish(FabricView::default()).await.unwrap_err();
        assert!(
            matches!(unreachable, PublishError::Transport(_)),
            "{unreachable}"
        );
    }

    #[tokio::test]
    async fn only_the_current_token_publishes() {
        let node = node().await;
        let wrong = publish(&node, "wrong", view(ViewUnit::Partition, &[4])).await;
        assert_eq!(wrong.unwrap_err().code(), Code::Unauthenticated);
        let none = node
            .view
            .publish(&MetadataMap::new(), view(ViewUnit::Partition, &[4]));
        assert_eq!(none.unwrap_err().code(), Code::Unauthenticated);
        assert_eq!(node.view.current(), None);

        let token = node.view.token();
        publish(&node, &token, view(ViewUnit::Partition, &[4]))
            .await
            .unwrap();
        assert_eq!(node.view.current(), Some(view(ViewUnit::Partition, &[4])));
        publish(&node, &token, view(ViewUnit::Gpu, &[2, 3]))
            .await
            .unwrap();
        assert_eq!(node.view.current(), Some(view(ViewUnit::Gpu, &[2, 3])));

        // A rotation deletes the view, and the previous token no longer
        // publishes.
        let rotated = node.view.rotate_token().unwrap();
        assert_eq!(node.view.current(), None);
        let stale = publish(&node, &token, view(ViewUnit::Partition, &[4])).await;
        assert_eq!(stale.unwrap_err().code(), Code::Unauthenticated);
        publish(&node, &rotated, view(ViewUnit::Partition, &[5]))
            .await
            .unwrap();
        assert_eq!(node.view.current(), Some(view(ViewUnit::Partition, &[5])));
        node.stop.cancel();
    }

    #[tokio::test]
    async fn a_restart_reads_the_view_back_and_a_rotation_deletes_it() {
        let node = node().await;
        let token = node.view.token();
        publish(&node, &token, view(ViewUnit::Partition, &[1]))
            .await
            .unwrap();
        let file = node.dir.path().join(VIEW_FILE);
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(json["partitions"]["partitionInfo"][0]["partitionId"], 1);

        // A plugin restart reads the view back.
        let restarted = View::load(node.dir.path()).unwrap();
        assert_eq!(restarted.current(), Some(view(ViewUnit::Partition, &[1])));

        // A rotation deletes the view file, so a restart after it loads no
        // view.
        restarted.rotate_token().unwrap();
        assert_eq!(restarted.current(), None);
        assert!(!file.exists());
        assert_eq!(View::load(node.dir.path()).unwrap().current(), None);

        // A file that does not parse as a view is ignored.
        std::fs::write(&file, "not a view").unwrap();
        assert_eq!(View::load(node.dir.path()).unwrap().current(), None);
        node.stop.cancel();
    }

    /// The request metadata a publisher with `token` sends.
    fn metadata(token: &str) -> MetadataMap {
        let mut metadata = MetadataMap::new();
        metadata.insert(TOKEN_METADATA_KEY, token.parse().unwrap());
        metadata
    }

    #[tokio::test]
    async fn a_publish_accepted_before_a_rotation_does_not_store_its_view() {
        let dir = TempDir::new().unwrap();
        let state = View::load(dir.path()).unwrap();
        let previous = metadata(&state.token());
        state.rotate_token().unwrap();
        let stale = state.publish(&previous, view(ViewUnit::Partition, &[4]));
        assert_eq!(stale.unwrap_err().code(), Code::Unauthenticated);
        assert_eq!(state.current(), None);
        assert!(!dir.path().join(VIEW_FILE).exists());
    }

    #[tokio::test]
    async fn a_view_with_an_unknown_unit_is_rejected_and_not_stored() {
        let node = node().await;
        let token = node.view.token();
        let kept = view(ViewUnit::Gpu, &[1]);
        publish(&node, &token, kept.clone()).await.unwrap();
        let file = node.dir.path().join(VIEW_FILE);
        let on_disk = std::fs::read(&file).unwrap();

        let mut unknown = view(ViewUnit::Partition, &[2]);
        unknown.unit = 7;
        let rejected = publish(&node, &token, unknown).await.unwrap_err();
        assert_eq!(rejected.code(), Code::InvalidArgument);
        assert_eq!(node.view.current(), Some(kept));
        assert_eq!(std::fs::read(&file).unwrap(), on_disk);
        node.stop.cancel();
    }

    #[tokio::test]
    async fn a_failed_view_write_rejects_the_call_and_keeps_the_last_view() {
        let node = node().await;
        let token = node.view.token();
        let kept = view(ViewUnit::Partition, &[1]);
        publish(&node, &token, kept.clone()).await.unwrap();
        // A directory at the temporary name makes the write fail.
        std::fs::create_dir(node.dir.path().join("fabric-view.json.tmp")).unwrap();
        let rejected = publish(&node, &token, view(ViewUnit::Partition, &[2]))
            .await
            .unwrap_err();
        assert_eq!(rejected.code(), Code::Unavailable);
        assert_eq!(node.view.current(), Some(kept.clone()));
        assert_eq!(View::load(node.dir.path()).unwrap().current(), Some(kept));
        node.stop.cancel();
    }

    #[tokio::test]
    async fn a_failed_rotation_keeps_the_previous_token() {
        let node = node().await;
        let token = node.view.token();
        let kept = view(ViewUnit::Partition, &[1]);
        publish(&node, &token, kept.clone()).await.unwrap();
        let file = node.dir.path().join(VIEW_FILE);

        // The view file cannot be removed, so the token and the view stay
        // unchanged in memory and on disk.
        let json = std::fs::read(&file).unwrap();
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        assert!(node.view.rotate_token().is_err());
        assert_eq!(node.view.token(), token);
        assert_eq!(node.view.current(), Some(kept));
        std::fs::remove_dir(&file).unwrap();
        std::fs::write(&file, json).unwrap();

        // The token cannot be written.  The view is already deleted in memory
        // and on disk, and the previous token still publishes.
        let tmp = node.dir.path().join("fabric-view.token.tmp");
        std::fs::create_dir(&tmp).unwrap();
        assert!(node.view.rotate_token().is_err());
        assert_eq!(node.view.token(), token);
        assert_eq!(node.view.current(), None);
        assert!(!file.exists());
        assert_eq!(View::load(node.dir.path()).unwrap().token(), token);

        // The retry rotates.
        std::fs::remove_dir(&tmp).unwrap();
        assert_ne!(node.view.rotate_token().unwrap(), token);
        node.stop.cancel();
    }

    #[test]
    fn load_fails_on_a_state_file_it_cannot_read() {
        for name in [TOKEN_FILE, VIEW_FILE] {
            let dir = TempDir::new().unwrap();
            std::fs::create_dir(dir.path().join(name)).unwrap();
            assert!(View::load(dir.path()).is_err(), "{name}");
        }
    }

    #[tokio::test]
    async fn the_wildcard_listener_accepts_ipv4_and_ipv6() {
        let tcp = bind(0).await.unwrap();
        let addr = tcp.local_addr().unwrap();
        tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, addr.port()))
            .await
            .unwrap();
        tcp.accept().await.unwrap();
        // A host without IPv6 binds the IPv4 wildcard, which does not accept
        // ::1.
        if addr.is_ipv6() {
            tokio::net::TcpStream::connect((Ipv6Addr::LOCALHOST, addr.port()))
                .await
                .unwrap();
            tcp.accept().await.unwrap();
        }
    }

    #[tokio::test]
    async fn an_unbindable_first_address_falls_back_to_the_second() {
        // TEST-NET-1 is never a local address, so the first bind fails.
        let tcp = bind_first(
            "192.0.2.1:0".parse().unwrap(),
            (Ipv4Addr::LOCALHOST, 0).into(),
        )
        .await
        .unwrap();
        assert!(tcp.local_addr().unwrap().ip().is_loopback());
    }

    #[tokio::test]
    async fn open_fails_on_a_taken_port() {
        let taken = bind(0).await.unwrap();
        let dir = TempDir::new().unwrap();
        let port = taken.local_addr().unwrap().port();
        assert!(open(dir.path(), port).await.is_err());
    }

    #[tokio::test]
    async fn shutdown_ends_the_service() {
        let node = node().await;
        node.stop.cancel();
        tokio::time::timeout(Duration::from_secs(2), node.served)
            .await
            .expect("the service did not stop after the shutdown")
            .unwrap()
            .unwrap();
    }
}
