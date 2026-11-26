//! Active Fabric Manager partitions as advertised devices.
//!
//! In shared NVSwitch mode the GPUs of one active partition are connected by
//! NVLink, so a tenant must be given one whole partition.  A count of
//! `nvidia.com/gpu` cannot express that: four connected GPUs and four
//! separate GPUs have the same count, and the scheduler is not given the
//! number of free partitions.  Each active partition of more than one GPU is
//! therefore one device that holds every function of every member.  Its
//! resource name carries the size, for example `nvidia.com/nvlink-4gpu`.  A
//! partition of one GPU is a plain GPU.
//!
//! Fabric Manager names a GPU by its module slot, which pcilibs-rs
//! (`fabric`) resolves to a PCI function through the slot labels of the
//! firmware.
//!
//! An active partition is Healthy when Fabric Manager supports it, no other
//! active partition has one of its GPUs, and every member is bound and
//! labeled on this host.  Every other active partition is advertised
//! Unhealthy under the name of the size that Fabric Manager lists.  The
//! kubelet then counts it in the capacity of the node, but no pod can be
//! scheduled on it.  The plugin logs the reason.

use std::collections::BTreeMap;

use kata_fabric_api::v1::FabricView;
use pcilibs_rs::fabric;
use pcilibs_rs::platform::GpuFunction;
use pcilibs_rs::Sysfs;

use crate::vfio::{Device, Devices, Health, DOMAIN};

/// The devices of a view with unit `partition`.  `gpus` has the devices of
/// every GPU row by resource name, then by PCI slot.  Each active partition
/// is one device whose functions have the member order of Fabric Manager.
///
/// A partition of more than one GPU has the ID `p<id>`.  A partition of one
/// GPU has the PCI slot of the GPU as its ID, the same ID as under unit
/// `gpu`, so a change of the unit does not rename a GPU that a pod holds.
///
/// A GPU without a parsable label resolves to no module.  An active
/// partition with no member bound on this host is not advertised, because
/// its device would hold no function.
pub fn units(
    view: &FabricView,
    sysfs: &Sysfs,
    gpus: BTreeMap<String, Devices>,
) -> BTreeMap<String, Devices> {
    // Every bound GPU by PCI slot, with the resource name of its row.
    let bound: BTreeMap<String, (String, Device)> = gpus
        .into_iter()
        .flat_map(|(name, devices)| {
            devices
                .into_iter()
                .map(move |(slot, device)| (slot, (name.clone(), device)))
        })
        .collect();
    let functions: Vec<GpuFunction> = bound
        .values()
        .map(|(_, device)| GpuFunction {
            bdf: device.functions[0].bdf.clone(),
            vendor: u32::from(device.functions[0].vendor),
        })
        .collect();
    let modules = match fabric::gpu_modules(sysfs, &functions) {
        Ok(modules) => modules,
        Err(e) => {
            tracing::warn!("GPU slot labels are unreadable, advertising no GPU: {e}");
            return BTreeMap::new();
        }
    };
    let resolved = fabric::resolve(&partitions(view), &unsupported(view), &modules);
    let mut units: BTreeMap<String, Devices> = BTreeMap::new();
    let mut reasons: Vec<String> = Vec::new();
    for partition in resolved.iter().filter(|p| p.active) {
        // `bdfs()` yields only addresses from `functions` above, so each one
        // has an entry in `bound`.  An unbound or unlabeled member has no
        // address.
        let members: Vec<(&String, &(String, Device))> = partition
            .bdfs()
            .filter_map(|bdf| bound.get_key_value(pcilibs_rs::slot(bdf)))
            .collect();
        let Some(&(slot, (row_name, _))) = members.first() else {
            reasons.push(format!(
                "{}: no member bound here, not advertised",
                partition.id
            ));
            continue;
        };
        // The size is the member count that Fabric Manager lists, so an
        // incomplete partition of eight GPUs is counted in the capacity of
        // the eight-GPU resource.
        let size = partition.members.len();
        let (name, id) = if size == 1 {
            (row_name.clone(), slot.clone())
        } else {
            (
                format!("{DOMAIN}/nvlink-{size}gpu"),
                format!("p{}", partition.id),
            )
        };
        let health = if partition.advertisable() {
            Health::Healthy
        } else {
            let why = if !partition.supported {
                "unsupported"
            } else if !partition.exclusive {
                "shares a GPU with another active partition"
            } else {
                "not every GPU is bound and labeled here"
            };
            reasons.push(format!("{}: Unhealthy, {why}", partition.id));
            Health::Unhealthy
        };
        // Two active partitions can name one GPU, and each of them needs its
        // own copy of the functions.
        let functions = members
            .iter()
            .flat_map(|(_, (_, device))| device.functions.iter().cloned())
            .collect();
        // Two active partitions of one GPU have the same slot ID.  Both are
        // Unhealthy, so the second insert replaces an equal device.
        units
            .entry(name)
            .or_default()
            .insert(id, Device { functions, health });
    }
    if !reasons.is_empty() {
        tracing::warn!(partitions = ?reasons, "active partitions that are not allocatable");
    }
    units
}

/// The partition list in the input type of the pcilibs-rs resolver.
fn partitions(view: &FabricView) -> Vec<fabric::Partition> {
    view.partitions
        .iter()
        .flat_map(|list| list.partition_info.iter())
        .map(|partition| fabric::Partition {
            id: partition.partition_id,
            active: partition.is_active,
            physical_ids: partition
                .gpu_info
                .iter()
                .map(|gpu| gpu.physical_id)
                .collect(),
        })
        .collect()
}

/// The IDs of the partitions that Fabric Manager lists as unsupported.
fn unsupported(view: &FabricView) -> Vec<u32> {
    view.unsupported
        .iter()
        .flat_map(|list| list.partition_info.iter())
        .map(|partition| partition.partition_id)
        .collect()
}
