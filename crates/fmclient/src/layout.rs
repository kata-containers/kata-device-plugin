// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeSet;

use kata_fabric_api::v1::{Partition, UnsupportedPartitionList};

use crate::fm::FmConnection;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Layout(pub(crate) &'static [usize]);

pub(crate) fn parse(value: &str) -> Result<Layout, String> {
    let widths: &[usize] = match value {
        "8" => &[8],
        "4,4" => &[4, 4],
        "4,2,2" => &[4, 2, 2],
        "2,2,2,2" => &[2, 2, 2, 2],
        "1,1,1,1,1,1,1,1" => &[1; 8],
        _ => return Err("expected 8, 4,4, 4,2,2, 2,2,2,2 or 1,1,1,1,1,1,1,1".into()),
    };
    Ok(Layout(widths))
}

impl Layout {
    pub(crate) fn activate(self, conn: &FmConnection<'_>) -> Result<(), String> {
        let mut partitions = conn
            .list_partitions()
            .map_err(|error| error.to_string())?
            .partition_info;
        let unsupported = conn
            .list_unsupported_partitions()
            .map_err(|error| error.to_string())?;
        partitions.sort_by_key(|partition| partition.partition_id);
        let ids = plan(&partitions, &unsupported, self.0)?;
        for (index, &id) in ids.iter().enumerate() {
            if let Err(error) = conn.activate_partition(id) {
                let mut message = format!("cannot activate fabric partition {id}: {error}");
                for &activated in ids[..index].iter().rev() {
                    if let Err(error) = conn.deactivate_partition(activated) {
                        message.push_str(&format!(
                            "; rollback could not deactivate fabric partition {activated}: {error}"
                        ));
                    }
                }
                return Err(message);
            }
        }
        Ok(())
    }
}

fn plan(
    partitions: &[Partition],
    unsupported: &UnsupportedPartitionList,
    widths: &[usize],
) -> Result<Vec<u32>, String> {
    let unsupported: BTreeSet<_> = unsupported
        .partition_info
        .iter()
        .map(|partition| partition.partition_id)
        .collect();
    let mut remaining = widths.to_vec();
    let mut used = BTreeSet::new();
    let mut candidates = Vec::new();
    for partition in partitions {
        let slots: BTreeSet<_> = partition
            .gpu_info
            .iter()
            .map(|gpu| gpu.physical_id)
            .collect();
        let width = partition.gpu_info.len();
        let valid = slots.len() == width
            && !slots.contains(&0)
            && !unsupported.contains(&partition.partition_id);
        if partition.is_active {
            let index = remaining.iter().position(|&size| size == width);
            let Some(index) = index.filter(|_| valid && slots.is_disjoint(&used)) else {
                return Err(format!(
                    "active partition {} conflicts with the requested layout",
                    partition.partition_id
                ));
            };
            remaining.remove(index);
            used.extend(slots);
        } else if valid && widths.contains(&width) {
            candidates.push((partition.partition_id, slots));
        }
    }
    choose(&remaining, &used, &candidates)
        .ok_or_else(|| format!("no supported disjoint partitions match layout {widths:?}"))
}

fn choose(
    widths: &[usize],
    used: &BTreeSet<u32>,
    candidates: &[(u32, BTreeSet<u32>)],
) -> Option<Vec<u32>> {
    let Some((&width, rest)) = widths.split_first() else {
        return Some(Vec::new());
    };
    for (id, slots) in candidates {
        if slots.len() == width && slots.is_disjoint(used) {
            let next = used.union(slots).copied().collect();
            if let Some(mut ids) = choose(rest, &next, candidates) {
                ids.push(*id);
                return Some(ids);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ffi;
    use crate::fm::{FmAddress, FmLib};
    use kata_fabric_api::v1::{PartitionGpu, UnsupportedPartition};
    use std::cell::RefCell;
    use std::time::Duration;

    fn partition(id: u32, active: bool, slots: &[u32]) -> Partition {
        Partition {
            partition_id: id,
            is_active: active,
            gpu_info: slots
                .iter()
                .map(|&physical_id| PartitionGpu {
                    physical_id,
                    ..Default::default()
                })
                .collect(),
        }
    }

    #[test]
    fn plans_all_eight_single_gpu_partitions() {
        let partitions: Vec<_> = (0..8).map(|id| partition(id, id == 0, &[id + 1])).collect();
        let layout = parse("1,1,1,1,1,1,1,1").unwrap();
        let unsupported = UnsupportedPartitionList::default();
        let mut ids = plan(&partitions, &unsupported, layout.0).unwrap();
        ids.sort_unstable();
        assert_eq!(ids, [1, 2, 3, 4, 5, 6, 7]);
        assert!(plan(&partitions[..7], &unsupported, layout.0).is_err());
    }

    #[test]
    fn fills_missing_partitions_without_touching_active_ones() {
        let partitions = [
            partition(0, true, &[1, 2, 3, 4]),
            partition(1, false, &[4, 5]),
            partition(2, false, &[5, 6]),
            partition(3, false, &[5, 7]),
            partition(4, false, &[6, 8]),
            partition(5, false, &[7, 8]),
        ];
        let unsupported = UnsupportedPartitionList {
            partition_info: vec![UnsupportedPartition {
                partition_id: 5,
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(plan(&partitions, &unsupported, &[4, 2, 2]).unwrap(), [4, 3]);
        assert!(plan(&partitions, &unsupported, &[8]).is_err());
        assert!(plan(&partitions, &unsupported, &[4, 4]).is_err());

        let mut partitions = partitions;
        partitions[3].is_active = true;
        partitions[4].is_active = true;
        assert!(plan(&partitions, &unsupported, &[4, 2, 2])
            .unwrap()
            .is_empty());
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Change {
        Activate(u32),
        Deactivate(u32),
    }

    thread_local! {
        static CHANGES: RefCell<Vec<Change>> = const { RefCell::new(Vec::new()) };
    }

    extern "C" fn list_pairs(
        _: ffi::FmHandle,
        list: *mut ffi::FmFabricPartitionList,
    ) -> ffi::FmReturn {
        // SAFETY: list_partitions passes a pointer to its live list.
        let list = unsafe { &mut *list };
        list.num_partitions = 4;
        for (id, partition) in (0..4).zip(&mut list.partition_info) {
            partition.partition_id = id;
            partition.is_active = (id == 0).into();
            partition.num_gpus = 2;
            partition.gpu_info[0].physical_id = 2 * id + 1;
            partition.gpu_info[1].physical_id = 2 * id + 2;
        }
        ffi::FM_ST_SUCCESS
    }

    extern "C" fn activate_pair(_: ffi::FmHandle, id: u32) -> ffi::FmReturn {
        CHANGES.with_borrow_mut(|changes| changes.push(Change::Activate(id)));
        match id {
            1 => ffi::FM_ST_NOT_CONFIGURED,
            _ => ffi::FM_ST_SUCCESS,
        }
    }

    extern "C" fn deactivate_pair(_: ffi::FmHandle, id: u32) -> ffi::FmReturn {
        CHANGES.with_borrow_mut(|changes| changes.push(Change::Deactivate(id)));
        match id {
            2 => ffi::FM_ST_GENERIC_ERROR,
            _ => ffi::FM_ST_SUCCESS,
        }
    }

    #[test]
    fn activation_failure_rolls_back_this_attempt_even_if_one_deactivation_fails() {
        let mut api = ffi::Api::stub();
        api.fm_get_supported_fabric_partitions = list_pairs;
        api.fm_activate_fabric_partition = activate_pair;
        api.fm_deactivate_fabric_partition = deactivate_pair;
        let lib = FmLib::with_api(api);
        let conn =
            FmConnection::connect(&lib, FmAddress::Tcp("127.0.0.1"), Duration::ZERO).unwrap();
        let error = parse("2,2,2,2").unwrap().activate(&conn).unwrap_err();
        assert!(error.starts_with("cannot activate fabric partition 1:"));
        assert!(error.contains("rollback could not deactivate fabric partition 2:"));
        assert_eq!(
            CHANGES.take(),
            [
                Change::Activate(3),
                Change::Activate(2),
                Change::Activate(1),
                Change::Deactivate(2),
                Change::Deactivate(3),
            ]
        );
    }
}
