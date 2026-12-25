use std::collections::BTreeMap;
use std::path::Path;

use crate::partition;

use kata_fabric_api::v1::FabricView;
use kata_fabric_api::ViewUnit;
use pcilibs_rs::platform::Topology;
pub use pcilibs_rs::{IommufdDev, Sysfs, IOMMUFD_VFIO_DIR as VFIO_DIR, SYSFS as SYSFS_ROOT};

/// One advertised device, which the kubelet schedules as one unit and the
/// shim injects as one CDI device.  Its extent is one PCI device, the whole
/// NVSwitch fabric of the node, or one Fabric Manager partition.  Functions
/// are never advertised separately, because no consumer can use one
/// function without its siblings.
#[derive(Debug, Clone)]
pub struct Device {
    /// The bound functions.  A PCI device and the fabric have them in PCI
    /// address order, a partition in the member order of Fabric Manager.
    pub functions: Vec<IommufdDev>,
    pub health: Health,
}

/// The kubelet allocates only a Healthy device.  It counts an Unhealthy
/// device in the capacity of the node but not in the allocatable amount.
/// An Unhealthy device has no CDI name, and its function list can be
/// partial.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    Healthy,
    Unhealthy,
}

impl Health {
    /// The spelling of the device plugin API.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Healthy => "Healthy",
            Self::Unhealthy => "Unhealthy",
        }
    }
}

/// The advertised devices of one resource, keyed by ID.  The ID is the lowest
/// PCI slot among the functions of the device, for example `0000:1a:00`.  A
/// partition of more than one GPU has the ID `p<id>` with the partition ID
/// of Fabric Manager.  An ID depends on neither the other devices nor the
/// cdev numbers.  The kubelet, the CDI spec and Allocate all use it.
pub type Devices = BTreeMap<String, Device>;

impl Device {
    pub fn healthy(functions: Vec<IommufdDev>) -> Self {
        Self {
            functions,
            health: Health::Healthy,
        }
    }
}

/// The Healthy devices.  Only these have a CDI name and can be allocated.
pub fn allocatable(mut devices: Devices) -> Devices {
    devices.retain(|_, device| device.health == Health::Healthy);
    devices
}

/// How the bound functions of a row are grouped into advertised devices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    /// One device per GPU.  It holds every bound function of the PCI device
    /// that matches the row.  A published partition view groups the GPUs of
    /// an active partition into one device (see [`crate::partition`]).
    ///
    /// This is the unit of a table row, and [`ViewUnit::Gpu`] is the unit of
    /// a view.  The contract word of both is `gpu`.
    Gpu,
    /// One device per node.  It holds every function named by the pcilibs-rs
    /// topology scan.  It is advertised only when all of them are bound.
    /// The only consumer is the Service VM.  It needs the whole NVSwitch
    /// fabric.  The fabric is four switch chips on HGX H100/H200.  It is the
    /// PFs of the management ConnectX on HGX B200/B300.
    Fabric,
}

impl Unit {
    /// The value of `unit` in the chart's `index.json`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gpu => "gpu",
            Self::Fabric => "fabric",
        }
    }
}

/// How advertised resource names are derived (--resource-naming flag).
#[derive(Clone, Copy, Debug)]
pub enum Naming {
    /// Names come from the RESOURCES table: curated alias rows first,
    /// class-generic fallbacks otherwise.  The default.
    Alias,
    /// Names carry the hardware identity, resolved from the PCI ID database:
    /// "nvidia.com/GH100_H100_SXM5_80GB".  Unknown device ids fall back to
    /// the matching table row's name.
    Sku,
}

impl Naming {
    pub const ALL: [Self; 2] = [Self::Alias, Self::Sku];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Alias => "alias",
            Self::Sku => "sku",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|mode| mode.as_str() == s)
            .ok_or_else(|| {
                let modes = Self::ALL.map(Self::as_str).join(" or ");
                format!("--resource-naming must be {modes}, got {s:?}")
            })
    }
}

/// One advertisable resource: a Kubernetes extended-resource name declared
/// by a PCI identity match against `/sys/class/vfio-dev`.
pub struct Resource {
    /// Kubernetes extended-resource name; also the CDI kind.
    pub name: &'static str,
    /// PCI vendor ID, e.g. `0x10de` for NVIDIA.
    pub vendor: u16,
    /// Exact PCI device id for curated alias rows, e.g. Some(0x2941);
    /// None matches the whole class.
    pub device: Option<u16>,
    /// Base class and subclass (upper 16 bits of the 24-bit class code),
    /// e.g. `0x0302` for 3D controller.
    pub class_prefix: u16,
    /// The extent of one advertised device of this row.  A bound cdev that
    /// matches a fabric row starts the pcilibs-rs topology scan.  Only the
    /// scan decides the functions of the fabric.
    pub unit: Unit,
}

