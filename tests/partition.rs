//! The devices that a published view makes of the GPUs of a node, through
//! `vfio::discover`.  An active partition is one device named by its size,
//! and a partition of one GPU is a plain GPU.  A partition that cannot be
//! allocated whole is Unhealthy.  No GPU is advertised when the labels are
//! unreadable.

mod common;

use kata_device_plugin::vfio::{discover, Devices, Health, Naming, FABRIC};
use kata_fabric_api::v1::FabricView;
use kata_fabric_api::ViewUnit;
use pcilibs_rs::Sysfs;
use tempfile::TempDir;

use common::*;

const GPU: &str = "nvidia.com/gpu";
const PAIR: &str = "nvidia.com/nvlink-2gpu";

/// Cdev numbers per device of the given health.
fn nums(devices: &Devices, health: Health) -> Vec<Vec<u32>> {
    devices
        .values()
        .filter(|device| device.health == health)
        .map(|device| device.functions.iter().map(|cdev| cdev.num).collect())
        .collect()
}

fn healthy(devices: &Devices) -> Vec<Vec<u32>> {
    nums(devices, Health::Healthy)
}

fn unhealthy(devices: &Devices) -> Vec<Vec<u32>> {
    nums(devices, Health::Unhealthy)
}

fn ids(devices: &Devices) -> Vec<&str> {
    devices.keys().map(String::as_str).collect()
}

/// [`four_labeled_gpus`] under `view`, in alias naming.
fn four_gpus_under(view: &FabricView) -> std::collections::BTreeMap<String, Devices> {
    let root = TempDir::new().unwrap();
    four_labeled_gpus(root.path());
    discover(
        root.path(),
        &Sysfs::new(root.path()),
        Naming::Alias,
        Some(view),
    )
}

#[test]
fn active_partitions_are_one_device_each_named_by_size() {
    let map = four_gpus_under(&fabric_view(ViewUnit::Partition, PAIRS));
    assert_eq!(map.keys().collect::<Vec<_>>(), [PAIR]);
    // The functions have the member order of Fabric Manager.
    assert_eq!(healthy(&map[PAIR]), vec![vec![3, 1], vec![0, 2]]);
    assert_eq!(ids(&map[PAIR]), ["p6", "p7"]);
}

#[test]
fn a_single_gpu_partition_is_a_plain_gpu_and_inactive_gpus_are_withheld() {
    let singles: &[(u32, bool, &[u32])] = &[
        (12, true, &[5]),
        (14, true, &[7]),
        (13, false, &[6]),
        (15, false, &[8]),
    ];
    let map = four_gpus_under(&fabric_view(ViewUnit::Partition, singles));
    assert_eq!(map.keys().collect::<Vec<_>>(), [GPU]);
    // GPU 7 is cdev 0 at 0000:1a:00, and GPU 5 is cdev 3 at 0000:73:00.
    assert_eq!(healthy(&map[GPU]), vec![vec![0], vec![3]]);
    assert_eq!(ids(&map[GPU]), ["0000:1a:00", "0000:73:00"]);
}

#[test]
fn a_unit_change_does_not_rename_a_single_gpu() {
    // A pod holds a GPU by its ID.  With a second ID for the same GPU the
    // kubelet would offer the GPU again under the new ID.
    let singles: &[(u32, bool, &[u32])] = &[
        (12, true, &[5]),
        (13, true, &[6]),
        (14, true, &[7]),
        (15, true, &[8]),
    ];
    let by_gpu = four_gpus_under(&fabric_view(ViewUnit::Gpu, singles));
    let by_partition = four_gpus_under(&fabric_view(ViewUnit::Partition, singles));
    assert_eq!(ids(&by_partition[GPU]), ids(&by_gpu[GPU]));
    assert_eq!(healthy(&by_partition[GPU]), healthy(&by_gpu[GPU]));
}

