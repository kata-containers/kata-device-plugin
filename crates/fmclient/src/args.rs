// SPDX-License-Identifier: Apache-2.0
// Copyright (c) NVIDIA CORPORATION

//! The command line, and the decision whether and where to publish.
//!
//! Everything here is checked before Fabric Manager is contacted.  A command
//! with a malformed argument, endpoint or token must not change the
//! partitions and then fail to publish the result.

use clap::{ArgGroup, Parser, ValueEnum};
use kata_fabric_api as fabric;
use kata_fabric_api::grpc::Target;

use crate::ffi;
use crate::fm::{PartitionIds, VfList};
use crate::layout::Layout;

#[derive(Clone, ValueEnum)]
pub enum OutputFormat {
    Table,
    Json,
}

const DEFAULT_HOST: &str = "127.0.0.1";

// "operation" allows one Fabric Manager operation per command, and "action"
// requires an operation or --publish.  --publish is in "action" only, so it
// is valid alone and with an operation.
#[derive(Parser)]
#[command(
    version,
    about = "NVIDIA Fabric Manager client",
    arg_required_else_help = true,
    group(ArgGroup::new("operation").multiple(false)),
    group(ArgGroup::new("action").multiple(true).required(true))
)]
pub struct Cli {
    /// List supported fabric partitions
    #[arg(short = 'l', groups = ["operation", "action"])]
    list: bool,

    /// Activate a fabric partition
    #[arg(short = 'a', value_name = "ID", groups = ["operation", "action"])]
    activate: Option<u32>,

    /// Deactivate a fabric partition
    #[arg(short = 'd', value_name = "ID", groups = ["operation", "action"])]
    deactivate: Option<u32>,

    /// Hostname or IP address of Fabric Manager.
    ///
    /// Requires FM_CMD_BIND_INTERFACE=<IP> in Fabric Manager configuration.
    #[arg(short = 'i', long, value_name = "HOST", default_value = DEFAULT_HOST)]
    pub hostname: String,

    /// Unix domain socket path of Fabric Manager.
    ///
    /// Overrides --hostname when specified.
    /// Requires FM_CMD_UNIX_SOCKET_PATH=<path> in Fabric Manager configuration.
    #[arg(short = 's', long = "unix-domain-socket", value_name = "PATH")]
    pub unix_socket: Option<String>,

    /// Query all NVLink failed devices
    #[arg(short = 'g', long = "get-nvlink-failed-devices", groups = ["operation", "action"])]
    nvlink_failed: bool,

    /// List unsupported fabric partitions
    #[arg(short = 'u', long = "list-unsupported-partitions", groups = ["operation", "action"])]
    list_unsupported: bool,

    /// Activate a partition with its SR-IOV VFs, as ID=DDDD:BB:DD.F,...
    ///
    /// Host PCI addresses of the Virtual Functions passed through to the guest
    /// VMs, in the order of the physical GPUs in the partition.
    /// Requires FABRIC_MODE=2 in Fabric Manager configuration.
    #[arg(
        long = "activate-with-vfs",
        value_name = "ID=BDFs",
        value_parser = parse_activate_with_vfs,
        groups = ["operation", "action"]
    )]
    activate_with_vfs: Option<(u32, VfList)>,

    /// Set activated partition list (comma-separated).
    ///
    /// Used for Fabric Manager resiliency restart mode.
    /// Requires FABRIC_MODE_RESTART=1 in Fabric Manager configuration.
    #[arg(
        short = 'p',
        long = "set-activated-list",
        value_name = "IDS",
        value_parser = parse_partition_ids,
        groups = ["operation", "action"]
    )]
    set_activated: Option<PartitionIds>,

    /// Activate a compatible eight-GPU partition layout at Service VM startup.
    #[arg(
        long,
        value_name = "WIDTHS",
        value_parser = crate::layout::parse,
        groups = ["operation", "action"],
        requires = "publish"
    )]
    activate_layout: Option<Layout>,

    /// Publish the partition view to kata-device-plugin.
    ///
    /// Every command that changes partitions publishes the result when the
    /// endpoint is set. Alone, this resends the current view. With such a
    /// command, a missing endpoint is an error before the change. Endpoint
    /// and token are KATA_FABRIC_VIEW_ENDPOINT and KATA_FABRIC_VIEW_TOKEN.
    /// The plugin sets both in the container that receives the fabric.
    #[arg(long, group = "action")]
    pub publish: bool,

    /// The unit the plugin advertises: partition or gpu.
    ///
    /// One device per active partition, or one device per GPU of the active
    /// partitions.
    #[arg(long, value_name = "UNIT", default_value = "partition", value_parser = parse_unit)]
    pub unit: fabric::ViewUnit,

    /// Output format
    #[arg(short = 'o', long, value_name = "FMT", default_value = "table")]
    pub output: OutputFormat,

    /// Timeout in seconds to wait for Fabric Manager to become available
    #[arg(short = 't', long, value_name = "SECS", default_value = "30")]
    pub timeout: u64,
}