impl Resource {
    /// A row without a device ID matches every device ID.
    fn matches(&self, dev: &IommufdDev) -> bool {
        dev.vendor == self.vendor
            && dev.class_prefix() == self.class_prefix
            && self.device.is_none_or(|d| dev.device == d)
    }
}

/// The domain of every row name.  The partition resources are named in the
/// same domain, for example `nvidia.com/nvlink-4gpu`.
pub const DOMAIN: &str = "nvidia.com";

/// The resource name of the fabric.  A node has one fabric.  Both fabric
/// rows use this one name.
pub const FABRIC: &str = "nvidia.com/nvswitch-fabric";

/// Every resource the plugin can advertise.  The first matching row is
/// used.  Put curated alias rows (exact device id) above their class
/// fallback.  A GPU resource is advertised when a matching device is
/// VFIO-bound, unless the partition view or a completely bound fabric
/// changes that ([`discover`] lists the cases).  The fabric is advertised
/// when every function named by the topology scan is VFIO-bound.  A new GPU
/// alias or a new PCI identity of the fabric is one new row and no other
/// code change.  A device type that is neither a GPU nor the fabric needs a
/// new [`Unit`] variant, and the match in [`discover`] does not compile
/// without an arm for it.
///
/// Both fabric rows name [`FABRIC`].  The fabric has one row per PCI
/// identity.  A fabric row matches every cdev of its vendor and class.  A row
/// below it with the same vendor and class matches nothing.  The fabric
/// device holds the functions named by the scan.  That includes a function
/// that matches no row.
pub const RESOURCES: &[Resource] = &[
    Resource {
        name: "nvidia.com/gpu",
        vendor: 0x10de,
        device: None,
        class_prefix: 0x0300, // VGA controller
    },
    Resource {
        name: "nvidia.com/gpu",
        vendor: 0x10de,
        device: None,
        class_prefix: 0x0302, // 3D controller
        unit: Unit::Gpu,
    },
    // HGX H100/H200: the NVSwitch chips are PCI bridge functions.  The
    // Service VM that runs Fabric Manager is given all of them (HGX Shared
    // NVSwitch guide 19.0, section 3.2.2).  The unit is therefore the fabric.
    Resource {
        name: FABRIC,
        vendor: 0x10de,
        device: None,
        class_prefix: 0x0680, // bridge: other
        unit: Unit::Fabric,
    },
    // HGX B200/B300: the NVSwitches "are represented as full and limited
    // capability PFs under the management Mellanox ConnectX" (section
    // 3.2.2.2).  Those PFs are the fabric on this platform.  The row
    // therefore has the same name.  The data-path ConnectX NICs have the
    // same vendor and class.  The pcilibs-rs topology scan separates them by
    // the VPD role.
    Resource {
        name: FABRIC,
        vendor: 0x15b3,
        device: None,
        class_prefix: 0x0207, // InfiniBand controller
        unit: Unit::Fabric,
    },
];