#[test]
fn inactive_singles_are_not_advertised_next_to_their_active_partition() {
    // An inactive partition does not make the active one non-exclusive.
    let carve: &[(u32, bool, &[u32])] = &[
        (3, true, &[5, 6, 7, 8]),
        (12, false, &[5]),
        (14, false, &[7]),
    ];
    let map = four_gpus_under(&fabric_view(ViewUnit::Partition, carve));
    assert_eq!(
        healthy(&map["nvidia.com/nvlink-4gpu"]),
        vec![vec![3, 1, 0, 2]]
    );
    assert!(!map.contains_key(GPU));
}

#[test]
fn a_pair_and_two_singles_at_once() {
    let carve: &[(u32, bool, &[u32])] = &[(6, true, &[5, 6]), (14, true, &[7]), (15, true, &[8])];
    let map = four_gpus_under(&fabric_view(ViewUnit::Partition, carve));
    assert_eq!(map.keys().collect::<Vec<_>>(), [GPU, PAIR]);
    assert_eq!(healthy(&map[PAIR]), vec![vec![3, 1]]);
    assert_eq!(ids(&map[PAIR]), ["p6"]);
    assert_eq!(healthy(&map[GPU]), vec![vec![0], vec![2]]);
    assert_eq!(ids(&map[GPU]), ["0000:1a:00", "0000:62:00"]);
    assert!(unhealthy(&map[PAIR]).is_empty() && unhealthy(&map[GPU]).is_empty());
}

#[test]
fn incomplete_unsupported_and_overlapping_partitions_are_unhealthy() {
    let root = TempDir::new().unwrap();
    let r = root.path();
    four_labeled_gpus(r);
    // GPU 6 (cdev 1) is present but not bound, so its pair is Unhealthy and
    // holds the one bound member.  Its name still has the size that Fabric
    // Manager lists.  The other pair is Healthy.
    std::fs::remove_file(r.join("devices/vfio1")).unwrap();
    let pairs = fabric_view(ViewUnit::Partition, PAIRS);
    let map = discover(r, &Sysfs::new(r), Naming::Alias, Some(&pairs));
    assert_eq!(healthy(&map[PAIR]), vec![vec![0, 2]]);
    assert_eq!(unhealthy(&map[PAIR]), vec![vec![3]]);
    assert_eq!(ids(&map[PAIR]), ["p6", "p7"]);

    // Fabric Manager lists pair 7 as unsupported, so it is Unhealthy with
    // both members and no pair is allocatable.
    let view = unsupported(pairs, 7, &[7, 8]);
    let map = discover(r, &Sysfs::new(r), Naming::Alias, Some(&view));
    assert!(healthy(&map[PAIR]).is_empty());
    assert_eq!(unhealthy(&map[PAIR]), vec![vec![3], vec![0, 2]]);

    // Two active partitions name GPU 7, so both are Unhealthy.  The
    // partition of one GPU has the plain GPU name and the slot ID.
    std::fs::write(r.join("devices/vfio1"), b"").unwrap();
    let overlap: &[(u32, bool, &[u32])] =
        &[(7, true, &[7, 8]), (14, true, &[7]), (6, true, &[5, 6])];
    let view = fabric_view(ViewUnit::Partition, overlap);
    let map = discover(r, &Sysfs::new(r), Naming::Alias, Some(&view));
    assert_eq!(map.keys().collect::<Vec<_>>(), [GPU, PAIR]);
    assert_eq!(healthy(&map[PAIR]), vec![vec![3, 1]]);
    assert_eq!(unhealthy(&map[PAIR]), vec![vec![0, 2]]);
    assert!(healthy(&map[GPU]).is_empty());
    assert_eq!(unhealthy(&map[GPU]), vec![vec![0]]);
    assert_eq!(ids(&map[GPU]), ["0000:1a:00"]);
}