/// The one Fabric Manager operation of a command.
#[derive(Debug, PartialEq, Eq)]
pub enum Operation {
    List,
    ListUnsupported,
    NvlinkFailed,
    Activate(u32),
    Deactivate(u32),
    ActivateWithVfs(u32, VfList),
    SetActivated(PartitionIds),
    ActivateLayout(Layout),
}

impl Operation {
    /// A command that changes the partitions publishes the result.
    pub fn changes_partitions(&self) -> bool {
        match self {
            Self::List | Self::ListUnsupported | Self::NvlinkFailed => false,
            Self::Activate(_)
            | Self::Deactivate(_)
            | Self::ActivateWithVfs(..)
            | Self::SetActivated(_)
            | Self::ActivateLayout(_) => true,
        }
    }
}

/// Whether a command publishes the view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Publish {
    /// A command that changes no partition and has no --publish.
    Never,
    /// A command that changes the partitions.  The plugin keeps the last
    /// published view, so the result is published when the endpoint is set.
    WhenConfigured,
    /// --publish.  A missing endpoint is an error.
    Required,
}

impl Cli {
    pub fn publishes(&self) -> Publish {
        let changes = self.operation().is_some_and(|op| op.changes_partitions());
        match (self.publish, changes) {
            (true, _) => Publish::Required,
            (false, true) => Publish::WhenConfigured,
            (false, false) => Publish::Never,
        }
    }

    /// `None` for --publish alone.  The "operation" group allows at most
    /// one of these arguments, so the order of the checks has no effect.
    pub fn operation(&self) -> Option<Operation> {
        if self.list {
            Some(Operation::List)
        } else if self.list_unsupported {
            Some(Operation::ListUnsupported)
        } else if self.nvlink_failed {
            Some(Operation::NvlinkFailed)
        } else if let Some(id) = self.activate {
            Some(Operation::Activate(id))
        } else if let Some(id) = self.deactivate {
            Some(Operation::Deactivate(id))
        } else if let Some((id, vfs)) = &self.activate_with_vfs {
            Some(Operation::ActivateWithVfs(*id, vfs.clone()))
        } else if let Some(layout) = self.activate_layout {
            Some(Operation::ActivateLayout(layout))
        } else {
            self.set_activated.clone().map(Operation::SetActivated)
        }
    }
}

fn parse_unit(word: &str) -> Result<fabric::ViewUnit, String> {
    fabric::ViewUnit::from_word(word)
        .ok_or_else(|| format!("--unit must be partition or gpu, got {word:?}"))
}