/// Enumerate all IOMMUFD cdevs and group them into advertised devices by
/// resource name.  Each cdev goes to the first matching row only.  Devices
/// are keyed by PCI slot, so the kubelet list and the CDI spec are in PCI
/// address order.  That order is the same after a reboot; cdev order is not.
/// The functions inside a device are in the same order.  The fabric is one
/// device, advertised complete or not at all.
///
/// `view` is the last view that the holder of the fabric published.  It
/// selects the unit of the GPUs: GPUs in one active partition are connected
/// by NVLink, so a tenant must be given a whole partition.
///
/// - No view and no completely bound fabric: one device per GPU.  A fabric
///   with an unbound function is not advertised, so no Service VM can hold
///   it.
/// - No view and a completely bound fabric: no GPU.  A Service VM holds the
///   fabric and has not published its view yet.
/// - Unit `gpu`: one device per GPU.  The holder of the fabric holds the
///   whole node.
/// - Unit `partition`: [`partition::units`].
/// - A unit number without a [`ViewUnit`]: no GPU.
///
/// The view never changes the fabric device.
pub fn discover(
    vfio_dir: &Path,
    sysfs: &Sysfs,
    naming: Naming,
    view: Option<&FabricView>,
) -> BTreeMap<String, Devices> {
    // The enumerator returns cdev order.  A rebind or a reboot renumbers the
    // cdevs.  The PCI address order of the functions inside a device does
    // not change.
    let mut cdevs = pcilibs_rs::enumerate_iommufd(vfio_dir, sysfs);
    cdevs.sort_by(|a, b| a.bdf.cmp(&b.bdf));
    // Functions of one PCI slot form one device (see ARCHITECTURE.md), and
    // the slot is its ID.  No GPU row matches a multi-function device today.
    let mut gpus: BTreeMap<String, Devices> = BTreeMap::new();
    // The cdevs that match no GPU row.  The fabric functions are
    // selected from these.  Their class is not checked.
    let mut rest: Vec<IommufdDev> = Vec::new();
    // The topology scan reads the VPD of every Mellanox function.  Every
    // discover call with a bound fabric-row cdev runs it once, and a node
    // with no such cdev does not run it.  The callers are the reconcile loop
    // in main, each ListAndWatch tick of each server and each Allocate, so
    // one poll interval runs one scan per running server plus one.  A
    // partition view adds one server per partition size.
    let mut scan = false;
    for dev in cdevs {
        match RESOURCES.iter().find(|r| r.matches(&dev)) {
            Some(
                row @ Resource {
                    unit: Unit::Gpu, ..
                },
            ) => {
                let name = match naming {
                    Naming::Alias => row.name.to_owned(),
                    Naming::Sku => sku_name(row, &dev),
                };
                let slot = pcilibs_rs::slot(&dev.bdf).to_owned();
                gpus.entry(name)
                    .or_default()
                    .entry(slot)
                    .or_insert_with(|| Device::healthy(Vec::new()))
                    .functions
                    .push(dev);
            }
            Some(Resource {
                unit: Unit::Fabric, ..
            }) => {
                scan = true;
                rest.push(dev);
            }
            None => rest.push(dev),
        }
    }
    // A fabric can hold several PCI devices.  The SKU of one function would
    // be a wrong name for it.  The fabric uses its alias in both naming
    // modes.
    let fabric = scan.then(|| fabric(sysfs, rest)).flatten();
    let unit = view.map(|view| (view, ViewUnit::try_from(view.unit)));
    let mut devices = match unit {
        Some((view, Ok(ViewUnit::Partition))) => partition::units(view, sysfs, gpus),
        Some((view, Err(_))) => {
            tracing::warn!(
                unit = view.unit,
                "partition view has an unknown unit, advertising no GPU"
            );
            BTreeMap::new()
        }
        None if fabric.is_some() => {
            tracing::warn!(
                "fabric is bound and no partition view is published, advertising no GPU"
            );
            BTreeMap::new()
        }
        Some((_, Ok(ViewUnit::Gpu))) | None => gpus,
    };
    if let Some((id, device)) = fabric {
        devices
            .entry(FABRIC.to_owned())
            .or_default()
            .insert(id, device);
    }
    devices
}

/// The fabric of the node as one device, with its ID: the lowest of the PCI
/// slots it spans.  Only the scan selects its functions.  `None` unless every
/// function named by the scan is in `cdevs`.  A Service VM cannot configure
/// part of a fabric, and the device plugin API cannot delay an allocation.
fn fabric(sysfs: &Sysfs, cdevs: Vec<IommufdDev>) -> Option<(String, Device)> {
    let topology = fabric_topology(sysfs)?;
    let named: Vec<&str> = topology.fabric().collect();
    let functions: Vec<IommufdDev> = cdevs
        .into_iter()
        .filter(|cdev| named.contains(&cdev.bdf.as_str()))
        .collect();
    // No named function is bound: the cdevs that started the scan are
    // data-path NICs.  That is not a partial bind, so it is not logged.
    let id = functions
        .iter()
        .map(|cdev| pcilibs_rs::slot(&cdev.bdf))
        .min()?
        .to_owned();
    if functions.len() < named.len() {
        let missing: Vec<&str> = named
            .into_iter()
            .filter(|bdf| !functions.iter().any(|cdev| cdev.bdf == *bdf))
            .collect();
        tracing::warn!(
            bound = functions.len(),
            present = functions.len() + missing.len(),
            ?missing,
            "NVSwitch fabric is not completely bound, advertising none"
        );
        return None;
    }
    Some((id, Device::healthy(functions)))
}