#[test]
fn an_unlabeled_gpu_makes_only_its_own_partition_unhealthy() {
    let root = TempDir::new().unwrap();
    let r = root.path();
    four_labeled_gpus(r);
    std::fs::remove_file(Sysfs::new(r).device("0000:62:00.0").unwrap().join("label")).unwrap();
    let view = fabric_view(ViewUnit::Partition, PAIRS);
    let map = discover(r, &Sysfs::new(r), Naming::Alias, Some(&view));
    assert_eq!(healthy(&map[PAIR]), vec![vec![3, 1]]);
    assert_eq!(unhealthy(&map[PAIR]), vec![vec![0]]);
}

#[test]
fn a_partition_with_no_member_here_is_not_advertised() {
    // The node partition of the DGX table also names GPUs 1 to 4, which this
    // host does not have.  Its device would hold no function.
    let elsewhere: &[(u32, bool, &[u32])] = &[(2, true, &[1, 2, 3, 4]), (6, true, &[5, 6])];
    let map = four_gpus_under(&fabric_view(ViewUnit::Partition, elsewhere));
    assert_eq!(map.keys().collect::<Vec<_>>(), [PAIR]);
    assert_eq!(ids(&map[PAIR]), ["p6"]);
}

#[test]
fn partition_ids_are_distinct_keys_of_one_resource() {
    // The devices of a resource are a map by ID in the string order of the
    // IDs, so `p10` is before `p6`.
    let pairs: &[(u32, bool, &[u32])] = &[(6, true, &[5, 6]), (10, true, &[7, 8])];
    let map = four_gpus_under(&fabric_view(ViewUnit::Partition, pairs));
    assert_eq!(ids(&map[PAIR]), ["p10", "p6"]);
    assert_eq!(healthy(&map[PAIR]), vec![vec![0, 2], vec![3, 1]]);
}

#[test]
fn unit_gpu_is_one_device_per_gpu_whatever_the_partitions() {
    let map = four_gpus_under(&fabric_view(ViewUnit::Gpu, PAIRS));
    assert_eq!(map.keys().collect::<Vec<_>>(), [GPU]);
    assert_eq!(healthy(&map[GPU]), vec![vec![0], vec![1], vec![2], vec![3]]);
    assert_eq!(
        ids(&map[GPU]),
        ["0000:1a:00", "0000:3c:00", "0000:62:00", "0000:73:00"]
    );
}

#[test]
fn an_unknown_unit_or_unreadable_labels_advertise_no_gpu_and_keep_the_fabric() {
    // The Service VM needs the fabric to publish a corrected view.
    let root = TempDir::new().unwrap();
    let r = root.path();
    four_labeled_gpus(r);
    add_four_switches(r);
    let mut unknown = fabric_view(ViewUnit::Partition, PAIRS);
    unknown.unit = 99;
    let map = discover(r, &Sysfs::new(r), Naming::Alias, Some(&unknown));
    assert_eq!(map.keys().collect::<Vec<_>>(), [FABRIC]);

    // A directory in place of the label fails the read, which is not the
    // same as a board without labels.
    let label = Sysfs::new(r).device("0000:1a:00.0").unwrap().join("label");
    std::fs::remove_file(&label).unwrap();
    std::fs::create_dir(&label).unwrap();
    let view = fabric_view(ViewUnit::Partition, PAIRS);
    let map = discover(r, &Sysfs::new(r), Naming::Alias, Some(&view));
    assert_eq!(map.keys().collect::<Vec<_>>(), [FABRIC]);
}

#[test]
fn sku_mode_names_singles_by_sku_and_partitions_by_size() {
    let root = TempDir::new().unwrap();
    let r = root.path();
    four_labeled_gpus(r);
    let mixed: &[(u32, bool, &[u32])] = &[(6, true, &[5, 6]), (14, true, &[7])];
    let view = fabric_view(ViewUnit::Partition, mixed);
    let map = discover(r, &Sysfs::new(r), Naming::Sku, Some(&view));
    let names: Vec<&String> = map.keys().collect();
    assert_eq!(names.len(), 2);
    assert!(
        names.iter().any(|n| n.starts_with("nvidia.com/GH100")),
        "{names:?}"
    );
    assert_eq!(healthy(&map[PAIR]), vec![vec![3, 1]]);
}