fn parse_partition_ids(input: &str) -> Result<PartitionIds, String> {
    let ids = input
        .split(',')
        .map(|s| {
            s.trim()
                .parse::<u32>()
                .map_err(|_| format!("invalid partition id: {s}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    PartitionIds::new(ids)
}

/// `DDDD:BB:DD.F` in hexadecimal, as Linux names a PCI function.  The bounds
/// are those of this form: a 16-bit domain, an 8-bit bus, a 5-bit device and
/// a 3-bit function.  The SDK's struct allows a 32-bit domain and an 8-bit
/// ARI function, which this form does not express.
fn parse_bdf(bdf: &str) -> Result<ffi::FmPciDevice, String> {
    let fields = bdf
        .split_once(':')
        .and_then(|(domain, rest)| Some((domain, rest.split_once(':')?)))
        .and_then(|(domain, (bus, rest))| Some((domain, bus, rest.split_once('.')?)));
    let Some((domain, bus, (device, function))) = fields else {
        return Err(format!("invalid BDF format: {bdf} (expected DDDD:BB:DD.F)"));
    };
    let field = |name: &str, text: &str, max: u16| match u16::from_str_radix(text, 16) {
        Ok(value) if value <= max => Ok(u32::from(value)),
        _ => Err(format!("invalid {name} in BDF: {bdf}")),
    };
    Ok(ffi::FmPciDevice {
        domain: field("domain", domain, u16::MAX)?,
        bus: field("bus", bus, 0xff)?,
        device: field("device", device, 0x1f)?,
        function: field("function", function, 7)?,
    })
}

fn parse_activate_with_vfs(input: &str) -> Result<(u32, VfList), String> {
    let (id_str, bdfs_str) = input
        .split_once('=')
        .ok_or_else(|| format!("expected PARTITION_ID=BDF,BDF,...  got: {input}"))?;
    let partition_id = id_str
        .trim()
        .parse::<u32>()
        .map_err(|_| format!("invalid partition id: {id_str}"))?;
    let vfs = bdfs_str
        .split(',')
        .map(|s| parse_bdf(s.trim()))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((partition_id, VfList::new(vfs)?))
}

/// Where to publish, or `None` when this command publishes nothing.
///
/// `endpoint` and `token` are the values of [`fabric::ENDPOINT_ENV`] and
/// [`fabric::TOKEN_ENV`].  An endpoint without a token is an error because
/// the plugin rejects a call without the token.
pub fn publish_target(
    publish: Publish,
    endpoint: Option<String>,
    token: Option<String>,
) -> Result<Option<Target>, String> {
    let endpoint = match (publish, endpoint.filter(|endpoint| !endpoint.is_empty())) {
        (Publish::Never, _) | (Publish::WhenConfigured, None) => return Ok(None),
        (Publish::Required, None) => {
            return Err(format!("no endpoint: set {}", fabric::ENDPOINT_ENV))
        }
        (_, Some(endpoint)) => endpoint,
    };
    let token = token
        .filter(|token| !token.is_empty())
        .ok_or_else(|| format!("no token: set {}", fabric::TOKEN_ENV))?;
    Target::new(&endpoint, &token)
        .map(Some)
        .map_err(|e| format!("publish to {endpoint}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once(&"fmclient").chain(args))
    }

    fn operation(args: &[&str]) -> Option<Operation> {
        parse(args).unwrap().operation()
    }

    fn vf(domain: u32, bus: u32, device: u32, function: u32) -> ffi::FmPciDevice {
        ffi::FmPciDevice {
            domain,
            bus,
            device,
            function,
        }
    }

    #[test]
    fn each_flag_is_one_operation() {
        assert_eq!(operation(&["-l"]), Some(Operation::List));
        assert_eq!(operation(&["-u"]), Some(Operation::ListUnsupported));
        assert_eq!(operation(&["-g"]), Some(Operation::NvlinkFailed));
        assert_eq!(operation(&["-a", "3"]), Some(Operation::Activate(3)));
        assert_eq!(operation(&["-d", "4"]), Some(Operation::Deactivate(4)));
        assert_eq!(
            operation(&["--activate-with-vfs", "2=0000:1a:00.4"]),
            Some(Operation::ActivateWithVfs(
                2,
                VfList::new(vec![vf(0, 0x1a, 0, 4)]).unwrap()
            ))
        );
        assert_eq!(
            operation(&["-p", "3,1,3"]),
            Some(Operation::SetActivated(PartitionIds::new([1, 3]).unwrap()))
        );
        assert_eq!(operation(&["--publish"]), None);
        assert_eq!(
            operation(&["-a", "3", "--publish"]),
            Some(Operation::Activate(3))
        );
    }

    #[test]
    fn a_second_operation_is_refused_and_not_dropped() {
        assert!(parse(&["-a", "1", "-d", "2"]).is_err());
        assert!(parse(&["-l", "-a", "3"]).is_err());
        assert!(parse(&["-l", "-u"]).is_err());
        assert!(parse(&["-p", "1", "--activate-with-vfs", "2=0000:1a:00.4"]).is_err());
    }

    #[test]
    fn a_layout_requires_explicit_publishing_and_excludes_other_operations() {
        let args = ["--activate-layout", "4,2,2", "--publish"];
        let cli = parse(&args).unwrap();
        assert_eq!(
            cli.operation(),
            Some(Operation::ActivateLayout(Layout(&[4, 2, 2])))
        );
        assert_eq!(cli.publishes(), Publish::Required);
        assert!(parse(&args[..2]).is_err());
        assert!(parse(&["--activate-layout", "8,8", "--publish"]).is_err());
        assert!(parse(&["--activate-layout", "8", "--publish", "-l"]).is_err());
    }

    #[test]
    fn a_command_without_an_operation_is_refused() {
        assert!(parse(&[]).is_err());
        assert!(parse(&["-o", "json"]).is_err());
        assert!(parse(&["-t", "5", "--unit", "gpu"]).is_err());
    }

    #[test]
    fn a_malformed_argument_is_refused_by_the_parser() {
        assert!(parse(&["-p", "1,x"]).is_err());
        assert!(parse(&["--activate-with-vfs", "2=0000:fff:99.9"]).is_err());
        assert!(parse(&["-a", "3", "--unit", "tray"]).is_err());
        assert!(parse(&["-l", "-o", "yaml"]).is_err());
    }

    #[test]
    fn only_a_change_of_partitions_publishes_by_itself() {
        for args in [&["-l"][..], &["-u"], &["-g"]] {
            assert_eq!(parse(args).unwrap().publishes(), Publish::Never, "{args:?}");
        }
        for args in [
            &["-a", "1"][..],
            &["-d", "1"],
            &["-p", "1"],
            &["--activate-with-vfs", "2=0000:1a:00.4"],
        ] {
            assert_eq!(
                parse(args).unwrap().publishes(),
                Publish::WhenConfigured,
                "{args:?}"
            );
        }
        for args in [
            &["--publish"][..],
            &["-a", "1", "--publish"],
            &["-l", "--publish"],
        ] {
            assert_eq!(
                parse(args).unwrap().publishes(),
                Publish::Required,
                "{args:?}"
            );
        }
    }

    #[test]
    fn partition_ids_are_distinct_sorted_and_bounded() {
        assert_eq!(
            parse_partition_ids("3, 1,3"),
            Ok(PartitionIds::new([1, 3]).unwrap())
        );
        assert!(parse_partition_ids("1,x").is_err());
        let many: Vec<String> = (0..=ffi::FM_MAX_FABRIC_PARTITIONS as u32)
            .map(|id| id.to_string())
            .collect();
        assert!(parse_partition_ids(&many.join(",")).is_err());
        assert!(parse_partition_ids(&many[1..].join(",")).is_ok());
    }

    #[test]
    fn the_unit_word_is_checked_by_the_parser() {
        assert_eq!(parse_unit("gpu"), Ok(fabric::ViewUnit::Gpu));
        assert_eq!(parse_unit("partition"), Ok(fabric::ViewUnit::Partition));
        assert!(parse_unit("tray").is_err());
        let cli = parse(&["-l"]).unwrap();
        assert_eq!(cli.unit, fabric::ViewUnit::Partition);
        assert_eq!(cli.hostname, DEFAULT_HOST);
        assert_eq!(cli.timeout, 30);
    }

    #[test]
    fn vfs_are_hexadecimal_pci_addresses_in_range() {
        assert_eq!(
            parse_activate_with_vfs("2=0000:1a:00.4, 0001:ff:1f.7"),
            Ok((
                2,
                VfList::new(vec![vf(0, 0x1a, 0, 4), vf(1, 0xff, 0x1f, 7)]).unwrap()
            ))
        );
        let bdfs = |n: usize| format!("2={}", vec!["0000:1a:00.4"; n].join(","));
        assert!(parse_activate_with_vfs(&bdfs(ffi::FM_MAX_NUM_GPUS)).is_ok());
        assert_eq!(
            parse_activate_with_vfs(&bdfs(ffi::FM_MAX_NUM_GPUS + 1)),
            Err("at most 16 VFs, got 17".to_owned())
        );
        for refused in [
            "0000:1a:00.4",
            "x=0000:1a:00.4",
            "2=1a:00.4",
            "2=0000:1a:00",
            "2=0000:1a:00.4,",
            "2=10000:1a:00.4",
            "2=0000:100:00.4",
            "2=0000:1a:20.4",
            "2=0000:1a:00.8",
            "2=0000:1a:0g.4",
        ] {
            assert!(parse_activate_with_vfs(refused).is_err(), "{refused}");
        }
    }

    const ENDPOINT: &str = "http://10.0.0.7:9877";

    fn target(
        publish: Publish,
        endpoint: Option<&str>,
        token: Option<&str>,
    ) -> Result<Option<String>, String> {
        let target = publish_target(
            publish,
            endpoint.map(str::to_owned),
            token.map(str::to_owned),
        )?;
        Ok(target.map(|target| target.endpoint().to_string()))
    }

    #[test]
    fn a_change_with_an_endpoint_publishes() {
        let published = Ok(Some(format!("{ENDPOINT}/")));
        assert_eq!(
            target(Publish::WhenConfigured, Some(ENDPOINT), Some("t")),
            published
        );
        assert_eq!(
            target(Publish::Required, Some(ENDPOINT), Some("t")),
            published
        );
    }

    #[test]
    fn a_change_without_an_endpoint_publishes_nothing() {
        assert_eq!(target(Publish::WhenConfigured, None, Some("t")), Ok(None));
        assert_eq!(
            target(Publish::WhenConfigured, Some(""), Some("t")),
            Ok(None)
        );
    }

    #[test]
    fn a_command_that_changes_nothing_publishes_nothing() {
        assert_eq!(target(Publish::Never, Some(ENDPOINT), Some("t")), Ok(None));
        // A list command does not need the token.
        assert_eq!(target(Publish::Never, Some(ENDPOINT), None), Ok(None));
    }

    #[test]
    fn publish_without_an_endpoint_is_an_error() {
        let refused = Err("no endpoint: set KATA_FABRIC_VIEW_ENDPOINT".to_owned());
        assert_eq!(target(Publish::Required, None, Some("t")), refused);
        assert_eq!(target(Publish::Required, Some(""), Some("t")), refused);
    }

    #[test]
    fn an_endpoint_without_a_usable_token_is_an_error() {
        let refused = Err("no token: set KATA_FABRIC_VIEW_TOKEN".to_owned());
        assert_eq!(
            target(Publish::WhenConfigured, Some(ENDPOINT), None),
            refused
        );
        assert_eq!(target(Publish::Required, Some(ENDPOINT), Some("")), refused);
        let malformed =
            target(Publish::WhenConfigured, Some(ENDPOINT), Some("line\nbreak")).unwrap_err();
        assert!(malformed.contains("token: "), "{malformed}");
    }

    #[test]
    fn an_endpoint_that_is_not_http_host_port_is_an_error() {
        for endpoint in [
            "http://10.0.0.7:98 77",
            "unix:///run/kata-device-plugin/view.sock",
            "10.0.0.7:9877",
            "http://10.0.0.7:9877/view",
        ] {
            let malformed = target(Publish::WhenConfigured, Some(endpoint), Some("t")).unwrap_err();
            assert!(
                malformed.starts_with(&format!("publish to {endpoint}: endpoint: ")),
                "{malformed}"
            );
        }
    }
}