/// The switch chips and NVSwitch management PFs of the node, bound or not.
/// An unreadable or malformed VPD is a scan error.  A scan error advertises
/// no fabric in this call.  The poller calls again on the next tick.  NVRC
/// applies the same rule in the Service VM.
fn fabric_topology(sysfs: &Sysfs) -> Option<Topology> {
    match pcilibs_rs::platform::discover_topology(sysfs) {
        Ok(topology) => Some(topology),
        Err(e) => {
            tracing::warn!("NVSwitch fabric scan failed, advertising none: {e}");
            None
        }
    }
}

/// 10de:2330 → "nvidia.com/GH100_H100_SXM5_80GB"; ids the PCI database does
/// not know — or whose name sanitizes to nothing usable — fall back to the
/// row's own name, so a bad database entry degrades to the generic resource
/// instead of producing a name the kubelet rejects.
fn sku_name(row: &Resource, dev: &IommufdDev) -> String {
    let domain = row.name.split('/').next().unwrap_or("nvidia.com");
    dev.device_name()
        .and_then(sku_segment)
        .map(|s| format!("{domain}/{s}"))
        .unwrap_or_else(|| row.name.to_owned())
}

/// Extended-resource names must start and end alphanumeric and the name part
/// is capped at 63 chars, so trim stray underscores and truncate; None if
/// nothing survives sanitization.
fn sku_segment(raw: &str) -> Option<String> {
    let s = sanitize(raw);
    let s = s.trim_matches('_');
    if s.is_empty() {
        return None;
    }
    // sanitize() output is pure ASCII, so byte truncation is safe.
    let s = &s[..s.len().min(63)];
    Some(s.trim_matches('_').to_owned())
}

/// kubevirt-gpu-device-plugin compatible sanitization, so SKU names match
/// the convention that ecosystem already uses: uppercase, '/', '.', and
/// whitespace runs become '_', everything else non-alphanumeric is dropped.
fn sanitize(raw: &str) -> String {
    let upper = raw.trim().to_ascii_uppercase().replace(['/', '.'], "_");
    let mut out = String::with_capacity(upper.len());
    let mut pending_ws = false;
    for c in upper.chars() {
        if c.is_whitespace() {
            pending_ws = true;
            continue;
        }
        if pending_ws {
            out.push('_');
            pending_ws = false;
        }
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c);
        }
    }
    out
}

/// NVIDIA-flavoured wrappers over pcilibs-rs's `testfs` fixtures.
#[cfg(test)]
pub(crate) mod testfs {
    use std::path::Path;

    pub use pcilibs_rs::testfs::{add, add_at, add_connectx_cdev};

    /// An H100 SXM5 80GB: pci-ids 10de:2330, so SKU naming is exercised
    /// against the real database.
    pub fn add_gpu(root: &Path, n: u32) {
        add(root, n, 0x10de, 0x2330, 0x030200);
    }

