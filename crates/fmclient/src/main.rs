// SPDX-License-Identifier: Apache-2.0
// Copyright (c) NVIDIA CORPORATION

// Every unsafe block states the fact that makes it sound, because no tool
// checks these blocks: CI has no miri job and no libnvfm.
#![deny(clippy::undocumented_unsafe_blocks)]

mod args;
mod ffi;
mod fm;
mod layout;
mod types;

use std::error::Error;
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use kata_fabric_api as fabric;
use kata_fabric_api::grpc::Target;

use args::{Cli, Operation, OutputFormat};
use fm::{FmAddress, FmConnection, FmLib};

/// libnvfm writes log lines to descriptor 1 when it connects, and
/// __FMLIB_LOG_LEVEL does not turn them off.  They would make the output of
/// `-o json` invalid JSON.  After this call descriptor 1 is a copy of
/// `stderr`, and the returned file is the original stdout, which takes the
/// output of this program.  The call must run before the library is
/// initialized and before any other thread exists.
///
/// std duplicates with F_DUPFD_CLOEXEC at or above descriptor 3.  Without
/// that floor and with stderr closed, the copy could be descriptor 2, and
/// dup2 would then set descriptor 1 to the original output again.  With the
/// floor, dup2 fails instead.  The floor is the behavior of std and not a
/// documented guarantee, so check it when the toolchain changes.
fn claim_stdout(stdout: BorrowedFd<'_>, stderr: BorrowedFd<'_>) -> std::io::Result<File> {
    let saved = stdout.try_clone_to_owned()?;
    // SAFETY: dup2 on two descriptors the caller holds open, which changes
    // no memory.
    if unsafe { libc::dup2(stderr.as_raw_fd(), stdout.as_raw_fd()) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(File::from(saved))
}

fn output<T: types::Render>(
    out: &mut impl Write,
    value: &T,
    format: &OutputFormat,
) -> std::io::Result<()> {
    match format {
        OutputFormat::Json => writeln!(
            out,
            "{}",
            serde_json::to_string_pretty(value).expect("serialization cannot fail")
        ),
        OutputFormat::Table => out.write_all(value.table().as_bytes()),
    }
}

/// `endpoint` and `token` are the values of [`fabric::ENDPOINT_ENV`] and
/// [`fabric::TOKEN_ENV`].  They are checked before Fabric Manager is
/// contacted, because an error after a partition change would leave the
/// plugin with the previous view.
fn run(
    cli: &Cli,
    lib: &FmLib,
    endpoint: Option<String>,
    token: Option<String>,
    out: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let target = args::publish_target(cli.publishes(), endpoint, token)?;

    let address = match &cli.unix_socket {
        Some(path) => FmAddress::Unix(path),
        None => FmAddress::Tcp(&cli.hostname),
    };
    let conn = FmConnection::connect(lib, address, Duration::from_secs(cli.timeout))?;

    match cli.operation() {
        Some(Operation::List) => output(out, &conn.list_partitions()?, &cli.output)?,
        Some(Operation::ListUnsupported) => {
            output(out, &conn.list_unsupported_partitions()?, &cli.output)?
        }
        Some(Operation::NvlinkFailed) => {
            output(out, &conn.get_nvlink_failed_devices()?, &cli.output)?
        }
        Some(Operation::Activate(id)) => conn.activate_partition(id)?,
        Some(Operation::Deactivate(id)) => conn.deactivate_partition(id)?,
        Some(Operation::ActivateWithVfs(id, vfs)) => conn.activate_partition_with_vfs(id, vfs)?,
        Some(Operation::SetActivated(ids)) => conn.set_activated_partitions(&ids)?,
        Some(Operation::ActivateLayout(layout)) => layout.activate(&conn)?,
        // --publish alone.
        None => {}
    }

    if let Some(target) = target {
        publish_view(&conn, &target, cli.unit)?;
    }
    Ok(())
}

/// A publish that fails after a partition change exits non-zero: Fabric
/// Manager holds the change, but the plugin still advertises the previous
/// view.
fn publish_view(
    conn: &FmConnection<'_>,
    target: &Target,
    unit: fabric::ViewUnit,
) -> Result<(), Box<dyn Error>> {
    let view = conn.fabric_view(unit)?;
    let line = format!("published to {}: {view}", target.endpoint());
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(target.publish(view))
        .map_err(|e| format!("publish to {}: {e}", target.endpoint()))?;
    eprintln!("fmclient: {line}");
    Ok(())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let endpoint = std::env::var(fabric::ENDPOINT_ENV).ok();
    let token = std::env::var(fabric::TOKEN_ENV).ok();
    let result = claim_stdout(std::io::stdout().as_fd(), std::io::stderr().as_fd())
        .map_err(|e| -> Box<dyn Error> { format!("cannot keep stdout for output: {e}").into() })
        .and_then(|mut out| {
            let lib = FmLib::init()?;
            run(&cli, &lib, endpoint, token, &mut out)
        });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::cell::Cell;
    use std::io::Read;
    use std::os::raw::c_uint;
    use std::sync::{Arc, Mutex};

    use kata_fabric_api::grpc::{check_token, FabricViewService, FabricViewServiceServer};
    use kata_fabric_api::v1::{FabricView, PublishResponse};
    use kata_fabric_api::ViewUnit;
    use tokio::sync::oneshot;
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::{Request, Response, Status};

    const TOKEN: &str = "s3cret";

    #[test]
    fn library_output_on_stdout_does_not_reach_the_programs_output() {
        let (mut out, stdout) = std::io::pipe().unwrap();
        let (mut err, stderr) = std::io::pipe().unwrap();
        let mut saved = claim_stdout(stdout.as_fd(), stderr.as_fd()).unwrap();
        // The library writes to descriptor 1, which here is `stdout`.
        (&stdout).write_all(b"log").unwrap();
        saved.write_all(b"json").unwrap();
        // Each pipe reaches its end only after every writer is closed.
        drop((stdout, stderr, saved));
        let (mut program, mut library) = (String::new(), String::new());
        out.read_to_string(&mut program).unwrap();
        err.read_to_string(&mut library).unwrap();
        assert_eq!((program.as_str(), library.as_str()), ("json", "log"));
    }

    /// A stand-in of the plugin: it keeps every view published with
    /// [`TOKEN`].
    #[derive(Clone, Default)]
    struct Plugin {
        views: Arc<Mutex<Vec<FabricView>>>,
    }

    #[tonic::async_trait]
    impl FabricViewService for Plugin {
        async fn publish(
            &self,
            request: Request<FabricView>,
        ) -> Result<Response<PublishResponse>, Status> {
            check_token(request.metadata(), TOKEN)?;
            self.views.lock().unwrap().push(request.into_inner());
            Ok(Response::new(PublishResponse {}))
        }
    }

    /// The plugin stand-in on a loopback port.  `run` blocks its thread, so
    /// the server has a thread of its own, which stops when this is dropped.
    struct Served {
        endpoint: String,
        _stop: oneshot::Sender<()>,
    }

    fn serve(plugin: Plugin) -> Served {
        let (stop, stopped) = oneshot::channel();
        let (bound, port) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let tcp = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                        .await
                        .unwrap();
                    bound.send(tcp.local_addr().unwrap().port()).unwrap();
                    tonic::transport::Server::builder()
                        .add_service(FabricViewServiceServer::new(plugin))
                        .serve_with_incoming_shutdown(TcpListenerStream::new(tcp), async {
                            let _ = stopped.await;
                        })
                        .await
                        .unwrap();
                });
        });
        Served {
            endpoint: format!("http://127.0.0.1:{}", port.recv().unwrap()),
            _stop: stop,
        }
    }

    thread_local! {
        /// The partition id the stub of this thread activated, and the
        /// number of connects it received.
        static ACTIVATED: Cell<Option<u32>> = const { Cell::new(None) };
        static CONNECTS: Cell<u32> = const { Cell::new(0) };
    }

    extern "C" fn activates(_: ffi::FmHandle, id: c_uint) -> ffi::FmReturn {
        ACTIVATED.set(Some(id));
        ffi::FM_ST_SUCCESS
    }

    extern "C" fn counts_connects(
        _: *mut ffi::FmConnectParams,
        _: *mut ffi::FmHandle,
    ) -> ffi::FmReturn {
        CONNECTS.set(CONNECTS.get() + 1);
        ffi::FM_ST_SUCCESS
    }

    extern "C" fn partition_three_active(
        _: ffi::FmHandle,
        list: *mut ffi::FmFabricPartitionList,
    ) -> ffi::FmReturn {
        // SAFETY: list_partitions passes a pointer to its live list.
        let list = unsafe { &mut *list };
        list.num_partitions = 1;
        list.partition_info[0].partition_id = 3;
        list.partition_info[0].is_active = 1;
        ffi::FM_ST_SUCCESS
    }

    /// The SDK of one node with partition 3 active.
    fn sdk() -> FmLib {
        let mut api = ffi::Api::stub();
        api.fm_connect = counts_connects;
        api.fm_activate_fabric_partition = activates;
        api.fm_get_supported_fabric_partitions = partition_three_active;
        FmLib::with_api(api)
    }

    /// `run` with the environment `endpoint` and `token`, as the output of
    /// the program or its error.
    fn run_with(args: &[&str], endpoint: Option<&str>, token: &str) -> Result<String, String> {
        let cli = Cli::try_parse_from(std::iter::once(&"fmclient").chain(args)).unwrap();
        let mut out = Vec::new();
        run(
            &cli,
            &sdk(),
            endpoint.map(str::to_owned),
            Some(token.to_owned()),
            &mut out,
        )
        .map(|()| String::from_utf8(out).unwrap())
        .map_err(|e| e.to_string())
    }

    fn active_ids(view: &FabricView) -> Vec<u32> {
        view.partitions
            .as_ref()
            .unwrap()
            .partition_info
            .iter()
            .filter(|p| p.is_active)
            .map(|p| p.partition_id)
            .collect()
    }

    #[test]
    fn a_change_with_an_endpoint_publishes_the_view() {
        let plugin = Plugin::default();
        let served = serve(plugin.clone());
        assert_eq!(
            run_with(&["-a", "3"], Some(&served.endpoint), TOKEN),
            Ok(String::new())
        );
        assert_eq!(ACTIVATED.get(), Some(3));
        let views = plugin.views.lock().unwrap();
        assert_eq!(views.len(), 1);
        assert_eq!(active_ids(&views[0]), [3]);
        assert_eq!(views[0].unit(), ViewUnit::Partition);
    }

    #[test]
    fn publish_alone_resends_the_view_with_the_unit() {
        let plugin = Plugin::default();
        let served = serve(plugin.clone());
        let published = run_with(
            &["--publish", "--unit", "gpu"],
            Some(&served.endpoint),
            TOKEN,
        );
        assert_eq!(published, Ok(String::new()));
        assert_eq!(ACTIVATED.get(), None);
        let views = plugin.views.lock().unwrap();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].unit(), ViewUnit::Gpu);
    }

    #[test]
    fn a_list_with_an_endpoint_publishes_nothing() {
        let plugin = Plugin::default();
        let served = serve(plugin.clone());
        let json = run_with(&["-l", "-o", "json"], Some(&served.endpoint), TOKEN).unwrap();
        let list: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(list["partitionInfo"][0]["partitionId"], 3);
        assert!(plugin.views.lock().unwrap().is_empty());
    }

    #[test]
    fn a_publish_that_fails_after_a_change_is_an_error() {
        // The listener is bound and dropped, so the port refuses the
        // connection.
        let closed = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let endpoint = format!("http://127.0.0.1:{}", closed.local_addr().unwrap().port());
        drop(closed);
        let failed = run_with(&["-a", "3"], Some(&endpoint), TOKEN).unwrap_err();
        assert!(
            failed.starts_with(&format!("publish to {endpoint}/: endpoint: ")),
            "{failed}"
        );
        assert_eq!(ACTIVATED.get(), Some(3));
    }

    #[test]
    fn a_token_the_plugin_rejects_is_its_status() {
        let plugin = Plugin::default();
        let served = serve(plugin.clone());
        let refused = run_with(&["--publish"], Some(&served.endpoint), "wrong").unwrap_err();
        assert!(refused.contains("fabric view token wrong"), "{refused}");
        assert!(plugin.views.lock().unwrap().is_empty());
    }

    #[test]
    fn a_malformed_endpoint_is_refused_before_fabric_manager_is_contacted() {
        let refused = run_with(&["-a", "3"], Some("unix:///run/view.sock"), TOKEN).unwrap_err();
        assert!(
            refused.starts_with("publish to unix:///run/view.sock: endpoint: "),
            "{refused}"
        );
        assert_eq!(CONNECTS.get(), 0);
        assert_eq!(ACTIVATED.get(), None);
        let no_endpoint = run_with(&["--publish"], None, TOKEN).unwrap_err();
        assert_eq!(no_endpoint, "no endpoint: set KATA_FABRIC_VIEW_ENDPOINT");
        assert_eq!(CONNECTS.get(), 0);
    }
}