    pub fn add_nvswitch(root: &Path, n: u32) {
        add(root, n, 0x10de, 0x22a3, 0x068000);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// Cdev numbers per advertised device.
    fn nums(devices: &Devices) -> Vec<Vec<u32>> {
        devices
            .values()
            .map(|device| device.functions.iter().map(|cdev| cdev.num).collect())
            .collect()
    }

    fn ids(devices: &Devices) -> Vec<&str> {
        devices.keys().map(String::as_str).collect()
    }

    /// Unit `gpu` of the holder of the fabric: one device per GPU.
    fn gpu_view() -> FabricView {
        FabricView {
            unit: ViewUnit::Gpu.into(),
            ..Default::default()
        }
    }

    /// Two switch chips as cdevs 4 and 5.
    fn add_h100_fabric(root: &Path) {
        testfs::add_nvswitch(root, 4);
        testfs::add_nvswitch(root, 5);
    }

    /// Two PFs of the management ConnectX as cdevs 4 and 5.
    fn add_b200_fabric(root: &Path) {
        testfs::add_connectx_cdev(root, 4, "0000:05:00.0", true);
        testfs::add_connectx_cdev(root, 5, "0000:05:00.1", true);
    }

    fn add_gpu_at(root: &Path, n: u32, address: &str) {
        testfs::add_at(root, n, address, 0x10de, 0x2330, 0x030200);
    }

    #[test]
    fn functions_of_one_pci_device_are_one_advertised_device() {
        let root = TempDir::new().unwrap();
        // The cdev numbers are in the reverse order of the addresses.  Cdev
        // order would give a different device order and a different function
        // order.
        add_gpu_at(root.path(), 2, "0000:41:00.1");
        add_gpu_at(root.path(), 5, "0000:41:00.0");
        add_gpu_at(root.path(), 9, "0000:07:00.0");

        let map = discover(root.path(), &Sysfs::new(root.path()), Naming::Alias, None);
        assert_eq!(nums(&map["nvidia.com/gpu"]), vec![vec![9], vec![5, 2]]);
    }

    #[test]
    fn device_ids_follow_pci_address_not_cdev_number() {
        let root = TempDir::new().unwrap();
        add_gpu_at(root.path(), 9, "0000:01:00.0");
        add_gpu_at(root.path(), 2, "0000:02:00.0");

        let map = discover(root.path(), &Sysfs::new(root.path()), Naming::Alias, None);
        assert_eq!(nums(&map["nvidia.com/gpu"]), vec![vec![9], vec![2]]);
    }

    #[test]
    fn alias_mode_classifies_and_sorts() {
        let root = TempDir::new().unwrap();
        testfs::add_gpu(root.path(), 42);
        testfs::add_gpu(root.path(), 7);
        testfs::add_nvswitch(root.path(), 9);
        // A VFIO-bound NIC must not be advertised under any resource.
        testfs::add(root.path(), 3, 0x15b3, 0x101e, 0x020000);

        // The switch chip is a completely bound fabric, so the GPUs are
        // advertised only under a view.
        let view = gpu_view();
        let map = discover(
            root.path(),
            &Sysfs::new(root.path()),
            Naming::Alias,
            Some(&view),
        );
        assert_eq!(map.len(), 2);
        assert_eq!(nums(&map["nvidia.com/gpu"]), vec![vec![7], vec![42]]);
        assert!(map["nvidia.com/gpu"]["0000:07:00"].functions[0]
            .path
            .ends_with("devices/vfio7"));
        assert_eq!(nums(&map["nvidia.com/nvswitch-fabric"]), vec![vec![9]]);
    }

    #[test]
    fn gpus_are_withheld_while_a_bound_fabric_has_no_view() {
        // A completely bound fabric has a holder that has not published yet.
        // A GPU advertised now could be one of several in an active
        // partition.
        for add_fabric in [add_h100_fabric, add_b200_fabric] {
            let root = TempDir::new().unwrap();
            let r = root.path();
            testfs::add_gpu(r, 0);
            testfs::add_gpu(r, 1);
            add_fabric(r);

            let map = discover(r, &Sysfs::new(r), Naming::Alias, None);
            assert_eq!(map.keys().collect::<Vec<_>>(), [FABRIC]);
            let map = discover(r, &Sysfs::new(r), Naming::Alias, Some(&gpu_view()));
            assert_eq!(map.keys().collect::<Vec<_>>(), ["nvidia.com/gpu", FABRIC]);
            assert_eq!(nums(&map["nvidia.com/gpu"]), vec![vec![0], vec![1]]);
        }
    }

    #[test]
    fn a_fabric_that_is_not_completely_bound_does_not_withhold_gpus() {
        // No Service VM can hold a partial fabric, so no view will come.
        let root = TempDir::new().unwrap();
        let r = root.path();
        testfs::add_gpu(r, 0);
        add_h100_fabric(r);
        std::fs::remove_file(r.join("devices/vfio5")).unwrap();

        let map = discover(r, &Sysfs::new(r), Naming::Alias, None);
        assert_eq!(map.keys().collect::<Vec<_>>(), ["nvidia.com/gpu"]);
    }

    #[test]
    fn sku_mode_names_from_pci_ids() {
        let root = TempDir::new().unwrap();
        testfs::add_gpu(root.path(), 0);
        testfs::add_gpu(root.path(), 1);

        let map = discover(root.path(), &Sysfs::new(root.path()), Naming::Sku, None);
        assert_eq!(map.len(), 1);
        let (name, devs) = map.iter().next().unwrap();
        // Loose on the marketing suffix: the database may reword it, but the
        // die name and domain are stable.
        assert!(
            name.starts_with("nvidia.com/GH100"),
            "unexpected SKU name: {name}"
        );
        assert!(!name.contains(['[', ']', ' ']), "unsanitized: {name}");
        assert_eq!(nums(devs), vec![vec![0], vec![1]]);
    }

    #[test]
    fn sku_mode_unknown_device_falls_back_to_row_name() {
        let root = TempDir::new().unwrap();
        testfs::add(root.path(), 0, 0x10de, 0xdead, 0x030200);

        let map = discover(root.path(), &Sysfs::new(root.path()), Naming::Sku, None);
        assert_eq!(map.len(), 1);
        assert!(map.contains_key("nvidia.com/gpu"));
    }

    #[test]
    fn curated_alias_row_wins_over_class_fallback() {
        // A hypothetical curated row for the H100 placed above the generic
        // GPU row must capture exactly the matching device id.
        const CURATED: &[Resource] = &[
            Resource {
                name: "nvidia.com/h100",
                vendor: 0x10de,
                device: Some(0x2330),
                class_prefix: 0x0302,
                unit: Unit::Gpu,
            },
            Resource {
                name: "nvidia.com/gpu",
                vendor: 0x10de,
                device: None,
                class_prefix: 0x0302,
                unit: Unit::Gpu,
            },
        ];
        let dev_h100 = IommufdDev {
            num: 0,
            path: "/dev/vfio/devices/vfio0".into(),
            bdf: "0000:01:00.0".to_owned(),
            vendor: 0x10de,
            device: 0x2330,
            class: 0x030200,
        };
        let dev_other = IommufdDev {
            device: 0x1234,
            ..dev_h100.clone()
        };
        let pick = |dev: &IommufdDev| CURATED.iter().find(|r| r.matches(dev)).unwrap().name;
        assert_eq!(pick(&dev_h100), "nvidia.com/h100");
        assert_eq!(pick(&dev_other), "nvidia.com/gpu");
    }

    #[test]
    fn b200_fabric_is_the_management_connectx_as_one_device() {
        // HGX B200/B300.  The two limited PFs have the VPD marker.  The two
        // full-capability siblings do not.  All four are the fabric.  A GPU
        // cdev number lies between theirs.  A data-path ConnectX on another
        // slot has the same vendor and class and no marker.  It must not be
        // advertised under any resource.
        let root = TempDir::new().unwrap();
        let r = root.path();
        for (n, function, marker) in [(1, 0, true), (3, 1, true), (4, 2, false), (5, 3, false)] {
            testfs::add_connectx_cdev(r, n, &format!("0000:05:00.{function}"), marker);
        }
        testfs::add_gpu(r, 2);
        testfs::add_connectx_cdev(r, 6, "0000:18:00.0", false);

        let map = discover(r, &Sysfs::new(r), Naming::Alias, Some(&gpu_view()));
        assert_eq!(map.len(), 2);
        assert_eq!(nums(&map["nvidia.com/gpu"]), vec![vec![2]]);
        assert_eq!(
            nums(&map["nvidia.com/nvswitch-fabric"]),
            vec![vec![1, 3, 4, 5]]
        );
    }

    #[test]
    fn fabric_functions_follow_pci_address_not_cdev_number() {
        let root = TempDir::new().unwrap();
        let r = root.path();
        for function in 0..4u32 {
            let address = format!("0000:05:00.{function}");
            testfs::add_connectx_cdev(r, 3 - function, &address, function < 2);
        }

        let map = discover(r, &Sysfs::new(r), Naming::Alias, None);
        assert_eq!(nums(&map[FABRIC]), vec![vec![3, 2, 1, 0]]);
    }

    #[test]
    fn management_pf_of_another_class_joins_the_fabric() {
        // The scan names every PF on the management slot.  Two of them have
        // another class here and match no row.  The fabric must hold them.
        // Without them the fabric would count as partially bound.
        let root = TempDir::new().unwrap();
        let r = root.path();
        for function in 0..4u32 {
            let address = format!("0000:05:00.{function}");
            testfs::add_connectx_cdev(r, function, &address, function < 2);
            if function >= 2 {
                let class = Sysfs::new(r).device(&address).unwrap().join("class");
                std::fs::write(class, "0x020000\n").unwrap();
            }
        }

        let map = discover(r, &Sysfs::new(r), Naming::Alias, None);
        assert_eq!(nums(&map[FABRIC]), vec![vec![0, 1, 2, 3]]);
    }

    #[test]
    fn data_path_connectx_alone_advertises_no_fabric() {
        // The NIC matches the fabric row and starts the scan.  The scan names
        // no function.  A fabric with no function is not a device.
        let root = TempDir::new().unwrap();
        let r = root.path();
        testfs::add_connectx_cdev(r, 0, "0000:18:00.0", false);

        assert!(discover(r, &Sysfs::new(r), Naming::Alias, None).is_empty());
    }

    #[test]
    fn h100_fabric_is_the_four_switch_chips_as_one_device() {
        // Four PCI devices are one fabric.  The Service VM needs all four.
        // They are one advertised device.
        let root = TempDir::new().unwrap();
        let r = root.path();
        for n in [4u32, 1, 3, 2] {
            testfs::add_nvswitch(r, n);
        }

        let map = discover(r, &Sysfs::new(r), Naming::Alias, None);
        assert_eq!(
            nums(&map["nvidia.com/nvswitch-fabric"]),
            vec![vec![1, 2, 3, 4]]
        );
    }

    #[test]
    fn partially_bound_fabric_is_not_advertised() {
        // One switch chip is on the bus and has no cdev.  The trusted side
        // has bound only part of the fabric.  No fabric is advertised.  A
        // Service VM with part of a fabric cannot configure it.  The GPU is
        // still advertised.  The fabric is advertised after the last chip is
        // bound.
        let root = TempDir::new().unwrap();
        let r = root.path();
        testfs::add_gpu(r, 0);
        for n in 1..=4u32 {
            testfs::add_nvswitch(r, n);
        }
        std::fs::remove_file(r.join("devices/vfio4")).unwrap();

        let map = discover(r, &Sysfs::new(r), Naming::Alias, None);
        assert_eq!(map.len(), 1);
        assert_eq!(nums(&map["nvidia.com/gpu"]), vec![vec![0]]);

        std::fs::write(r.join("devices/vfio4"), b"").unwrap();
        let map = discover(r, &Sysfs::new(r), Naming::Alias, None);
        assert_eq!(
            nums(&map["nvidia.com/nvswitch-fabric"]),
            vec![vec![1, 2, 3, 4]]
        );

        // The management ConnectX has the same rule.  Two of its four PFs
        // are bound.
        let root = TempDir::new().unwrap();
        let r = root.path();
        for function in 0..4u32 {
            testfs::add_connectx_cdev(r, function, &format!("0000:05:00.{function}"), function < 2);
        }
        for function in 2..4u32 {
            std::fs::remove_file(r.join(format!("devices/vfio{function}"))).unwrap();
        }
        assert!(discover(r, &Sysfs::new(r), Naming::Alias, None).is_empty());
    }

    #[test]
    fn fabric_scan_failure_advertises_no_fabric() {
        // A directory in place of the vpd attribute fails the read.  An
        // unreadable sysfs attribute fails the same way.  One failed read
        // fails the whole scan.  The marked PF and the bound switch chip are
        // then not advertised.  The GPU is still advertised.
        let root = TempDir::new().unwrap();
        let r = root.path();
        testfs::add_gpu(r, 0);
        testfs::add_connectx_cdev(r, 1, "0000:05:00.0", true);
        testfs::add_connectx_cdev(r, 2, "0000:05:00.1", false);
        testfs::add_nvswitch(r, 3);
        let vpd = Sysfs::new(r).device("0000:05:00.1").unwrap().join("vpd");
        std::fs::remove_file(&vpd).unwrap();
        std::fs::create_dir(vpd).unwrap();

        let map = discover(r, &Sysfs::new(r), Naming::Alias, None);
        assert_eq!(map.len(), 1);
        assert_eq!(nums(&map["nvidia.com/gpu"]), vec![vec![0]]);
    }

    #[test]
    fn gpu_keeps_its_id_when_a_lower_slot_gpu_is_unbound() {
        // With index IDs the remaining GPU would move from ID 1 to ID 0, and
        // ID 1 of a running pod would match no device.
        let root = TempDir::new().unwrap();
        let r = root.path();
        testfs::add_gpu(r, 42);
        testfs::add_gpu(r, 7);
        let map = discover(r, &Sysfs::new(r), Naming::Alias, None);
        assert_eq!(ids(&map["nvidia.com/gpu"]), ["0000:07:00", "0000:2a:00"]);
        std::fs::remove_file(r.join("devices/vfio7")).unwrap();
        let map = discover(r, &Sysfs::new(r), Naming::Alias, None);
        assert_eq!(ids(&map["nvidia.com/gpu"]), ["0000:2a:00"]);
    }

    #[test]
    fn fabric_id_is_the_lowest_slot_in_either_cdev_order() {
        // H100 has switch chips in several slots.  The ID is the lowest slot in
        // either bind order.
        for (low, high) in [(5u32, 9u32), (9, 5)] {
            let root = TempDir::new().unwrap();
            let r = root.path();
            testfs::add_at(r, low, "0000:0c:00.0", 0x10de, 0x22a3, 0x068000);
            testfs::add_at(r, high, "0000:03:00.0", 0x10de, 0x22a3, 0x068000);
            let map = discover(r, &Sysfs::new(r), Naming::Alias, None);
            assert_eq!(ids(&map[FABRIC]), ["0000:03:00"]);
        }

        // The management ConnectX has four functions in one slot.
        let root = TempDir::new().unwrap();
        let r = root.path();
        for function in 0..4u32 {
            let address = format!("0000:05:00.{function}");
            testfs::add_connectx_cdev(r, 10 + function, &address, function < 2);
        }
        let map = discover(r, &Sysfs::new(r), Naming::Alias, None);
        assert_eq!(ids(&map[FABRIC]), ["0000:05:00"]);
    }

    #[test]
    fn sku_mode_keeps_the_alias_for_the_fabric() {
        // A ConnectX SKU would be a wrong name for a fabric.
        let root = TempDir::new().unwrap();
        let r = root.path();
        testfs::add_connectx_cdev(r, 0, "0000:05:00.0", true);

        let map = discover(r, &Sysfs::new(r), Naming::Sku, None);
        assert_eq!(
            map.keys().collect::<Vec<_>>(),
            ["nvidia.com/nvswitch-fabric"]
        );
    }

    #[test]
    fn missing_sysfs_entry_is_not_advertised() {
        let root = TempDir::new().unwrap();
        let devices = root.path().join("devices");
        std::fs::create_dir_all(&devices).unwrap();
        std::fs::write(devices.join("vfio0"), b"").unwrap();

        for naming in [Naming::Alias, Naming::Sku] {
            assert!(discover(root.path(), &Sysfs::new(root.path()), naming, None).is_empty());
        }
    }

    #[test]
    fn missing_devices_dir_is_empty() {
        let root = TempDir::new().unwrap();
        assert!(discover(root.path(), &Sysfs::new(root.path()), Naming::Alias, None).is_empty());
    }

    #[test]
    fn sku_segment_rejects_degenerate_names() {
        assert_eq!(sku_segment("###"), None);
        assert_eq!(sku_segment("  "), None);
        assert_eq!(sku_segment("._x_."), Some("X".to_owned()));
        // 63-char cap, no trailing underscore left by the cut.
        let long = format!("{}_TAIL", "A".repeat(62));
        assert_eq!(sku_segment(&long), Some("A".repeat(62)));
    }

    #[test]
    fn sanitize_matches_kubevirt_convention() {
        assert_eq!(sanitize("GH100 [H100 SXM5 80GB]"), "GH100_H100_SXM5_80GB");
        assert_eq!(sanitize("GB100 [HGX GB200]"), "GB100_HGX_GB200");
        assert_eq!(sanitize("a/b.c  d"), "A_B_C_D");
        assert_eq!(sanitize("  trimmed  "), "TRIMMED");
    }

    #[test]
    fn every_row_is_in_the_domain() {
        // The partition resources are named in DOMAIN, so a GPU row in
        // another domain would have its partitions in a domain that is not
        // its own.
        for row in RESOURCES {
            assert!(row.name.starts_with(&format!("{DOMAIN}/")), "{}", row.name);
        }
    }

    #[test]
    fn rows_sharing_a_name_share_a_unit() {
        // discover() keys its result by name.  Two rows with one name and
        // different units would produce two entries for one key.  The
        // collect would keep only one of them.
        for row in RESOURCES {
            for other in RESOURCES.iter().filter(|r| r.name == row.name) {
                assert_eq!(row.unit, other.unit, "{}", row.name);
            }
        }
    }

    #[test]
    fn naming_parses_only_the_two_modes() {
        assert!(matches!(Naming::parse("alias"), Ok(Naming::Alias)));
        assert!(matches!(Naming::parse("sku"), Ok(Naming::Sku)));
        assert!(Naming::parse("SKU").is_err());
        assert!(Naming::parse("").is_err());
    }
}
